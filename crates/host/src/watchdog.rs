//! The Windows logon task may recover a crash, but must leave a deliberate
//! Stop alone. Keep the decision independent of Task Scheduler and Win32.
use anyhow::{Context, Result};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Logon {
    pub luid: u64,
    pub time: i64,
}

impl Logon {
    fn key(&self) -> String {
        format!("{:016x}-{:016x}", self.luid, self.time)
    }

    fn record(&self, path: &Path) -> Result<()> {
        std::fs::write(path, self.key()).context("write the stop marker")
    }

    fn stopped(&self, path: &Path) -> Result<bool> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(bytes == self.key().as_bytes()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).context("read the stop marker"),
        }
    }
}

#[cfg(windows)]
use crate::windows_startup::logon;

// The Linux service subprocess tests exercise the same file and HTTP paths.
#[cfg(all(test, not(windows)))]
fn logon() -> Result<Logon> {
    Ok(Logon { luid: 1, time: 1 })
}

fn marker() -> Result<PathBuf> {
    Ok(latch_core::config::data_dir()?.join("stopped-logon"))
}

pub(crate) fn record_stop() -> Result<()> {
    logon()?.record(&marker()?)
}

pub(crate) fn stopped_this_logon() -> Result<bool> {
    logon()?.stopped(&marker()?)
}

pub(crate) fn clear_stop() -> Result<()> {
    match std::fs::remove_file(marker()?) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result.context("clear the stop marker"),
    }
}

/// Run again with the port held. A quit, update or setting change can
/// happen between the first probe and the previous listener going away.
pub(crate) fn should_exit(
    handover: impl FnOnce() -> Result<bool>,
    service_alive: impl FnOnce() -> bool,
) -> Result<bool> {
    Ok(handover()?
        || service_alive()
        || !crate::config::HostConfig::try_load()?.start_with_windows
        || stopped_this_logon()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_survives_task_retries_but_not_sign_out_or_reboot() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("stopped-logon");
        let session = Logon { luid: 42, time: 7 };
        assert!(!session.stopped(&marker).unwrap());
        session.record(&marker).unwrap();
        for _ in 0..2 {
            assert!(session.stopped(&marker).unwrap());
        }
        for next in [Logon { luid: 43, time: 7 }, Logon { luid: 42, time: 8 }] {
            assert!(!next.stopped(&marker).unwrap());
        }
        std::fs::write(&marker, b"partial").unwrap();
        assert!(!session.stopped(&marker).unwrap());
        assert!(session.stopped(dir.path()).is_err());
        assert!(session.record(dir.path()).is_err());
    }

    #[test]
    fn a_watchdog_tick_checks_handover_before_probing_the_service() {
        assert!(should_exit(|| Ok(true), || panic!("port in transition")).unwrap());
        assert!(should_exit(|| anyhow::bail!("query failed"), || panic!()).is_err());
        assert!(should_exit(|| Ok(false), || true).unwrap());
    }
}
