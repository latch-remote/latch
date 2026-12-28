//! Latch. One executable, two jobs:
//!
//! * `--background`: the control service other machines talk to.
//! * no flags: the window — a list of machines to connect to, and setup
//!   to share this one.
//!
//! `--replaces <pid>` is how an update hands over.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{Context, Result};
use clap::Parser;
use latch_core::config::data_dir;
use latch_host::logfile::RotatingLog;
use latch_host::product::NodeApp;
use latch_host::service::{self, Service};

#[derive(Parser, Debug)]
#[command(
    name = "latch-host",
    version,
    about = "Latch: your machines, on any of your machines"
)]
struct Args {
    /// Run the control service with no window.
    #[arg(long)]
    background: bool,
    /// Start from the Windows logon watchdog.
    #[arg(long, hide = true, requires = "background", conflicts_with_all = ["replaces", "probation", "probation_version", "probation_exe"])]
    scheduled: bool,
    /// Started by an update: wait for this process to give up the port.
    #[arg(long, requires = "background")]
    replaces: Option<u32>,
    /// Started by an update from the executable it retired: watch the new
    /// service (this process id) and put the retired one back if it never
    /// answers. See `update::probation`.
    #[arg(
        long,
        value_name = "PID",
        hide = true,
        requires_all = ["background", "probation_version", "probation_exe"]
    )]
    probation: Option<u32>,
    #[arg(long, hide = true)]
    probation_version: Option<String>,
    #[arg(long, hide = true)]
    probation_exe: Option<std::path::PathBuf>,
    /// Check and install a Linux release through the running local service.
    #[cfg(target_os = "linux")]
    #[arg(long, conflicts_with_all = ["background", "setup", "setup_elevated", "uninstall", "linux_update"])]
    self_update: bool,
    /// Internal Linux update supervisor, started outside latch.service.
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires_all = ["linux_update_exe", "linux_update_pid"])]
    linux_update: Option<String>,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "linux_update")]
    linux_update_exe: Option<std::path::PathBuf>,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "linux_update")]
    linux_update_pid: Option<u32>,
    #[cfg(target_os = "linux")]
    #[arg(long, hide = true, requires = "linux_update")]
    linux_update_systemd: bool,
    /// Set up sharing, then exit. Used by Mac/Linux
    /// setup and by the Docker node; on Windows this is the same path as
    /// Share this machine (UAC).
    #[arg(long, conflicts_with_all = ["background"])]
    setup: bool,
    /// Undo setup and the installer: stop the service and remove its login
    /// item, firewall rules, tasks and the power settings setup changed
    /// (Windows asks for an administrator once). The program and its
    /// settings stay.
    #[arg(long, conflicts_with_all = ["background", "setup", "setup_elevated"])]
    uninstall: bool,
    /// Run setup as administrator. The unelevated panel launches this so
    /// the script is generated after UAC, not from a user-writable file.
    #[arg(long, conflicts_with_all = ["background"])]
    setup_elevated: bool,
    /// Accepted from 5.0.0's panel and docs, and ignored: the elevated step
    /// writes nothing under a folder its caller names.
    #[arg(long, value_name = "DIR", requires = "setup_elevated", hide = true)]
    local_app_data: Option<std::path::PathBuf>,
    /// The installed latch-host.exe the firewall rules name, passed by the
    /// staging step to the copy it runs from Program Files.
    #[arg(long, value_name = "EXE", requires_all = ["setup_elevated", "for_user", "elevated_input"], hide = true)]
    program: Option<std::path::PathBuf>,
    /// The user who asked for setup, unelevated (their SID), passed by the
    /// staging step: the administrator who approved the prompt may be
    /// someone else. Checked before setup uses it.
    #[arg(long, value_name = "SID", requires = "program", hide = true)]
    for_user: Option<String>,
    /// That user's "Control windows that run as administrator" setting,
    /// which the elevated step cannot read from another account.
    #[arg(long, value_name = "BOOL", requires = "program", hide = true)]
    elevated_input: Option<bool>,
}

/// The log file under the data directory, if this run keeps one. The
/// elevated setup step keeps none: the data directory is the signed-in
/// user's, and an administrator's process must not write where that user
/// can point a link (setup.log is written beside its protected copy).
fn log_file(args: &Args) -> Option<&'static str> {
    #[cfg(target_os = "linux")]
    if args.linux_update.is_some() {
        return Some("update.log");
    }
    if args.setup_elevated {
        None
    } else if args.background {
        Some("service.log")
    } else {
        Some("panel.log")
    }
}

fn main() -> Result<()> {
    // The elevated input helper setup registers: nothing of the host runs.
    #[cfg(windows)]
    if latch_engine::windows::run_input_helper() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if latch_engine::linux::run_helper() {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if latch_client::refresh::run_helper() {
        return Ok(());
    }
    let args = Args::parse();
    if args.scheduled && service::scheduled_should_exit()? {
        return Ok(());
    }
    // Before anything can replace it: which file this process is.
    let _ = service::started_from();
    let log = log_file(&args);
    init_logging(log);
    install_panic_hook(log.and_then(|log| data_dir().ok().map(|d| d.join(log))));
    #[cfg(target_os = "linux")]
    {
        // Supervisor flags must run before helper dispatch, service startup or UI.
        if let Some(version) = args.linux_update {
            return latch_host::update::linux::supervise(
                args.linux_update_exe
                    .as_deref()
                    .context("update executable")?,
                args.linux_update_pid.context("update process")?,
                &semver::Version::parse(&version)?,
                args.linux_update_systemd,
            )
            .inspect_err(|e| {
                tracing::error!("Linux update failed: {}", service::service_problem(e))
            });
        }
        if args.self_update {
            return latch_host::update::linux::request_update();
        }
    }
    #[cfg(target_os = "macos")]
    if let Err(e) = latch_host::unix_setup::adopt_legacy_bundle(args.background) {
        // Only returns when there was nothing to move or the move failed;
        // either way this copy runs from where it is.
        tracing::warn!(
            "could not move into Latch.app: {}",
            service::service_problem(&e)
        );
    }
    if let (Some(pid), Some(version), Some(exe)) =
        (args.probation, &args.probation_version, &args.probation_exe)
    {
        return latch_host::update::probation(exe, pid, version).inspect_err(|e| {
            tracing::error!("the update watcher failed: {}", service::service_problem(e));
        });
    }
    if args.background {
        // Started by a window or a supervisor, nobody sees stderr: the
        // reason it could not start belongs in its log.
        let run = move || Service::run_background(args.replaces.is_some(), args.scheduled);
        #[cfg(target_os = "macos")]
        let result = latch_engine::mac::with_main_queue(run);
        #[cfg(not(target_os = "macos"))]
        let result = run();
        return result.inspect_err(|e| {
            tracing::error!(
                "the service could not start: {}",
                service::service_problem(e)
            )
        });
    }
    if args.setup {
        return run_setup();
    }
    if args.setup_elevated {
        return latch_host::setup::run_as_admin(
            args.program.as_deref(),
            args.for_user.as_deref(),
            args.elevated_input,
        );
    }
    if args.uninstall {
        let result = latch_host::setup::uninstall();
        let text = match &result {
            Ok(done) => done.join("\n"),
            Err(e) => format!("{e:#}"),
        };
        latch_host::setup::tell("Uninstall Latch", &text, result.is_err());
        return result.map(drop);
    }
    if service::starts_with_window(&latch_host::config::HostConfig::load()) {
        service::ensure_service_running();
    }
    eframe::run_native(
        "Latch",
        latch_client::native_options(),
        Box::new(|cc| Ok(Box::new(NodeApp::new(cc)))),
    )
    .map_err(|e| anyhow::anyhow!("{e}"))
}

fn run_setup() -> Result<()> {
    let exe = std::env::current_exe()?;
    // Read only: an administrator may run --setup, and the elevated
    // process must neither write to the user's folder nor start PowerShell
    // to migrate it.
    latch_host::setup::run(&latch_host::setup::Plan {
        elevated_input: latch_host::config::HostConfig::load_read_only().elevated_input,
        exe: &exe,
        adapter: "",
        adapter_description: "",
    })
}

/// What is logged when RUST_LOG says nothing.
///
/// wgpu's Vulkan backend warns once for every presented frame whose
/// swapchain reports suboptimal (`wgpu-hal`, `vulkan/mod.rs`). On the Windows test PC
/// that is every frame the window draws, and it was **every line** of a
/// 32 MB `panel.log` — the condition is normal and wgpu recreates the
/// swapchain itself, so there is nothing to act on. Latch stays at info
/// and that one target is heard from only when it is an error.
///
/// The PulseAudio client (Linux desktop audio) logs "Reactor error: Client
/// disconnected" at error level whenever Latch closes its capture stream at
/// the end of a session, which is every session; a capture that really
/// fails is reported by the engine itself ("sound stopped: …").
const DEFAULT_LOG: &str = "info,wgpu_hal=error,pulseaudio::client::reactor=off";

/// Release builds abort on a panic, in any thread. Without this the reason
/// went to stderr, which nothing keeps (a launchd agent, a Windows Run-key
/// process), and the log simply stopped. The line is appended to `log`
/// directly rather than through tracing, whose writer may be the very lock
/// the panic happened under; the default hook still runs after it.
fn install_panic_hook(log: Option<std::path::PathBuf>) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let line = panic_line(
            latch_core::dates::now_unix(),
            std::thread::current().name(),
            &info.to_string(),
        );
        if let Some(path) = &log {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = f.write_all(line.as_bytes());
            }
        }
        previous(info);
    }));
}

/// `2026-10-17T16:46:33Z ERROR panic in thread 'main': <message and place>`,
/// in the log's own format.
fn panic_line(unix: u64, thread: Option<&str>, info: &str) -> String {
    format!(
        "{} ERROR panic in thread '{}': {}\n",
        latch_core::dates::utc_timestamp(unix),
        thread.unwrap_or("unnamed"),
        info.replace('\n', " ")
    )
}

/// Logs go to a file in the data directory: neither mode has a console.
fn init_logging(file: Option<&str>) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG));
    let sink: Box<dyn std::io::Write + Send> = match file
        .context("no log file")
        .and_then(|file| Ok(RotatingLog::open(data_dir()?.join(file))?))
    {
        Ok(f) => Box::new(f),
        Err(_) => Box::new(std::io::stderr()),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(sink))
        .init();
}

#[cfg(test)]
mod tests {
    use super::{log_file, panic_line, Args, DEFAULT_LOG};
    use clap::Parser;
    use tracing_subscriber::EnvFilter;

    #[test]
    fn scheduled_is_only_a_background_start() {
        assert!(Args::try_parse_from(["latch-host", "--scheduled"]).is_err());
        assert!(Args::try_parse_from([
            "latch-host",
            "--background",
            "--scheduled",
            "--probation",
            "42",
            "--probation-version",
            "9.0.0",
            "--probation-exe",
            "latch-host.exe",
        ])
        .is_err());
        assert!(
            Args::try_parse_from(["latch-host", "--background", "--scheduled"])
                .unwrap()
                .scheduled
        );
        assert!(Args::try_parse_from([
            "latch-host",
            "--background",
            "--scheduled",
            "--replaces",
            "1",
        ])
        .is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_update_arguments_keep_the_supervisor_and_request_distinct() {
        let request = Args::try_parse_from(["latch-host", "--self-update"]).unwrap();
        assert!(request.self_update);
        assert!(Args::try_parse_from(["latch-host", "--self-update", "--background"]).is_err());
        assert!(Args::try_parse_from(["latch-host", "--linux-update", "999.0.0"]).is_err());
        assert!(Args::try_parse_from(["latch-host", "--linux-update-systemd"]).is_err());
        let supervisor = Args::try_parse_from([
            "latch-host",
            "--linux-update",
            "999.0.0",
            "--linux-update-exe",
            "/home/ada/Latch bin/latch-host",
            "--linux-update-pid",
            "123",
            "--linux-update-systemd",
        ])
        .unwrap();
        assert_eq!(supervisor.linux_update_pid, Some(123));
        assert!(supervisor.linux_update_systemd);
        assert_eq!(log_file(&supervisor), Some("update.log"));
    }

    /// The elevated step opens no file under the data directory, and a
    /// caller-supplied folder changes nothing (IN-02).
    #[test]
    fn the_elevated_step_logs_into_no_user_folder() {
        let before = std::env::var_os("LOCALAPPDATA");
        let args = Args::try_parse_from([
            "latch-host",
            "--setup-elevated",
            "--local-app-data",
            r"C:\Users\someone\junction",
        ])
        .unwrap();
        assert_eq!(log_file(&args), None);
        assert_eq!(std::env::var_os("LOCALAPPDATA"), before);
        // The staged copy cannot infer either choice from the account
        // that answered the administrator prompt.
        for extra in [
            vec![],
            vec!["--for-user", "S-1-5-21-1-2-3-1001"],
            vec!["--elevated-input", "true"],
            vec![
                "--for-user",
                "S-1-5-21-1-2-3-1001",
                "--elevated-input",
                "perhaps",
            ],
        ] {
            let args = ["latch-host", "--setup-elevated", "--program", "x.exe"];
            assert!(Args::try_parse_from(args.into_iter().chain(extra)).is_err());
        }
        // The staging step names the user setup is for, and their setting.
        let staged = Args::try_parse_from([
            "latch-host",
            "--setup-elevated",
            "--program",
            r"C:\Users\Ada\AppData\Local\Latch\latch-host.exe",
            "--for-user",
            "S-1-5-21-1-2-3-1001",
            "--elevated-input",
            "true",
        ])
        .unwrap();
        assert_eq!(log_file(&staged), None);
        assert_eq!(staged.for_user.as_deref(), Some("S-1-5-21-1-2-3-1001"));
        assert_eq!(staged.elevated_input, Some(true));
        assert!(Args::try_parse_from([
            "latch-host",
            "--setup-elevated",
            "--for-user",
            "S-1-5-21-1-2-3-1001"
        ])
        .is_err());
        assert!(Args::try_parse_from(["latch-host", "--program", "x.exe"]).is_err());
        assert!(Args::try_parse_from(["latch-host", "--uninstall", "--background"]).is_err());
        let uninstall = Args::try_parse_from(["latch-host", "--uninstall"]).unwrap();
        assert_eq!(log_file(&uninstall), Some("panel.log"));
        let service = Args::try_parse_from(["latch-host", "--background"]).unwrap();
        assert_eq!(log_file(&service), Some("service.log"));
        let window = Args::try_parse_from(["latch-host"]).unwrap();
        assert_eq!(log_file(&window), Some("panel.log"));
    }

    #[test]
    fn a_panic_leaves_a_line_in_the_log() {
        let line = panic_line(
            1_792_258_000,
            Some("refresh"),
            "panicked at crates/host/src/service.rs:212:9:\nindex out of bounds",
        );
        assert!(line.starts_with("2026-10-17T"), "{line}");
        assert!(
            line.contains("panic in thread 'refresh': panicked at crates/host/src/service.rs:212:9: index out of bounds"),
            "{line}"
        );
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1);
        assert!(panic_line(0, None, "x").contains("thread 'unnamed'"));
    }

    /// A typo here would be silent: `EnvFilter` drops directives it cannot
    /// parse and carries on, so a broken default would quietly restore the
    /// per-frame flood rather than fail the build.
    #[test]
    fn the_default_filter_parses_and_keeps_both_directives() {
        let parsed = EnvFilter::builder()
            .parse(DEFAULT_LOG)
            .expect("DEFAULT_LOG is a valid filter")
            .to_string();
        assert!(parsed.contains("wgpu_hal=error"), "{parsed}");
        assert!(parsed.contains("info"), "{parsed}");
    }
}
