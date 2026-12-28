//! Capture deadlines across desktop switches, independent of the GPU.
use std::time::{Duration, Instant};

/// How long a stream waits for its own desktop to come back after Windows
/// took it, with no helper to show the secure desktop meanwhile.
const OWN_LIMIT: Duration = Duration::from_secs(5);
/// The same while the SYSTEM helper starts: the task and its agent in this
/// session, until it grants a mapping.
pub(super) const HELPER_LIMIT: Duration = Duration::from_secs(15);
/// How long a mapping the helper granted may go without its first frame.
/// Counted from the grant: starting the helper may take longer than this.
const FIRST_FRAME: Duration = Duration::from_secs(5);
/// A loss that is not an access denial (a mode change, a driver reset)
/// usually ends by itself; the helper is asked only once it lasts this long.
const HELPER_AFTER: Duration = Duration::from_secs(1);

/// Where frames come from while the host cannot duplicate its own desktop.
/// Kept apart from the GPU work so the switching can be tested.
#[derive(Debug, Default)]
pub(super) struct Fallback {
    /// When the host's own duplication went away (or, after a resize, when
    /// the helper was asked again); `None` while it works.
    lost: Option<Instant>,
    /// Setup installed the helper.
    installed: bool,
    /// The helper could not serve this loss: an older one, or it failed.
    /// The next loss asks again.
    failed: bool,
    phase: Phase,
}
/// How far the helper got with this loss.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    /// Asked; no mapping yet.
    Connecting,
    /// A mapping, granted then, but no frame in it yet. Until one comes,
    /// the stream ends [`FIRST_FRAME`] after the grant: a helper that
    /// connects and then sends nothing must not freeze the last picture
    /// forever.
    Awaiting(Instant),
    /// Frames came: the stream lasts as long as the secure desktop does,
    /// even while it is still and nothing new arrives.
    Serving,
}
impl Fallback {
    pub(super) fn new(helper_installed: bool) -> Self {
        Self {
            installed: helper_installed,
            ..Default::default()
        }
    }
    /// No helper serves this loss, so the stream ends after [`OWN_LIMIT`]
    /// as it did before there was one.
    fn unavailable(&self) -> bool {
        !self.installed || self.failed
    }
    pub(super) fn lose(&mut self, now: Instant) {
        self.lost.get_or_insert(now);
    }
    /// The host duplicates its own desktop again; any helper is let go.
    pub(super) fn regain(&mut self) {
        self.lost = None;
        self.failed = false;
        self.phase = Phase::Idle;
    }
    /// Whether to ask the helper now. `denied`: the last attempt to
    /// duplicate was refused, as on the secure desktop.
    pub(super) fn wants_helper(&self, now: Instant, denied: bool) -> bool {
        !self.unavailable()
            && self.phase == Phase::Idle
            && self
                .lost
                .is_some_and(|t| denied || now.saturating_duration_since(t) >= HELPER_AFTER)
    }
    pub(super) fn connecting(&mut self) {
        self.phase = Phase::Connecting;
    }
    /// The helper granted a mapping at `granted` (when it did, not when
    /// the stream noticed); its first frame is still to come.
    pub(super) fn connected(&mut self, granted: Instant) {
        self.phase = Phase::Awaiting(granted);
    }
    /// A frame from the helper arrived at `now`. One that came after the
    /// limit is refused, and the limit stands: it ends the stream.
    pub(super) fn served(&mut self, now: Instant) -> bool {
        if self.expired(now) {
            return false;
        }
        self.phase = Phase::Serving;
        true
    }
    pub(super) fn serving(&self) -> bool {
        self.phase == Phase::Serving
    }
    /// The output changed size, which ends the helper's mapping: it is
    /// asked again, with a fresh [`HELPER_LIMIT`] for the new one.
    pub(super) fn renegotiate(&mut self, now: Instant) {
        self.phase = Phase::Connecting;
        self.lost = Some(now);
    }
    pub(super) fn failed(&mut self) {
        self.failed = true;
        self.phase = Phase::Idle;
    }
    /// When the stream ends unless its own desktop or the helper's frames
    /// come back first; `None` while nothing limits it.
    fn deadline(&self) -> Option<Instant> {
        let lost = self.lost?;
        if self.unavailable() {
            return Some(lost + OWN_LIMIT);
        }
        match self.phase {
            Phase::Serving => None,
            Phase::Awaiting(granted) => Some(granted + FIRST_FRAME),
            Phase::Idle | Phase::Connecting => Some(lost + HELPER_LIMIT),
        }
    }
    /// The stream should end: neither its own desktop nor the helper's
    /// frames came back in time.
    pub(super) fn expired(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|end| now >= end)
    }
    /// `wait`, cut to what is left before the deadline, so a wait for the
    /// helper never runs past it.
    pub(super) fn capped(&self, now: Instant, wait: Duration) -> Duration {
        self.deadline()
            .map_or(wait, |end| wait.min(end.saturating_duration_since(now)))
    }
    /// Whether the last picture may be repeated meanwhile: only while the
    /// helper can still take over, so a stream without one never shows a
    /// stale desktop.
    pub(super) fn keeps_picture(&self) -> bool {
        !self.unavailable()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_helper_a_lost_desktop_ends_the_stream_after_five_seconds() {
        let t = Instant::now();
        let mut f = Fallback::new(false);
        assert!(!f.expired(t + Duration::from_secs(60)), "nothing lost yet");
        f.lose(t);
        f.lose(t + Duration::from_secs(3)); // a second loss keeps the first time
        assert!(!f.keeps_picture(), "no stale desktop without a helper");
        assert!(!f.wants_helper(t + Duration::from_secs(4), true));
        assert!(!f.expired(t + Duration::from_millis(4999)));
        assert!(f.expired(t + OWN_LIMIT));
        f.regain();
        assert!(!f.expired(t + Duration::from_secs(60)));
    }
    #[test]
    fn the_helper_takes_over_a_denied_desktop_until_the_own_one_returns() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        assert!(f.keeps_picture());
        // A denial (the secure desktop) asks at once; another loss waits.
        assert!(f.wants_helper(t, true));
        assert!(!f.wants_helper(t + Duration::from_millis(500), false));
        assert!(f.wants_helper(t + HELPER_AFTER, false));
        f.connecting();
        assert!(
            !f.wants_helper(t + Duration::from_secs(2), true),
            "asked once"
        );
        // Starting the helper gets longer than a plain loss, not forever.
        assert!(!f.expired(t + OWN_LIMIT));
        assert!(f.expired(t + HELPER_LIMIT));
        let granted = t + Duration::from_secs(2);
        f.connected(granted);
        assert!(!f.wants_helper(granted, true));
        // Connected but no frame yet: the first frame's limit, so a helper
        // that never sends one cannot freeze the old picture.
        assert!(!f.expired(granted + FIRST_FRAME - Duration::from_millis(1)));
        assert!(f.expired(granted + FIRST_FRAME));
        assert!(f.served(granted + Duration::from_secs(1)));
        // Serving frames, the stream lasts as long as the secure desktop.
        assert!(!f.expired(t + Duration::from_secs(3600)));
        f.regain();
        assert!(!f.serving() && f.lost.is_none() && f.phase == Phase::Idle);
        // The next prompt asks again.
        f.lose(t + Duration::from_secs(10));
        assert!(f.wants_helper(t + Duration::from_secs(10), true));
    }
    #[test]
    fn a_helper_that_fails_falls_back_to_the_old_limit_for_that_loss() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        f.failed();
        assert!(!f.keeps_picture());
        assert!(
            f.expired(t + OWN_LIMIT),
            "an older helper ends it as before"
        );
        assert!(
            !f.wants_helper(t + Duration::from_secs(6), true),
            "once per loss"
        );
        // The next prompt asks again: a helper that died may be back.
        f.regain();
        f.lose(t + Duration::from_secs(20));
        assert!(f.keeps_picture());
        assert!(f.wants_helper(t + Duration::from_secs(20), true));
        // Serving, then failing mid-way, also ends it once the limit passed.
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        f.connected(t);
        assert!(f.served(t));
        assert!(!f.expired(t + Duration::from_secs(30)));
        f.failed();
        assert!(f.expired(t + Duration::from_secs(30)));
    }
    #[test]
    fn a_resize_asks_the_helper_again_with_a_fresh_limit() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        f.connected(t);
        assert!(f.served(t));
        // Long into the secure desktop, its size changes: the helper ends
        // that mapping, and is asked for one of the new size.
        let resized = t + Duration::from_secs(600);
        f.renegotiate(resized);
        assert!(!f.unavailable() && f.keeps_picture(), "not a failure");
        assert!(!f.wants_helper(resized, true), "already asked again");
        assert!(!f.expired(resized + OWN_LIMIT));
        assert!(f.expired(resized + HELPER_LIMIT), "connecting is bounded");
        // The new mapping gets the same time to show its first frame...
        let granted = resized + Duration::from_secs(3);
        f.connected(granted);
        assert!(!f.expired(granted + FIRST_FRAME - Duration::from_millis(1)));
        assert!(f.expired(granted + FIRST_FRAME));
        // ...and once it does, serves on.
        assert!(f.served(granted + Duration::from_secs(1)));
        assert!(!f.expired(resized + Duration::from_secs(3600)));
    }
    #[test]
    fn a_granted_mapping_that_sends_nothing_ends_the_stream() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        let granted = t + Duration::from_secs(1);
        f.connected(granted);
        // Well before the helper's start limit: the first frame's limit
        // counts from the grant, and nothing later lifts it but a frame.
        assert!(!f.expired(granted + FIRST_FRAME - Duration::from_millis(1)));
        assert!(f.expired(granted + FIRST_FRAME));
        assert!(f.expired(t + HELPER_LIMIT));
        assert!(f.expired(t + Duration::from_secs(3600)), "never freezes");
        assert!(!f.wants_helper(t + Duration::from_secs(3600), true));
    }
    #[test]
    fn a_slow_cold_start_still_gets_its_first_frame_time() {
        // Opening on the secure desktop: the task, the agent and the grant
        // took longer than a frame's limit, and the grant still counts.
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        let granted = t + Duration::from_secs(9);
        f.connected(granted);
        assert!(!f.expired(granted));
        assert!(!f.expired(granted + FIRST_FRAME - Duration::from_millis(1)));
        assert!(f.expired(granted + FIRST_FRAME));
        // So does a grant late in an active stream's start limit.
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        let granted = t + HELPER_LIMIT - Duration::from_millis(100);
        f.connected(granted);
        assert!(!f.expired(t + HELPER_LIMIT));
        assert!(f.expired(granted + FIRST_FRAME));
        assert!(f.served(granted + FIRST_FRAME - Duration::from_millis(1)));
        assert!(!f.expired(granted + FIRST_FRAME));
    }
    #[test]
    fn a_first_frame_after_the_limit_does_not_lift_it() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        let granted = t + Duration::from_secs(2);
        f.connected(granted);
        // A wait that began just before the limit hands over a frame just
        // after it: refused, and the stream still ends.
        assert!(!f.served(granted + FIRST_FRAME));
        assert!(!f.serving() && f.phase == Phase::Awaiting(granted));
        assert!(f.expired(granted + FIRST_FRAME));
        assert!(!f.served(granted + Duration::from_secs(3600)));
        assert!(
            f.expired(granted + Duration::from_secs(3600)),
            "never lifted"
        );
        // The same for a frame that comes after the start limit, with no
        // grant noticed at all.
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        assert!(!f.served(t + HELPER_LIMIT));
        assert!(f.expired(t + HELPER_LIMIT));
    }
    #[test]
    fn waits_for_the_helper_stop_at_the_deadline() {
        let t = Instant::now();
        let long = Duration::from_secs(60);
        let mut f = Fallback::new(true);
        assert_eq!(f.capped(t, long), long, "nothing lost: no limit");
        f.lose(t);
        f.connecting();
        // Connecting: what is left of the start limit.
        assert_eq!(f.capped(t, long), HELPER_LIMIT);
        let at = t + Duration::from_secs(14);
        assert_eq!(f.capped(at, long), Duration::from_secs(1));
        assert_eq!(
            f.capped(at, Duration::from_millis(100)),
            Duration::from_millis(100)
        );
        assert_eq!(f.capped(t + HELPER_LIMIT, long), Duration::ZERO);
        assert_eq!(f.capped(t + long, long), Duration::ZERO);
        // Awaiting the first frame: what is left of its limit.
        let granted = t + Duration::from_secs(3);
        f.connected(granted);
        let at = granted + FIRST_FRAME - Duration::from_millis(20);
        assert_eq!(
            f.capped(at, Duration::from_millis(100)),
            Duration::from_millis(20)
        );
        assert_eq!(f.capped(granted + FIRST_FRAME, long), Duration::ZERO);
        // Serving: the secure desktop may stay still for as long as it is up.
        assert!(f.served(granted));
        assert_eq!(f.capped(t + Duration::from_secs(3600), long), long);
        // No helper: the old limit.
        f.failed();
        assert_eq!(
            f.capped(t + Duration::from_secs(4), long),
            Duration::from_secs(1)
        );
    }
    #[test]
    fn a_grant_counts_from_when_it_happened_not_when_it_was_noticed() {
        let t = Instant::now();
        let mut f = Fallback::new(true);
        f.lose(t);
        f.connecting();
        // Granted 2 s in; the stream, busy elsewhere, polls 4 s after that.
        let granted = t + Duration::from_secs(2);
        let noticed = granted + Duration::from_secs(4);
        f.connected(granted);
        // Only what is left of the grant's limit, not a fresh one from the poll.
        assert_eq!(
            f.capped(noticed, Duration::from_secs(60)),
            FIRST_FRAME - Duration::from_secs(4)
        );
        assert!(f.expired(granted + FIRST_FRAME));
        assert!(f.expired(noticed + Duration::from_secs(1)));
        assert!(!f.served(noticed + Duration::from_secs(1)));
        assert!(f.served(noticed));
    }
}
