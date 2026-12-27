//! Keeping this app and every Latch Host it can see on the newest release.
//!
//! The Mac fetches public, version-pinned release manifests for everyone.
//! Every few hours it checks for a newer release. A newer app is downloaded,
//! verified against the manifest digest and its own code signature, and
//! swapped into place once no stream is running; the app then relaunches itself. A newer host is
//! downloaded once, and `latch-host.exe` is sent to each PC whose host
//! already speaks `/v1/update` (3.1+) and reports an older version, over
//! the same Tailscale-authenticated control API that can put the PC to
//! sleep. A 3.0 host cannot take that (it caps request bodies at 64 KiB
//! and closes, which showed as a broken pipe); for it, the stream's PC
//! menu offers to install the new host through the stream instead (see
//! `handover.rs`). A PC that is asleep gets it the next time it is seen.

use crate::config::ClientConfig;
use crate::session::{Discovery, Live, Progress};
use anyhow::{anyhow, bail, Context, Result};
use latch_core::api::{Ack, Status, UPDATE_PATH, UPDATE_SHA256_HEADER, UPDATE_VERSION_HEADER};
use latch_core::update::{self, Release, HOST_EXE, MAC_ASSET};
use latch_core::{http, legacy, CONTROL_PORT};
use latch_ui::Tone;
use parking_lot::Mutex;
use semver::Version;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FIRST_CHECK: Duration = Duration::from_secs(20);
const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
/// After a host got its update, leave it alone this long: it restarts and
/// then reports the new version by itself.
const PUSH_GRACE: Duration = Duration::from_secs(180);
const TICK: Duration = Duration::from_secs(5);

/// What the updater is doing, for the settings card and the lobby.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// One line: "Up to date", "Could not check…", "Sent 3.1.0 to Gaming-PC".
    pub message: String,
    pub checked: Option<Instant>,
    pub latest: Option<Version>,
    /// The latest release as fetched, for whoever needs its assets.
    pub release: Option<Release>,
    /// Set by the UI to check right away.
    pub check_now: bool,
    /// A new app is downloaded and verified; it goes in once no stream runs.
    pub ready: Option<Version>,
    /// Something the lobby should show while it is true of the moment.
    pub notice: Option<(Tone, String)>,
    /// Hosts sent an update recently: node id to (version, when).
    pub pushed: BTreeMap<String, (Version, Instant)>,
    /// Hosts that took the file for this version: node id to version.
    pub delivered: BTreeMap<String, Version>,
    /// Hosts that took a version and came back on the old one, which means
    /// the new executable died on start and the host put the old one back.
    /// Sending the same file again would only repeat that.
    pub rolled_back: BTreeMap<String, Version>,
    /// Hosts too old to receive `/v1/update`; told the user once.
    pub told_old: BTreeSet<String>,
    /// Pushes in a row a host turned down because a stream ran: each one
    /// doubles the wait before the next (see [`push_wait`]). A host from
    /// before 4.2 says a stream runs long after the viewer left.
    pub deferred: BTreeMap<String, u32>,
}

impl State {
    // A refresh may withdraw a release or replace just its Mac archive.
    // Never install under the previous download's ready notice.
    fn set_release(&mut self, release: Option<Release>) {
        if self.release != release {
            self.ready = None;
            self.notice = None;
        }
        self.latest = release.as_ref().map(|r| r.version.clone());
        self.release = release;
    }

    fn disabled(&mut self) -> bool {
        let changed = self.notice.is_some() || self.release.is_some() || self.message != OFF;
        self.set_release(None);
        self.notice = None;
        self.message = OFF.into();
        changed
    }
}

const OFF: &str = "Off. This app and the PCs stay on their current versions.";

#[derive(Debug)]
struct UpdateNotice(&'static str);

impl std::fmt::Display for UpdateNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub(crate) fn update_problem(error: &anyhow::Error) -> &'static str {
    if let Some(notice) = error.downcast_ref::<UpdateNotice>() {
        return notice.0;
    }
    use std::io::ErrorKind;
    if error.is::<Unusable>() {
        return "The app failed verification. Wait for a new release.";
    }
    if let Some(e) = error.downcast_ref::<std::io::Error>() {
        match e.kind() {
            ErrorKind::PermissionDenied => {
                return "Check write access to the app and update folder."
            }
            ErrorKind::StorageFull => return "Free up disk space and try again.",
            ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                return "The download timed out. Try again."
            }
            _ => {}
        }
    }
    if is_transient(error) {
        return "The connection was interrupted. Try again.";
    }
    "Check the release page and try again."
}

/// How long to wait before sending a host the same version again, after
/// `deferred` pushes in a row were turned down for a running stream:
/// [`PUSH_GRACE`], doubling up to an hour.
fn push_wait(deferred: u32) -> Duration {
    (PUSH_GRACE * 2u32.pow(deferred.min(5))).min(Duration::from_secs(3600))
}

// Reading settings for an automatic install must not repair a broken
// preferences file by silently falling back to the default (enabled).
fn automatic_updates_enabled() -> bool {
    latch_core::config::try_load::<ClientConfig>(crate::config::FILE)
        .is_ok_and(|cfg| cfg.auto_update)
}

pub fn spawn(
    state: Arc<Mutex<State>>,
    discovery: Arc<Mutex<Discovery>>,
    live: Arc<Mutex<Option<Live>>>,
    progress: Arc<Mutex<Progress>>,
    ctx: egui::Context,
) {
    if !cfg!(target_os = "macos") {
        spawn_desktop(state, live, progress, ctx);
        let _ = discovery;
        return;
    }
    let original_bundle = bundle_path();
    if let (Some(bundle), Ok(stage)) = (&original_bundle, std::env::var("LATCH_UPDATE_STAGE")) {
        if let Err(e) = clean_stage(bundle, &stage) {
            tracing::warn!(
                "could not remove the previous app after updating ({:?})",
                e.kind()
            );
        }
    }
    std::thread::spawn(move || {
        let mut next = Instant::now() + FIRST_CHECK;
        // The last self-update that failed. It is not tried again on every
        // tick, and one that can only fail the same way not until the
        // release changes; the PCs get theirs meanwhile either way.
        let mut self_failed: Option<SelfFailure> = None;
        loop {
            std::thread::sleep(TICK);
            if !automatic_updates_enabled() {
                next = Instant::now();
                if state.lock().disabled() {
                    ctx.request_repaint();
                }
                continue;
            }
            let due = state.lock().check_now || Instant::now() >= next;
            if due {
                state.lock().check_now = false;
                match update::latest(None) {
                    Ok(r) => {
                        next = Instant::now() + CHECK_EVERY;
                        let mut st = state.lock();
                        st.checked = Some(Instant::now());

                        st.message = if r.is_newer_than(&update::current()) {
                            format!("Latch {} is available.", r.version)
                        } else {
                            format!("Up to date (v{}).", update::current())
                        };
                        st.set_release(Some(r));
                    }
                    Err(e) => {
                        next = Instant::now() + RETRY_AFTER;
                        let mut st = state.lock();
                        st.checked = Some(Instant::now());
                        st.set_release(None);
                        st.message = format!("Could not check for updates. {}", update_problem(&e));
                        tracing::warn!("{}", st.message);
                    }
                }
                ctx.request_repaint();
            }
            let Some(rel) = state.lock().release.clone() else {
                continue;
            };
            let rel = &rel;

            // This app first.
            if rel.is_newer_than(&update::current())
                && state.lock().ready.is_none()
                && self_update_due(self_failed.as_ref(), rel, Instant::now())
            {
                match prepare_self(rel) {
                    Ok(Some(v)) => {
                        self_failed = None;
                        let mut st = state.lock();
                        st.ready = Some(v.clone());
                        st.notice = Some((
                            Tone::Info,
                            format!(
                                "Latch {v} is downloaded and installs when no stream is running."
                            ),
                        ));
                    }
                    Ok(None) => {
                        state.lock().message = format!(
                            "Latch {} is available. This copy is not in an app bundle, so it is not replaced.",
                            rel.version
                        );
                    }
                    Err(e) => {
                        state.lock().message = format!(
                            "Could not prepare Latch {}. {}",
                            rel.version,
                            update_problem(&e)
                        );
                        tracing::warn!("could not prepare Mac update. {}", update_problem(&e));
                        self_failed = Some(SelfFailure::new(rel, &e, Instant::now()));
                    }
                }
                ctx.request_repaint();
            }
            if !automatic_updates_enabled() {
                state.lock().disabled();
                next = Instant::now();
                ctx.request_repaint();
                continue;
            }
            let ready = state.lock().ready.clone();
            if let Some(v) = ready {
                let idle = {
                    // The window's order (live, then progress); the reverse
                    // could deadlock against poll_live.
                    let live = live.lock();
                    let mut p = progress.lock();
                    if live.is_none() && !p.active() {
                        p.updating = true;
                        ctx.request_repaint();
                        true
                    } else {
                        false
                    }
                };
                if idle {
                    if let Err(e) = install_self(rel, original_bundle.as_deref()) {
                        let message =
                            format!("Could not install Latch {v}. {}", update_problem(&e));
                        tracing::error!("Mac installation failed. {}", update_problem(&e));
                        {
                            let mut st = state.lock();
                            st.ready = None;
                            st.notice = Some((Tone::Warning, message.clone()));
                            st.message = message;
                        }
                        self_failed = Some(SelfFailure::new(rel, &e, Instant::now()));
                    }
                    progress.lock().updating = false;
                    ctx.request_repaint();
                }
            }

            // Then the PCs whose host is older.
            let disc = discovery.lock().clone();
            let streaming_to = live.lock().as_ref().map(|l| l.ip);
            for pc in disc.pcs.iter().filter(|p| !p.remembered) {
                let (Some(ip), Some(h)) = (pc.ip, pc.host.as_ref()) else {
                    continue;
                };
                let Ok(v) = Version::parse(&h.version) else {
                    continue;
                };
                if !update::takes_pushed_host(&h.os) {
                    // A Mac updates with its own app; a Linux host or a
                    // container is updated by hand, and the lobby says so
                    // (`manual_update_message`).
                    continue;
                }
                if !update::host_can_receive_update(&v) {
                    // The lobby shows this PC what to do; here, just note it.
                    let mut st = state.lock();
                    if st.told_old.insert(pc.node_id.clone()) {
                        st.message = old_host_message(&pc.name, &v);
                        ctx.request_repaint();
                    }
                    continue;
                }
                if !rel.is_newer_than(&v) {
                    // Updated after all (through the stream, say): the
                    // rollback warning is no longer true.
                    let mut st = state.lock();
                    if st.rolled_back.remove(&pc.node_id).is_some()
                        && matches!(st.notice, Some((Tone::Warning, _)))
                    {
                        st.notice = None;
                        ctx.request_repaint();
                    }
                }
                // Someone is streaming from it (this Mac or another viewer):
                // the host would turn the update down until they are done,
                // so wait instead of sending the whole executable for that.
                if !should_push(&v, rel) || streaming_to == Some(ip) || h.streamer.viewer {
                    continue;
                }
                {
                    let mut st = state.lock();
                    let wait = push_wait(st.deferred.get(&pc.node_id).copied().unwrap_or(0));
                    let recently = st
                        .pushed
                        .get(&pc.node_id)
                        .is_some_and(|(pv, at)| *pv == rel.version && at.elapsed() < wait);
                    if recently || st.rolled_back.get(&pc.node_id) == Some(&rel.version) {
                        continue;
                    }
                    if st.delivered.get(&pc.node_id) == Some(&rel.version) {
                        // It took the file, the grace is over, and it still
                        // runs the old version.
                        st.rolled_back
                            .insert(pc.node_id.clone(), rel.version.clone());
                        st.message = format!(
                            "Latch Host {} did not start on {}, so it kept {v}. It is not sent again until Latch restarts; its log says why.",
                            rel.version, pc.name
                        );
                        st.notice = Some((Tone::Warning, st.message.clone()));
                        tracing::warn!("a host rolled back its update");
                        ctx.request_repaint();
                        continue;
                    }
                }
                if !automatic_updates_enabled() {
                    break;
                }
                let outcome = push_host(rel, ip, automatic_updates_enabled);
                let mut st = state.lock();
                st.pushed
                    .insert(pc.node_id.clone(), (rel.version.clone(), Instant::now()));
                if !matches!(&outcome, Err(e) if is_deferred(e)) {
                    st.deferred.remove(&pc.node_id);
                }
                match outcome {
                    Ok(()) => {
                        st.delivered.insert(pc.node_id.clone(), rel.version.clone());
                        st.message = format!(
                            "Sent Latch Host {} to {}; it restarts by itself.",
                            rel.version, pc.name
                        );
                        st.notice = Some((Tone::Info, st.message.clone()));
                        tracing::info!("host accepted the update");
                    }
                    Err(e) if is_deferred(&e) => {
                        // A host older than the `viewer` status field says so
                        // only now; it is tried again later, less often each time.
                        *st.deferred.entry(pc.node_id.clone()).or_default() += 1;
                        st.message = format!(
                            "Latch Host {} goes to {} once the stream there ends.",
                            rel.version, pc.name
                        );
                        st.notice = Some((Tone::Info, st.message.clone()));
                        tracing::info!("host update deferred during a stream");
                    }
                    Err(e) => {
                        st.message =
                            format!("Could not update {}. {}", pc.name, update_problem(&e));
                        st.notice = Some((Tone::Danger, st.message.clone()));
                        tracing::warn!("host update failed. {}", update_problem(&e));
                    }
                }
                ctx.request_repaint();
            }
            // Notices about hosts fade once the grace period has passed,
            // except a rollback, which stays until someone reads it.
            let mut st = state.lock();
            let fades = !matches!(st.notice, None | Some((Tone::Warning, _)));
            if fades
                && st.ready.is_none()
                && st.pushed.values().all(|(_, at)| at.elapsed() > PUSH_GRACE)
            {
                st.notice = None;
                ctx.request_repaint();
            }
        }
    });
}

/// Where downloads for `rel` live: `<data dir>/updates/<tag>/`.
fn updates_dir(rel: &Release) -> Result<PathBuf> {
    let dir = latch_core::config::data_dir()?
        .join("updates")
        .join(&rel.tag);
    std::fs::create_dir_all(&dir)?;
    // Only prune version-named cache directories, never arbitrary user files.
    // Retain this release and the immediately previous version for rollback.
    prune_updates(dir.parent().expect("updates parent"), &rel.tag);
    Ok(dir)
}

fn prune_updates(root: &std::path::Path, keep: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut old: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            if !e.file_type().ok()?.is_dir() {
                return None;
            }
            let name = e.file_name().to_str()?.to_string();
            if name == keep {
                return None;
            }
            let version = Version::parse(name.trim_start_matches('v')).ok()?;
            Some((version, e.path()))
        })
        .collect();
    old.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in old.into_iter().skip(1) {
        if let Err(e) = std::fs::remove_dir_all(&path) {
            tracing::warn!("could not prune update cache ({:?})", e.kind());
        }
    }
}

fn desktop_offer(rel: &Release, can_update: bool) -> Option<String> {
    rel.is_newer_than(&update::current()).then(|| {
        if can_update {
            format!(
                "Latch {} is available; installs when no stream is running.",
                rel.version
            )
        } else {
            format!(
                "Latch {} is available. Update manually: https://github.com/{}/releases/tag/{}",
                rel.version,
                update::REPO,
                rel.tag
            )
        }
    })
}

fn desktop_can_update() -> bool {
    #[cfg(target_os = "linux")]
    return std::env::current_exe()
        .ok()
        .is_some_and(|exe| update::linux::owned(&exe).is_ok());
    #[cfg(not(target_os = "linux"))]
    cfg!(windows)
}

#[cfg(target_os = "linux")]
fn linux_manual_offer(rel: &Release) -> String {
    let why = std::env::current_exe()
        .context("locate this installation")
        .and_then(|exe| update::linux::owned(&exe))
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_else(|| "replace this installation through its deployment tool".into());
    format!(
        "Latch {} is available; {why}. https://github.com/{}/releases/tag/{}",
        rel.version,
        update::REPO,
        rel.tag
    )
}

#[cfg(target_os = "linux")]
fn linux_download_due(
    addr: SocketAddr,
    offered: &Version,
    previous: Option<&update::linux::UpdateState>,
    explicit: bool,
    now: Instant,
    next: Instant,
) -> Result<(Version, bool)> {
    let status: Status = http::get_json(addr, "/v1/status", Duration::from_secs(2))
        .context("read local service version before downloading")?;
    let running = Version::parse(&status.version)?;
    let due = update::linux::automatic_update_due(offered, &running, previous, explicit, now, next);
    Ok((running, due))
}

#[cfg(target_os = "linux")]
const LINUX_RETRY_FILE: &str = "linux-update-retry.toml";

#[cfg(target_os = "linux")]
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct LinuxRetry {
    backoff_version: u32,
    version: Option<Version>,
    #[serde(flatten)]
    download: LinuxBackoff,
    installation: LinuxBackoff,
    #[serde(skip)]
    manifest: LinuxBackoff,
}

#[cfg(target_os = "linux")]
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct LinuxBackoff {
    attempts: u32,
    retry_at: u64,
}

#[cfg(target_os = "linux")]
impl LinuxRetry {
    fn offer(&mut self, version: &Version, explicit: bool) {
        self.manifest = LinuxBackoff::default();
        if explicit || self.version.as_ref() != Some(version) || self.backoff_version != 1 {
            *self = Self {
                backoff_version: 1,
                version: Some(version.clone()),
                ..Self::default()
            };
            self.persist();
        }
    }

    fn manifest_failed(&mut self, now: std::time::SystemTime) -> Duration {
        self.manifest.after_attempt(now).min(CHECK_EVERY)
    }

    fn after_attempt(&mut self, now: std::time::SystemTime) -> Duration {
        self.download.after_attempt(now)
    }

    fn attempted(&mut self, download_failed: bool) -> Duration {
        let now = std::time::SystemTime::now();
        let delay = if download_failed {
            self.after_attempt(now)
        } else {
            self.installation.after_attempt(now)
        };
        self.persist();
        delay.max(self.remaining(now))
    }

    fn remaining(&self, now: std::time::SystemTime) -> Duration {
        self.download
            .remaining(now)
            .max(self.installation.remaining(now))
    }

    fn downloaded(&mut self) {
        self.download = LinuxBackoff::default();
        self.persist();
    }

    fn succeeded(&mut self) {
        self.download = LinuxBackoff::default();
        self.installation = LinuxBackoff::default();
        self.persist();
    }

    fn persist(&self) {
        if latch_core::config::save(LINUX_RETRY_FILE, self).is_err() {
            tracing::warn!("could not save the Linux update retry time");
        }
    }
}

#[cfg(target_os = "linux")]
impl LinuxBackoff {
    fn after_attempt(&mut self, now: std::time::SystemTime) -> Duration {
        self.attempts = self.attempts.saturating_add(1).min(8);
        let delay = RETRY_AFTER
            .saturating_mul(1 << (self.attempts - 1))
            .min(Duration::from_secs(24 * 3600));
        self.retry_at = now
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .saturating_add(delay.as_secs());
        delay
    }

    fn remaining(&self, now: std::time::SystemTime) -> Duration {
        let seconds = self.retry_at.saturating_sub(
            now.duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
        // Recheck after a clock rollback or an invalid persisted deadline.
        if seconds > 24 * 3600 {
            Duration::ZERO
        } else {
            Duration::from_secs(seconds)
        }
    }
}

/// Desktop pulls use the local service to serialize installation with streams.
fn spawn_desktop(
    state: Arc<Mutex<State>>,
    live: Arc<Mutex<Option<Live>>>,
    progress: Arc<Mutex<Progress>>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        let mut next = Instant::now() + FIRST_CHECK;
        let mut pending: Option<Release> = None;
        #[cfg(target_os = "linux")]
        let mut explicit = false;
        #[cfg(target_os = "linux")]
        let mut offered_at = Instant::now();
        #[cfg(target_os = "linux")]
        let mut retry: LinuxRetry = latch_core::config::load(LINUX_RETRY_FILE);
        #[cfg(target_os = "linux")]
        let mut observed_success: Option<String> = None;
        loop {
            std::thread::sleep(TICK);
            if !automatic_updates_enabled() {
                pending = None;
                next = Instant::now();
                if state.lock().disabled() {
                    ctx.request_repaint();
                }
                continue;
            }
            #[cfg(target_os = "linux")]
            if let Ok(Some(outcome)) =
                update::linux::state_path().and_then(|path| update::linux::UpdateState::load(&path))
            {
                let mut st = state.lock();
                if st.latest.as_ref() == Some(&outcome.version) {
                    if outcome.phase == update::linux::Phase::Succeeded
                        && observed_success.as_deref() != Some(&outcome.unit)
                    {
                        observed_success = Some(outcome.unit.clone());
                        if runs_at_least(
                            SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)),
                            &outcome.version,
                            Duration::ZERO,
                        ) {
                            retry.succeeded();
                        }
                    }
                    st.message = outcome.reason;
                    st.notice = Some((
                        if outcome.phase == update::linux::Phase::Failed {
                            Tone::Warning
                        } else {
                            Tone::Info
                        },
                        st.message.clone(),
                    ));
                    ctx.request_repaint();
                }
            }
            if state.lock().check_now || Instant::now() >= next {
                #[cfg(target_os = "linux")]
                {
                    explicit = state.lock().check_now;
                    if explicit {
                        retry = LinuxRetry::default();
                        retry.persist();
                    }
                }
                state.lock().check_now = false;
                #[cfg(target_os = "linux")]
                let latest = update::linux::latest();
                #[cfg(not(target_os = "linux"))]
                let latest = update::latest(None);
                match latest {
                    Ok(rel) => {
                        next = Instant::now() + CHECK_EVERY;
                        #[cfg(target_os = "linux")]
                        {
                            retry.offer(&rel.version, explicit);
                            let remaining = retry.remaining(std::time::SystemTime::now());
                            offered_at = Instant::now() + remaining;
                            if !remaining.is_zero() {
                                next = Instant::now() + CHECK_EVERY.min(remaining);
                            }
                        }
                        let newer = rel.is_newer_than(&update::current());
                        let can_update = desktop_can_update();
                        let mut st = state.lock();
                        st.checked = Some(Instant::now());
                        st.latest = Some(rel.version.clone());
                        st.release = Some(rel.clone());
                        st.message = desktop_offer(&rel, can_update)
                            .unwrap_or_else(|| format!("Up to date (v{}).", update::current()));
                        st.notice = newer.then(|| (Tone::Info, st.message.clone()));
                        #[cfg(target_os = "linux")]
                        if newer
                            && runs_at_least(
                                SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)),
                                &rel.version,
                                Duration::ZERO,
                            )
                        {
                            st.message =
                                format!("Latch {} is installed. Reopen Latch.", rel.version);
                            st.notice = Some((Tone::Info, st.message.clone()));
                        } else if newer && !can_update {
                            st.message = linux_manual_offer(&rel);
                            st.notice = Some((Tone::Info, st.message.clone()));
                        }
                        pending = (newer && can_update).then_some(rel);
                    }
                    Err(e) => {
                        #[cfg(target_os = "linux")]
                        {
                            next = Instant::now()
                                + retry.manifest_failed(std::time::SystemTime::now());
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            next = Instant::now() + RETRY_AFTER;
                        }
                        pending = None;
                        let mut st = state.lock();
                        st.checked = Some(Instant::now());
                        st.set_release(None);
                        st.notice = None;
                        st.message = format!("Could not check for updates. {}", update_problem(&e));
                        tracing::warn!("{}", st.message);
                    }
                }
                ctx.request_repaint();
            }
            if let Some(rel) = pending.as_ref() {
                let idle = {
                    let live = live.lock();
                    let mut p = progress.lock();
                    if live.is_none() && !p.active() {
                        p.updating = true;
                        true
                    } else {
                        false
                    }
                };
                if !idle {
                    continue;
                }
                #[cfg(target_os = "linux")]
                let mut download_failed = false;
                let result = (|| -> Result<bool> {
                    #[cfg(target_os = "linux")]
                    {
                        if !explicit && Instant::now() < offered_at {
                            state.lock().message = format!(
                                "Update retry in {} minutes.",
                                retry
                                    .remaining(std::time::SystemTime::now())
                                    .as_secs()
                                    .div_ceil(60)
                            );
                            return Ok(false);
                        }
                        // Recheck immediately before any archive download. The
                        // service can have updated while this old window stayed open.
                        let previous =
                            update::linux::UpdateState::load(&update::linux::state_path()?)?;
                        let (running, due) = linux_download_due(
                            SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)),
                            &rel.version,
                            previous.as_ref(),
                            explicit,
                            Instant::now(),
                            offered_at,
                        )?;
                        if !due {
                            let mut st = state.lock();
                            st.message = if running >= rel.version {
                                retry.succeeded();
                                format!("Latch {} is installed. Reopen Latch.", rel.version)
                            } else {
                                previous
                                    .as_ref()
                                    .map(|s| s.reason.clone())
                                    .unwrap_or_else(|| {
                                        format!(
                                            "Update retry in {} minutes.",
                                            retry
                                                .remaining(std::time::SystemTime::now())
                                                .as_secs()
                                                .div_ceil(60)
                                        )
                                    })
                            };
                            st.notice = Some((Tone::Info, st.message.clone()));
                            return Ok(false);
                        }
                        if previous.as_ref().is_some_and(|s| !s.terminal()) {
                            return Ok(false);
                        }
                    }
                    #[cfg(target_os = "linux")]
                    let bytes = {
                        update::linux::owned(&std::env::current_exe()?)?;
                        let name = update::linux::asset_name()?;
                        let asset = rel.asset(name).context("Linux release asset")?;
                        let path = updates_dir(rel)?.join(name);
                        update::linux::download_asset(asset, &path).inspect_err(|_| {
                            download_failed = true;
                        })?;
                        let bytes = std::fs::read(path)?;
                        update::verify_host_asset(rel, &rel.version, &bytes, name)?;
                        retry.downloaded();
                        bytes
                    };
                    #[cfg(not(target_os = "linux"))]
                    let bytes = {
                        let bytes = host_exe(rel)?;
                        update::verify_host(rel, &rel.version, &bytes)?;
                        bytes
                    };
                    // The service independently authenticates the same bytes and serializes
                    // installation with incoming streams and peer pushes.
                    if !automatic_updates_enabled() {
                        return Ok(false);
                    }
                    send_host(
                        Ipv4Addr::LOCALHOST,
                        &rel.version.to_string(),
                        &update::sha256_hex(&bytes),
                        &bytes,
                    )?;
                    Ok(true)
                })();
                match result {
                    Ok(true) => {
                        #[cfg(target_os = "linux")]
                        {
                            next = Instant::now() + retry.attempted(false).min(CHECK_EVERY);
                        }
                        state.lock().message = format!(
                            "Installing Latch {}. Reopen Latch after the service restarts.",
                            rel.version
                        );
                        #[cfg(target_os = "linux")]
                        {
                            let mut st = state.lock();
                            st.notice = Some((Tone::Info, st.message.clone()));
                        }
                        #[cfg(windows)]
                        if runs_at_least(
                            SocketAddr::from((Ipv4Addr::LOCALHOST, CONTROL_PORT)),
                            &rel.version,
                            Duration::from_secs(90),
                        ) {
                            match std::process::Command::new(
                                std::env::current_exe().unwrap_or_default(),
                            )
                            .spawn()
                            {
                                Ok(_) => std::process::exit(0),
                                Err(_) => {
                                    let mut st = state.lock();
                                    st.message = "Update installed. Reopen Latch.".into();
                                    st.notice = Some((Tone::Info, st.message.clone()));
                                }
                            }
                        } else {
                            let mut st = state.lock();
                            st.message = "The service did not confirm the new version. Check the service log before retrying.".into();
                            st.notice = Some((Tone::Warning, st.message.clone()));
                        }
                        pending = None;
                    }
                    Ok(false) => {
                        pending = None;
                    }
                    Err(e) => {
                        let mut st = state.lock();
                        st.message = format!("Could not update this PC. {}", update_problem(&e));
                        st.notice = Some((Tone::Danger, st.message.clone()));
                        tracing::warn!("{}", st.message);
                        #[cfg(target_os = "linux")]
                        {
                            next =
                                Instant::now() + retry.attempted(download_failed).min(CHECK_EVERY);
                        }
                        #[cfg(not(target_os = "linux"))]
                        {
                            next = Instant::now() + RETRY_AFTER;
                        }
                        pending = None;
                    }
                }
                progress.lock().updating = false;
                ctx.request_repaint();
            }
        }
    });
}

/// Recheck cached assets before using them: an interrupted download or a
/// modified cache must never become an executable update.
fn fetch_asset(rel: &Release, name: &str) -> Result<File> {
    let asset = rel
        .asset(name)
        .ok_or_else(|| anyhow!("release {} has no {name}", rel.tag))?;
    update::require_digest(asset)?;
    let dest = updates_dir(rel)?.join(name);
    if let Ok(file) = update::verified_file(asset, &dest) {
        return Ok(file);
    }
    update::download(asset, None, &dest)?;
    update::verified_file(asset, &dest)
}

/// The `.app` this executable runs from, when it does.
pub fn bundle_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // .../Latch.app/Contents/MacOS/Latch
    let app = exe.parent()?.parent()?.parent()?;
    (app.extension().is_some_and(|e| e == "app")).then(|| app.to_path_buf())
}

fn run(cmd: &str, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| cmd.to_string())?;
    if !out.status.success() {
        bail!("{cmd} failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A download that arrived whole and still cannot update this Mac. The
/// same asset fails the same way every time, so it is not fetched again.
#[derive(Debug)]
struct Unusable;

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("this release cannot update this Mac")
    }
}

/// A self-update that failed: for which release and asset, and when it may
/// be tried again (`None`: not until the release or its asset changes).
#[derive(Debug, Clone, PartialEq)]
struct SelfFailure {
    tag: String,
    digest: Option<String>,
    retry_at: Option<Instant>,
}

impl SelfFailure {
    fn new(rel: &Release, e: &anyhow::Error, now: Instant) -> Self {
        Self {
            tag: rel.tag.clone(),
            digest: mac_digest(rel),
            retry_at: e
                .downcast_ref::<Unusable>()
                .is_none()
                .then_some(now + RETRY_AFTER),
        }
    }
}

fn mac_digest(rel: &Release) -> Option<String> {
    rel.asset(MAC_ASSET).and_then(|a| a.sha256.clone())
}

/// Whether to try updating this Mac to `rel` now: always after nothing has
/// failed, or for another release or a re-published asset; for the one
/// that failed, once its wait is over, and never if it cannot work.
fn self_update_due(failed: Option<&SelfFailure>, rel: &Release, now: Instant) -> bool {
    match failed {
        None => true,
        Some(f) if f.tag != rel.tag || f.digest != mac_digest(rel) => true,
        Some(f) => f.retry_at.is_some_and(|at| now >= at),
    }
}

/// Download and verify the new app. `Ok(None)` when this copy is not in a
/// bundle (a development build), which is left alone. A download that
/// fails its checks is [`Unusable`]; a failed download is not.
fn prepare_self(rel: &Release) -> Result<Option<Version>> {
    if bundle_path().is_none() {
        return Ok(None);
    }
    if rel.asset(MAC_ASSET).is_none() {
        return Err(anyhow!("release {} has no {MAC_ASSET}", rel.tag).context(Unusable));
    }
    let tarball = fetch_asset(rel, MAC_ASSET)?;
    let scratch = updates_dir(rel)?.join(format!("unpacked-{:016x}", rand::random::<u64>()));
    prepare_in(&scratch, tarball, &rel.version).map(Some)
}

/// A concurrent window may be checking the same asset. Only clean up a
/// directory we created, and keep transient unpack failures retryable.
fn prepare_in(unpacked: &Path, tarball: File, want: &Version) -> Result<Version> {
    std::fs::create_dir(unpacked)?;
    let checked =
        unpack_app(tarball, unpacked).and_then(|app| verify_app(&app, want).context(Unusable));
    let _ = std::fs::remove_dir_all(unpacked);
    checked
}

/// Read from the verified handle even if the download cache changes.
fn unpack_app(tarball: File, dir: &Path) -> Result<PathBuf> {
    let output = std::process::Command::new("/usr/bin/tar")
        .args(["xzf", "-", "-C"])
        .arg(dir)
        .arg("Latch.app")
        .stdin(tarball)
        .output()
        .context("start the archive reader")?;
    anyhow::ensure!(
        output.status.success(),
        "could not unpack the downloaded app"
    );
    Ok(dir.join("Latch.app"))
}

/// The app is there, its signature verifies, and it is the version wanted.
fn verify_app(app: &Path, want: &Version) -> Result<Version> {
    anyhow::ensure!(app.exists(), "the download holds no Latch.app");
    run(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", &app.display().to_string()],
    )
    .context("the new app's signature does not verify")?;
    let version = bundle_version(app)?;
    anyhow::ensure!(
        version == *want,
        "the download says {version}, the release {want}"
    );
    Ok(version)
}

fn bundle_version(app: &Path) -> Result<Version> {
    let version = run(
        "/usr/bin/plutil",
        &[
            "-extract",
            "CFBundleShortVersionString",
            "raw",
            &app.join("Contents/Info.plist").display().to_string(),
        ],
    )?;
    Version::parse(&version).context("invalid app version")
}

#[derive(Debug)]
struct StagedUpdate {
    stage: std::path::PathBuf,
    parked: std::path::PathBuf,
}

// Only the relaunch that owns this backup can retire it. Other windows
// may be staging an update, or keeping the only copy after a failed swap.
fn clean_stage(bundle: &Path, name: &str) -> std::io::Result<()> {
    let Some(parent) = bundle.parent() else {
        return Ok(());
    };
    if !name
        .strip_prefix(".latch-update-")
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Ok(());
    }
    let stage = parent.join(name);
    if !stage.symlink_metadata()?.is_dir() || stage.join("Latch.app").exists() {
        return Ok(());
    }
    let receipt = stage.join("installed-version");
    if std::fs::read_to_string(&receipt)? != env!("CARGO_PKG_VERSION") {
        return Ok(());
    }
    std::fs::remove_dir_all(stage.join("previous.app"))?;
    std::fs::remove_file(receipt)?;
    std::fs::remove_dir(stage)
}

/// Move the new app over this one. The release's tarball is checked
/// against the manifest's digest again (and fetched again if the asset changed
/// since it was prepared), unpacked straight into the staging folder beside
/// this app and checked there: what was checked is exactly what goes in.
/// macOS keeps the running executable alive across the rename, so the swap
/// is safe while we are still up.
fn install_self(rel: &Release, original: Option<&Path>) -> Result<()> {
    let bundle = original.context("not running from an app bundle")?;
    let tarball = fetch_asset(rel, MAC_ASSET)?;
    // Another window may have completed the swap while we were downloading.
    // Serialize the final check, swap and relaunch across local processes.
    let _guard = latch_core::config::lock_config("mac-update")?;
    let staged = replace_bundle(bundle, |staged| {
        stage_from(tarball, staged, &rel.version)?;
        if bundle_path().as_deref() != original || bundle_version(bundle)? != update::current() {
            return Err(anyhow!(UpdateNotice(
                "The installed app has changed. Reopen Latch."
            )));
        }
        if !automatic_updates_enabled() {
            return Err(anyhow!(UpdateNotice("Check the automatic update setting.")));
        }
        std::fs::write(
            staged.with_file_name("installed-version"),
            rel.version.to_string(),
        )?;
        Ok(())
    })?;
    let _ = run(
        "/usr/bin/xattr",
        &["-dr", "com.apple.quarantine", &bundle.display().to_string()],
    );
    relaunch(bundle, &staged.parked, &staged.stage)
}

/// Unpack the app from `tarball` as `staged` (`Latch.app` in a fresh
/// staging folder) and check it where it lies.
fn stage_from(tarball: File, staged: &Path, want: &Version) -> Result<()> {
    let dir = staged
        .parent()
        .ok_or_else(|| anyhow!("the staging folder has no parent"))?;
    let app = unpack_app(tarball, dir)?;
    anyhow::ensure!(app == staged, "unpacked to {}", app.display());
    verify_app(&app, want).context(Unusable).map(|_| ())
}

/// Stage on the destination volume before moving the running app. A failed
/// cross-volume copy leaves the working app untouched, and the final swaps
/// are both same-volume renames.
fn replace_bundle(
    bundle: &std::path::Path,
    copy: impl FnOnce(&std::path::Path) -> Result<()>,
) -> Result<StagedUpdate> {
    let parent = bundle
        .parent()
        .ok_or_else(|| anyhow!("app has no parent"))?;
    let stage = parent.join(format!(".latch-update-{:016x}", rand::random::<u64>()));
    std::fs::create_dir(&stage).context("create update staging directory")?;
    let staged = stage.join("Latch.app");
    let parked = stage.join("previous.app");
    let outcome = (|| -> Result<()> {
        copy(&staged).context("stage the new app")?;
        std::fs::rename(bundle, &parked).context("move the current app aside")?;
        if let Err(e) = std::fs::rename(&staged, bundle) {
            std::fs::rename(&parked, bundle).context("could not restore the previous app")?;
            return Err(e).context("put the new app in place");
        }
        Ok(())
    })();
    if outcome.is_err() {
        if matches!(parked.try_exists(), Ok(false)) {
            let _ = std::fs::remove_dir_all(&stage);
        }
        outcome?;
    }
    // Note: on success, previous.app is intentionally kept in `stage` until
    // the new process successfully launches, rather than deleting it immediately.
    Ok(StagedUpdate { stage, parked })
}

fn rollback(bundle: &std::path::Path, parked: &std::path::Path) -> Result<()> {
    anyhow::ensure!(parked.is_dir(), "the previous app is missing");
    let failed = parked.with_file_name("failed.app");
    if bundle.try_exists()? {
        std::fs::rename(bundle, &failed).context("park failed new bundle")?;
    }
    if let Err(e) = std::fs::rename(parked, bundle) {
        if failed.exists() {
            std::fs::rename(&failed, bundle).context("restore new bundle after rollback failed")?;
        }
        return Err(e).context("restore previous bundle");
    }
    let _ = std::fs::remove_dir_all(failed);
    Ok(())
}

fn perform_relaunch(
    bundle: &std::path::Path,
    parked: &std::path::Path,
    stage: &std::path::Path,
    mut command: std::process::Command,
) -> Result<()> {
    match command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => Ok(()),
        Err(_) => {
            rollback(bundle, parked).context(UpdateNotice(
                "Relaunch and rollback failed. Reinstall Latch from the release page.",
            ))?;
            let _ = std::fs::remove_file(stage.join("installed-version"));
            let _ = std::fs::remove_dir(stage);
            Err(anyhow!(UpdateNotice(
                "Relaunch failed. The previous app was restored."
            )))
        }
    }
}

/// Start the new copy and leave. `open` goes through LaunchServices, so the
/// new instance gets a proper app launch rather than inheriting this one.
fn relaunch(
    bundle: &std::path::Path,
    parked: &std::path::Path,
    stage: &std::path::Path,
) -> Result<()> {
    perform_relaunch(
        bundle,
        parked,
        stage,
        relaunch_command(bundle, stage, parked),
    )?;
    tracing::info!("relaunching into the new version");
    std::process::exit(0);
}

fn relaunch_command(
    bundle: &std::path::Path,
    stage: &std::path::Path,
    parked: &std::path::Path,
) -> std::process::Command {
    let mut command = std::process::Command::new("/bin/sh");
    // The bundle is an argument, never shell source (paths can contain $, ",
    // backticks and newlines). $0 is a diagnostic command name.
    // LaunchServices acceptance is not startup: only the new app cleans the
    // backup. A failed restore keeps the new bundle launchable as well.
    command.args([
        "-c",
        r#"sleep 1 && if ! /usr/bin/open --env "LATCH_UPDATE_STAGE=${2##*/}" "$1"; then
            mv "$1" "$2/failed.app" || exit 1
            if mv "$3" "$1"; then
                rm -rf "$2/failed.app"
                rm -f "$2/installed-version"
                rmdir "$2"
            else
                mv "$2/failed.app" "$1"
            fi
        fi"#,
        "latch-relaunch",
    ]);
    command.arg(bundle);
    command.arg(stage);
    command.arg(parked);
    command
}

/// Fetch the independently published host executable, checking its own digest.
pub(crate) fn host_exe(rel: &Release) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    let asset = rel.asset(HOST_EXE).context("missing host executable")?;
    fetch_asset(rel, HOST_EXE)?
        .take(asset.size.saturating_add(1))
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 == asset.size
            && asset.sha256.as_deref() == Some(&update::sha256_hex(&bytes)),
        "the host download changed while reading it"
    );
    if bytes.len() < 1024 * 1024 {
        bail!("the release holds no complete {HOST_EXE}");
    }
    Ok(bytes)
}

/// A host that already speaks `/v1/update`, and a release newer than it.
fn should_push(running: &Version, rel: &Release) -> bool {
    update::host_can_receive_update(running) && rel.is_newer_than(running)
}

pub fn old_host_message(name: &str, version: &Version) -> String {
    format!(
        "{name} runs Latch Host {version}, which cannot take an update over the network. Install the latest Latch release on that PC from https://github.com/latch-remote/latch-releases/releases/latest. After that, updates are automatic."
    )
}

/// What to say about a host this Mac cannot update when a newer release is
/// out. Linux copies use their local updater or deployment tool.
/// `None` for a Windows PC (it is sent the update), a Mac (its own
/// app updates it) and a host already on the release.
pub fn manual_update_message(
    name: &str,
    os: &str,
    running: &Version,
    rel: &Release,
) -> Option<String> {
    if update::takes_pushed_host(os) || os.eq_ignore_ascii_case("macos") {
        return None;
    }
    rel.is_newer_than(running).then(|| {
        format!(
            "{name} runs Latch Host {running}, and {} is out. This Mac sends updates to Windows PCs only. On {name}, open Latch or run latch-host --self-update for a headless user-owned Linux host, or update through its package manager or deployment kit.",
            rel.version
        )
    })
}

fn is_transient(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("timed out")
        || s.contains("connection closed")
        || s.contains("Broken pipe")
        || s.contains("Connection reset")
        || s.contains("os error 32")
        || s.contains("os error 35")
}

/// Use the same verified download and update push as the automatic updater
/// before connecting to a host that speaks the old streaming protocol.
pub fn upgrade_for_stream(ip: Ipv4Addr, running: &str) -> Result<()> {
    let rel = update::latest(None)?;
    let running = Version::parse(running)?;
    if rel.version.major < 5 || !should_push(&running, &rel) {
        bail!("no Latch 5 update is available. Install Latch 5 on that PC to connect.");
    }
    push_host(&rel, ip, || true)
}

/// Send the new host to the PC at `ip`. The host checks the digest, swaps
/// the file in and restarts.
fn push_host(rel: &Release, ip: Ipv4Addr, allowed: impl Fn() -> bool) -> Result<()> {
    let exe = host_exe(rel)?;
    let sha = update::sha256_hex(&exe);
    let version = rel.version.to_string();
    let host = SocketAddr::from((ip, CONTROL_PORT));
    let mut last = None;
    for attempt in 1..=3 {
        if !allowed() {
            return Err(anyhow!(UpdateNotice("Automatic updates are off.")));
        }
        match send_host(ip, &version, &sha, &exe) {
            Ok(()) => return Ok(()),
            Err(e) => {
                // A host can take the file and restart before its reply
                // gets out, so the Mac sees a dropped connection and the
                // retry hears "already runs". Ask the host what it runs
                // before calling either a failure.
                if (attempt > 1 || is_transient(&e))
                    && runs_at_least(host, &rel.version, Duration::from_secs(15))
                {
                    return Ok(());
                }
                if attempt == 3 || !is_transient(&e) {
                    return Err(e);
                }
                tracing::warn!("connection interrupted on host update attempt {attempt}/3");
                std::thread::sleep(Duration::from_secs(2 * attempt as u64));
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("update failed")))
}

/// Whether a push was turned down only because someone streams from that
/// machine right now (the host's 409), which is a wait, not a failure.
fn is_deferred(e: &anyhow::Error) -> bool {
    format!("{e:#}").contains("a stream is running")
}

/// Whether the host at `addr` reports `want` or newer within `within`: it
/// may still be handing over to the new executable when first asked.
fn runs_at_least(addr: SocketAddr, want: &Version, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    loop {
        let running = http::get_json::<Status>(addr, "/v1/status", Duration::from_secs(2))
            .ok()
            .filter(|s| legacy::is_node_app(&s.app))
            .and_then(|s| Version::parse(&s.version).ok());
        if running.is_some_and(|v| v >= *want) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// The headers of a host-update push: this version's names and, because a
/// host older than 4.1 knows only the old ones and is the one this push is
/// most likely for, the old names too.
fn push_headers<'a>(version: &'a str, sha: &'a str) -> [(&'static str, &'a str); 5] {
    [
        (UPDATE_VERSION_HEADER, version),
        (UPDATE_SHA256_HEADER, sha),
        (legacy::UPDATE_VERSION_HEADER, version),
        (legacy::UPDATE_SHA256_HEADER, sha),
        ("Content-Type", "application/octet-stream"),
    ]
}

fn send_host(ip: Ipv4Addr, version: &str, sha: &str, exe: &[u8]) -> Result<()> {
    let mut headers = push_headers(version, sha).to_vec();
    // The service on this machine takes requests from its own user only.
    let token = ip
        .is_loopback()
        .then(latch_core::config::local_control_token)
        .flatten();
    if let Some(token) = token.as_deref() {
        headers.push((latch_core::config::LOCAL_CONTROL_HEADER, token));
    }
    let r = http::request_with(
        (ip, CONTROL_PORT),
        "POST",
        UPDATE_PATH,
        &headers,
        exe,
        Duration::from_secs(120),
    )?;
    check_update_reply(&r)
}

// Older services include local paths and command output in their errors.
// Accept only a positive acknowledgement and report a local explanation.
fn check_update_reply(r: &http::Response) -> Result<()> {
    let ack = r.parse::<Ack>().ok();
    let why = match r.status {
        200 if ack.as_ref().is_some_and(|a| a.ok && a.error.is_none()) => return Ok(()),
        200 => "The service did not confirm the update. Check its version.",
        403 => "The service refused the update. Check its update settings.",
        409 if ack
            .and_then(|a| a.error)
            .is_some_and(|e| e.contains("a stream is running")) =>
        {
            "Update deferred because a stream is running."
        }
        409 => "The service is busy. Check its version before retrying.",
        _ => "The service rejected the update. Check the service log on that machine.",
    };
    Err(anyhow!(UpdateNotice(why)))
}

/// For the settings card: when the last check happened.
pub fn ago(at: Option<Instant>) -> String {
    match at {
        None => "not checked yet".into(),
        Some(t) => {
            let s = t.elapsed().as_secs();
            if s < 90 {
                "checked just now".into()
            } else if s < 5400 {
                format!("checked {} min ago", s / 60)
            } else {
                format!("checked {} h ago", s / 3600)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_shared_token_config_loads_without_providing_download_credentials() {
        let cfg: ClientConfig =
            toml::from_str("github_token = \"legacy-secret\"\nauto_update = true\n").unwrap();
        assert!(cfg.auto_update);
        assert_eq!(cfg.github_token.as_deref(), Some("legacy-secret"));
        assert_eq!(update::token(cfg.github_token.as_deref()), None);
        let saved = toml::to_string(&cfg).unwrap();
        let restored: ClientConfig = toml::from_str(&saved).unwrap();
        assert_eq!(restored.github_token, cfg.github_token);
    }

    #[test]
    fn desktop_updates_offer_windows_install_and_linux_manual_release_url() {
        let v = format!("{}.0.0", update::current().major + 1);
        let json = format!(r#"{{"tag_name":"v{v}","assets":[]}}"#);
        let rel = update::parse_release(json.as_bytes()).unwrap();
        assert!(desktop_offer(&rel, true).unwrap().contains("no stream"));
        let linux = desktop_offer(&rel, false).unwrap();
        assert!(linux.contains(&format!(
            "https://github.com/{}/releases/tag/v{v}",
            update::REPO
        )));
        assert!(linux.contains("manually"));
        let json = format!(r#"{{"tag_name":"v{}"}}"#, update::current());
        let rel = update::parse_release(json.as_bytes()).unwrap();
        assert!(desktop_offer(&rel, true).is_none());
        assert!(desktop_offer(&rel, false).is_none());
    }

    #[test]
    fn a_host_that_keeps_deferring_is_asked_less_often() {
        assert_eq!(push_wait(0), PUSH_GRACE);
        assert_eq!(push_wait(1), PUSH_GRACE * 2);
        assert_eq!(push_wait(2), PUSH_GRACE * 4);
        assert_eq!(push_wait(4), Duration::from_secs(48 * 60));
        assert_eq!(push_wait(5), Duration::from_secs(3600));
        assert_eq!(push_wait(40), Duration::from_secs(3600));
        let e = anyhow!("a stream is running; the update is retried after it ends");
        assert!(is_deferred(&e));
        assert!(!is_deferred(&anyhow!("HTTP 500")));
    }

    #[test]
    fn relaunch_keeps_shell_metacharacters_in_the_path_literal() {
        let path = std::path::Path::new("/Applications/$(touch nope) \"quoted\" `name`.app");
        let command = relaunch_command(
            path,
            std::path::Path::new("/stage"),
            std::path::Path::new("/parked"),
        );
        let args: Vec<_> = command.get_args().collect();
        let script = args[1].to_str().unwrap();
        assert!(script.contains(r#"/usr/bin/open --env "LATCH_UPDATE_STAGE=${2##*/}" "$1""#));
        assert!(!script.contains("touch nope"));
        assert_eq!(args[3], path.as_os_str());
    }

    #[test]
    fn only_the_relaunched_version_retires_its_own_backup() {
        let dir = std::env::temp_dir().join(format!("latch-stage-{:016x}", rand::random::<u64>()));
        let bundle = dir.join("Latch.app");
        let name = ".latch-update-0123456789abcdef";
        let stage = dir.join(name);
        let backup = stage.join("previous.app");
        std::fs::create_dir_all(&backup).unwrap();
        let receipt = stage.join("installed-version");
        std::fs::write(&receipt, "0.0.1").unwrap();
        clean_stage(&bundle, name).unwrap();
        assert!(backup.exists());
        std::fs::write(&receipt, env!("CARGO_PKG_VERSION")).unwrap();
        clean_stage(&bundle, &format!("../{name}")).unwrap();
        assert!(backup.exists());
        std::fs::create_dir(stage.join("Latch.app")).unwrap();
        clean_stage(&bundle, name).unwrap();
        assert!(backup.exists());
        std::fs::remove_dir(stage.join("Latch.app")).unwrap();
        let other = dir.join(".latch-update-another");
        std::fs::create_dir(&other).unwrap();
        clean_stage(&bundle, name).unwrap();
        assert!(!stage.exists());
        assert!(other.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pending_installs_follow_the_verified_manifest() {
        let rel = rel_with_mac_asset("9.1.0", "aa");
        let mut state = State::default();
        state.set_release(Some(rel.clone()));
        state.ready = Some(rel.version.clone());
        state.notice = Some((Tone::Info, "ready".into()));
        state.set_release(Some(rel.clone()));
        assert_eq!(state.ready, Some(rel.version.clone()));
        for changed in [
            Some(rel_with_mac_asset("9.1.0", "bb")),
            Some(self::rel("9.0.0")),
            None,
        ] {
            let mut next = state.clone();
            next.set_release(changed);
            assert!(next.ready.is_none() && next.notice.is_none());
        }
        assert!(state.disabled());
        assert!(state.ready.is_none() && state.release.is_none() && state.latest.is_none());
        assert!(!state.disabled());
    }

    #[test]
    fn update_acknowledgements_require_success_and_keep_peer_text_private() {
        let private = "private/peer-details";
        for status in [200, 403, 409, 500] {
            let response = http::Response::json(status, &Ack::err(private));
            let error = check_update_reply(&response).unwrap_err();
            assert!(!format!("{error:#}").contains(private));
            assert!(!update_problem(&error).contains(private));
        }
        assert!(check_update_reply(&http::Response::json(200, &private)).is_err());
        assert!(check_update_reply(&http::Response::json(200, &Ack::ok())).is_ok());
        let busy = http::Response::json(409, &Ack::err("a stream is running"));
        assert!(is_deferred(&check_update_reply(&busy).unwrap_err()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn unpack_uses_the_verified_handle_even_when_the_cache_path_is_replaced() {
        let dir = scratch();
        let app = dir.join("Latch.app");
        std::fs::create_dir(&app).unwrap();
        std::fs::write(app.join("marker"), b"first").unwrap();
        let archive = dir.join("app.tar.gz");
        assert!(std::process::Command::new("/usr/bin/tar")
            .arg("czf")
            .arg(&archive)
            .arg("-C")
            .arg(&dir)
            .arg("Latch.app")
            .status()
            .unwrap()
            .success());
        let bytes = std::fs::read(&archive).unwrap();
        let asset = update::Asset {
            name: MAC_ASSET.into(),
            url: String::new(),
            size: bytes.len() as u64,
            sha256: Some(update::sha256_hex(&bytes)),
        };
        let file = update::verified_file(&asset, &archive).unwrap();
        std::fs::rename(&archive, dir.join("original")).unwrap();
        std::fs::write(&archive, b"bad replacement").unwrap();
        let output = dir.join("output");
        std::fs::create_dir(&output).unwrap();
        let extracted = unpack_app(file, &output).unwrap();
        assert_eq!(std::fs::read(extracted.join("marker")).unwrap(), b"first");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn interrupted_archive_does_not_consume_another_windows_scratch_directory() {
        let dir = scratch();
        let archive = dir.join("broken.tar.gz");
        std::fs::write(&archive, b"incomplete").unwrap();
        let unpacked = dir.join("unpacked");
        std::fs::create_dir(&unpacked).unwrap();
        let check = || prepare_in(&unpacked, File::open(&archive).unwrap(), &update::current());
        assert!(check().is_err());
        assert!(unpacked.exists());
        std::fs::remove_dir(&unpacked).unwrap();
        let error = check().unwrap_err();
        assert!(!error.is::<Unusable>());
        assert!(!unpacked.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_partial_update_copy_preserves_the_working_app() {
        let dir = std::env::temp_dir().join(format!("latch-swap-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let bundle = dir.join("Latch.app");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("version"), "original").unwrap();
        let outcome = replace_bundle(&bundle, |staged| {
            std::fs::create_dir(staged)?;
            std::fs::write(staged.join("partial"), "incomplete")?;
            bail!("disk full");
        });
        assert!(outcome.is_err());
        assert_eq!(
            std::fs::read_to_string(bundle.join("version")).unwrap(),
            "original"
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_staged_update_replaces_the_app_and_keeps_the_backup() {
        let dir = std::env::temp_dir().join(format!("latch-swap-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let bundle = dir.join("Latch.app");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("version"), "original").unwrap();
        let staged = replace_bundle(&bundle, |staged| {
            std::fs::create_dir(staged)?;
            std::fs::write(staged.join("version"), "updated")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(bundle.join("version")).unwrap(),
            "updated"
        );
        assert!(staged.parked.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_failed_rollback_preserves_the_installed_bundle() {
        let dir =
            std::env::temp_dir().join(format!("latch-rollback-{:016x}", rand::random::<u64>()));
        let bundle = dir.join("Latch.app");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::write(bundle.join("version"), "new").unwrap();
        assert!(rollback(&bundle, &dir.join("missing.app")).is_err());
        assert_eq!(
            std::fs::read_to_string(bundle.join("version")).unwrap(),
            "new"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_relaunch_spawn_rolls_back_to_previous_app() {
        let dir = std::env::temp_dir().join(format!("latch-swap-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let bundle = dir.join("Latch.app");
        std::fs::create_dir(&bundle).unwrap();
        std::fs::write(bundle.join("version"), "original").unwrap();
        let staged = replace_bundle(&bundle, |staged| {
            std::fs::create_dir(staged)?;
            std::fs::write(staged.join("version"), "updated")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(bundle.join("version")).unwrap(),
            "updated"
        );
        let bad_cmd = std::process::Command::new("/path/that/does/not/exist");
        let res = perform_relaunch(&bundle, &staged.parked, &staged.stage, bad_cmd);
        assert!(update_problem(&res.unwrap_err()).contains("restored"));
        assert!(!staged.stage.exists());
        assert_eq!(
            std::fs::read_to_string(bundle.join("version")).unwrap(),
            "original",
            "previous bundle must be restored on failed relaunch spawn"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A minimal app bundle at `dir/Latch.app` that says `version` and
    /// carries `marker`, ad-hoc signed as a release build is.
    #[cfg(target_os = "macos")]
    fn fake_app(dir: &Path, version: &str, marker: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let app = dir.join("Latch.app");
        let contents = app.join("Contents");
        std::fs::create_dir_all(contents.join("MacOS")).unwrap();
        std::fs::create_dir_all(contents.join("Resources")).unwrap();
        let exe = contents.join("MacOS/Latch");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(contents.join("Resources/marker"), marker).unwrap();
        std::fs::write(
            contents.join("Info.plist"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>Latch</string>
<key>CFBundleIdentifier</key><string>com.example.latch-update-test</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>{version}</string>
</dict></plist>"#
            ),
        )
        .unwrap();
        let path = app.display().to_string();
        run(
            "/usr/bin/codesign",
            &["-s", "-", "--force", "--deep", &path],
        )
        .unwrap();
        app
    }

    /// A release tarball laid out as release.yml makes it.
    #[cfg(target_os = "macos")]
    fn tarball_of(dir: &Path, version: &str, marker: &str) -> PathBuf {
        let src = dir.join(format!("build-{marker}"));
        fake_app(&src, version, marker);
        std::fs::write(src.join("README-MACOS.md"), "read me").unwrap();
        let tarball = dir.join(format!("{marker}.tar.gz"));
        run(
            "/usr/bin/tar",
            &[
                "czf",
                &tarball.display().to_string(),
                "-C",
                &src.display().to_string(),
                "Latch.app",
                "README-MACOS.md",
            ],
        )
        .unwrap();
        tarball
    }

    #[cfg(target_os = "macos")]
    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("latch-selfup-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_app_left_unpacked_earlier_is_never_what_gets_checked() {
        let dir = scratch();
        let unpacked = dir.join("unpacked");
        // An earlier build of the same tag, valid in itself, left behind.
        fake_app(&unpacked, "9.9.9", "stale");
        let tarball = tarball_of(&dir, "9.9.8", "fresh");
        let want = Version::new(9, 9, 9);
        assert!(prepare_in(&unpacked, File::open(&tarball).unwrap(), &want).is_err());
        assert!(unpacked.join("Latch.app").exists());
        let unpacked = dir.join("fresh-check");
        let e = prepare_in(&unpacked, File::open(&tarball).unwrap(), &want).unwrap_err();
        assert!(format!("{e:#}").contains("says 9.9.8"), "{e:#}");
        assert_eq!(
            prepare_in(
                &unpacked,
                File::open(&tarball).unwrap(),
                &Version::new(9, 9, 8)
            )
            .unwrap(),
            Version::new(9, 9, 8)
        );
        assert!(!unpacked.exists(), "nothing unpacked is kept");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_install_checks_the_app_it_unpacks_into_the_stage() {
        let dir = scratch();
        let apps = dir.join("Applications");
        let bundle = fake_app(&apps, "9.9.8", "running");
        let tarball = tarball_of(&dir, "9.9.9", "fresh");
        let marker =
            |app: &Path| std::fs::read_to_string(app.join("Contents/Resources/marker")).unwrap();
        // The wrong version: refused, and the running app is untouched.
        let e = replace_bundle(&bundle, |staged| {
            stage_from(File::open(&tarball)?, staged, &Version::new(9, 9, 7))
        })
        .unwrap_err();
        assert!(format!("{e:#}").contains("says 9.9.9"), "{e:#}");
        assert_eq!(marker(&bundle), "running");
        assert_eq!(std::fs::read_dir(&apps).unwrap().count(), 1);
        // The right one goes in, and only the app comes out of the archive.
        let staged = replace_bundle(&bundle, |staged| {
            stage_from(File::open(&tarball)?, staged, &Version::new(9, 9, 9))
        })
        .unwrap();
        assert_eq!(marker(&bundle), "fresh");
        assert!(staged.parked.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_bundle_is_found_only_inside_an_app() {
        // The test binary lives in target/, not in a .app.
        assert_eq!(bundle_path(), None);
    }

    #[test]
    fn ago_reads_naturally() {
        assert_eq!(ago(None), "not checked yet");
        assert_eq!(ago(Some(Instant::now())), "checked just now");
        let earlier = Instant::now() - Duration::from_secs(20 * 60);
        assert_eq!(ago(Some(earlier)), "checked 20 min ago");
        let earlier = Instant::now() - Duration::from_secs(3 * 3600);
        assert_eq!(ago(Some(earlier)), "checked 3 h ago");
    }

    fn rel(v: &str) -> Release {
        Release {
            version: Version::parse(v).unwrap(),
            tag: format!("v{v}"),
            prerelease: false,
            assets: vec![],
        }
    }

    #[test]
    fn a_host_older_than_3_1_is_not_posted_the_executable() {
        // Gaming-PC today: 3.0.0. GitHub latest: 3.0.1. POSTing 10 MB at that
        // host is a broken pipe; the Mac must skip it.
        assert!(!should_push(&Version::new(3, 0, 0), &rel("3.0.1")));
        assert!(!should_push(&Version::new(3, 0, 0), &rel("3.1.0")));
        assert!(!should_push(&Version::new(3, 0, 1), &rel("3.1.0")));
        assert!(!should_push(&Version::new(3, 1, 0), &rel("3.1.0")));
        assert!(should_push(&Version::new(3, 1, 0), &rel("3.2.0")));
        assert!(should_push(
            &Version::parse("3.1.1").unwrap(),
            &rel("3.2.0")
        ));
        let msg = old_host_message("Gaming-PC", &Version::new(3, 0, 0));
        assert!(msg.contains("Gaming-PC"), "{msg}");
        assert!(msg.contains("3.0.0"), "{msg}");
        assert!(msg.contains("Install the latest Latch release"), "{msg}");
        assert!(!msg.contains("Broken pipe"), "{msg}");
        assert!(!msg.contains("os error"), "{msg}");
    }

    #[test]
    fn a_push_carries_both_header_names_so_a_4_0_host_accepts_it() {
        let h = push_headers("4.1.1", "abc");
        let get = |name: &str| h.iter().find(|(k, _)| *k == name).map(|(_, v)| *v);
        assert_eq!(get("x-latch-version"), Some("4.1.1"));
        assert_eq!(get("x-latch-sha256"), Some("abc"));
        // What a 4.0 host reads, spelled out here so that renaming the
        // constant in legacy.rs cannot silently break the push.
        assert_eq!(get("x-brolink-version"), Some("4.1.1"));
        assert_eq!(get("x-brolink-sha256"), Some("abc"));
        assert_eq!(get("Content-Type"), Some("application/octet-stream"));
    }

    /// A one-reply HTTP server saying the host runs `version`.
    fn status_server(version: &'static str) -> SocketAddr {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for mut s in listener.incoming().flatten() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let body = format!(r#"{{"app":"latch","version":"{version}"}}"#);
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        addr
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_service_already_updated_is_never_downloaded_again_with_an_injected_clock() {
        let now = Instant::now();
        let addr = status_server("999.0.0");
        let offered = Version::new(999, 0, 0);
        let mut downloads = 0;
        for elapsed in [0, 6 * 3600, 6 * 3600 + 900, 12 * 3600] {
            let (_, due) = linux_download_due(
                addr,
                &offered,
                None,
                false,
                now + Duration::from_secs(elapsed),
                now,
            )
            .unwrap();
            if due {
                downloads += 1;
            }
        }
        assert_eq!(downloads, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_retry_backoff_persists_and_resets_on_an_injected_clock() {
        let root = std::env::temp_dir().join(format!(
            "latch-retry-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir(&root).unwrap();
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "update::tests::linux_retry_fixture",
                "--nocapture",
            ])
            .env("LATCH_LINUX_RETRY_FIXTURE", "1")
            .env("LATCH_DATA_DIR", &root)
            .status()
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(result.success());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_retry_fixture() {
        if std::env::var_os("LATCH_LINUX_RETRY_FIXTURE").is_none() {
            return;
        }
        let version = Version::new(999, 0, 0);
        let mut policy = LinuxRetry::default();
        policy.offer(&version, false);
        let mut now = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut legacy: LinuxRetry =
            toml::from_str("version = '999.0.0'\nattempts = 8\nretry_at = 1086400\n").unwrap();
        assert!(!legacy.remaining(now).is_zero());
        legacy.persist();
        legacy.offer(&version, false);
        assert_eq!(legacy.remaining(now), Duration::ZERO);
        let persisted: LinuxRetry = latch_core::config::try_load(LINUX_RETRY_FILE).unwrap();
        assert_eq!(persisted.backoff_version, 1);
        assert_eq!(persisted.remaining(now), Duration::ZERO);
        legacy.after_attempt(now);
        legacy.persist();
        let mut reloaded: LinuxRetry = latch_core::config::try_load(LINUX_RETRY_FILE).unwrap();
        reloaded.offer(&version, false);
        assert_eq!(reloaded.remaining(now), RETRY_AFTER);
        let offline_until = now + Duration::from_secs(24 * 3600);
        while now < offline_until {
            now += policy.manifest_failed(now);
            assert_eq!(policy.remaining(now), Duration::ZERO);
        }
        assert_eq!(policy.manifest.attempts, 8);
        // The next ordinary successful manifest check admits the known release.
        policy.offer(&version, false);
        assert_eq!(policy.remaining(now), Duration::ZERO);
        let ordinary_check = Instant::now();
        assert!(update::linux::automatic_update_due(
            &version,
            &Version::new(1, 0, 0),
            None,
            false,
            ordinary_check,
            ordinary_check
        ));
        for minutes in [15, 30, 60, 120, 240, 480, 960, 1440, 1440] {
            let delay = policy.after_attempt(now);
            assert_eq!(delay, Duration::from_secs(minutes * 60));
            policy.persist();
            policy = latch_core::config::try_load(LINUX_RETRY_FILE).unwrap();
            policy.offer(&version, false);
            assert_eq!(policy.remaining(now), delay);
            assert_eq!(
                policy.remaining(now + delay - Duration::from_secs(1)),
                Duration::from_secs(1)
            );
            assert_eq!(policy.remaining(now + delay), Duration::ZERO);
            now += delay;
        }
        policy.downloaded();
        assert_eq!(policy.remaining(now), Duration::ZERO);
        assert_eq!(policy.after_attempt(now), RETRY_AFTER);
        policy.installation.after_attempt(now);
        policy.installation.after_attempt(now);
        policy.downloaded();
        assert_eq!(policy.installation.attempts, 2);
        assert_eq!(policy.remaining(now), RETRY_AFTER * 2);
        policy.offer(&version, true);
        assert_eq!(policy.remaining(now), Duration::ZERO);
        assert_eq!(policy.after_attempt(now), RETRY_AFTER);
        policy.offer(&Version::new(999, 0, 1), false);
        assert_eq!(policy.after_attempt(now), RETRY_AFTER);
        policy.after_attempt(now);
        policy.succeeded();
        let cleared: LinuxRetry = latch_core::config::try_load(LINUX_RETRY_FILE).unwrap();
        assert_eq!(cleared.download.attempts, 0);
        assert_eq!(cleared.remaining(now), Duration::ZERO);
        assert_eq!(policy.after_attempt(now), RETRY_AFTER);
        policy.download.retry_at = u64::MAX;
        assert_eq!(policy.remaining(now), Duration::ZERO);
    }

    #[test]
    fn a_host_already_on_the_release_counts_as_updated() {
        let want = Version::new(4, 0, 3);
        assert!(runs_at_least(status_server("4.0.3"), &want, Duration::ZERO));
        assert!(runs_at_least(status_server("4.1.0"), &want, Duration::ZERO));
        assert!(!runs_at_least(
            status_server("4.0.2"),
            &want,
            Duration::ZERO
        ));
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        assert!(!runs_at_least(closed, &want, Duration::ZERO));
    }

    #[test]
    fn a_linux_host_behind_the_release_is_named_and_others_are_not() {
        let r = rel("4.1.2");
        let old = Version::new(4, 1, 1);
        let msg = manual_update_message("studio", "linux", &old, &r).expect("a line");
        assert!(msg.contains("studio") && msg.contains("4.1.1") && msg.contains("4.1.2"));
        assert!(msg.contains("latch-host --self-update"));
        assert_eq!(
            manual_update_message("studio", "linux", &Version::new(4, 1, 2), &r),
            None
        );
        for os in ["windows", "", "macOS"] {
            assert_eq!(manual_update_message("pc", os, &old, &r), None, "{os:?}");
        }
    }

    fn rel_with_mac_asset(v: &str, digest: &str) -> Release {
        Release {
            assets: vec![latch_core::update::Asset {
                name: MAC_ASSET.into(),
                url: String::new(),
                size: 1,
                sha256: Some(digest.into()),
            }],
            ..rel(v)
        }
    }

    #[test]
    fn a_failed_self_update_waits_and_one_that_cannot_work_waits_for_a_new_asset() {
        let now = Instant::now();
        let r = rel_with_mac_asset("4.1.2", "aa");
        assert!(self_update_due(None, &r, now));
        // A download that failed: again after a while, not every tick.
        let failed = SelfFailure::new(&r, &anyhow!("timed out"), now);
        assert!(!self_update_due(Some(&failed), &r, now));
        assert!(self_update_due(Some(&failed), &r, now + RETRY_AFTER));
        // A download that can never work (it says 4.1.1 inside): not again
        // for these bytes, at once for new ones or a new release.
        let unusable = SelfFailure::new(
            &r,
            &anyhow!("the download says 4.1.1, the release 4.1.2").context(Unusable),
            now,
        );
        assert!(!self_update_due(
            Some(&unusable),
            &r,
            now + 100 * RETRY_AFTER
        ));
        assert!(self_update_due(
            Some(&unusable),
            &rel_with_mac_asset("4.1.2", "bb"),
            now
        ));
        assert!(self_update_due(
            Some(&unusable),
            &rel_with_mac_asset("4.1.3", "aa"),
            now
        ));
    }

    #[test]
    fn pipe_and_eagain_are_retried() {
        assert!(is_transient(&anyhow!("connection closed")));
        assert!(is_transient(&anyhow!("timed out")));
        assert!(is_transient(&anyhow!("Broken pipe (os error 32)")));
        assert!(is_transient(&anyhow!(
            "Resource temporarily unavailable (os error 35)"
        )));
        assert!(!is_transient(&anyhow!(
            "GitHub refused the token (HTTP 401)"
        )));
        assert!(!is_transient(&anyhow!(
            "the upload is not a Windows executable"
        )));
    }
}
