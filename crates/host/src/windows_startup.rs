use anyhow::{Context, Result};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Command;
use windows::core::HSTRING;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenElevationType, TokenElevationTypeFull,
    TokenLinkedToken, TokenStatistics, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
    TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_STATISTICS,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, OpenEventW, OpenMutexW, OpenProcessToken,
    SetEvent, WaitForMultipleObjects, EVENT_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
};

const HANDOVER: &str = r"Local\LatchHostHandover";
/// A permanent contract between this version and every later one: an
/// updated exe is started with this variable naming an event, and must
/// open the update guard and set that event before its parent lets go.
/// A later version that drops it can't be installed by this one's update
/// (the update fails and rolls back; the host stays reachable).
const HANDOVER_READY: &str = "LATCH_HANDOVER_READY";
/// How long a new exe has to acknowledge, long enough for antivirus to scan
/// an executable it has never seen.
const HANDOVER_ACK_MS: u32 = 30_000;

fn own(handle: HANDLE) -> OwnedHandle {
    // SAFETY: the Win32 call returned a newly owned, valid handle.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn current_token() -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: the current process pseudo-handle is valid and token is an out pointer.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
    Ok(own(token))
}

// SAFETY: T must be the Windows struct for this information class.
unsafe fn token_info<T: Default>(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> Result<T> {
    let mut value = T::default();
    // SAFETY: the token stays open and value is writable for the given size.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            class,
            Some((&mut value as *mut T).cast()),
            std::mem::size_of::<T>() as u32,
            &mut 0,
        )?;
    }
    Ok(value)
}

pub(crate) fn elevated() -> Result<bool> {
    // SAFETY: TokenElevation writes TOKEN_ELEVATION.
    let elevation: TOKEN_ELEVATION =
        unsafe { token_info(&current_token()?, TokenElevation) }.context("read token elevation")?;
    Ok(elevation.TokenIsElevated != 0)
}

pub(crate) fn logon() -> Result<crate::watchdog::Logon> {
    use windows::Win32::Security::Authentication::Identity::{
        LsaFreeReturnBuffer, LsaGetLogonSessionData,
    };
    let mut token = current_token()?;
    // SAFETY: TokenElevationType writes TOKEN_ELEVATION_TYPE.
    let elevation: TOKEN_ELEVATION_TYPE = unsafe { token_info(&token, TokenElevationType) }?;
    if elevation == TokenElevationTypeFull {
        // UAC gives the elevated and limited halves of a sign-in different
        // LUIDs. Use the limited half, which also runs the logon task.
        // SAFETY: TokenLinkedToken writes TOKEN_LINKED_TOKEN with an owned handle.
        let linked: TOKEN_LINKED_TOKEN = unsafe { token_info(&token, TokenLinkedToken) }
            .context("open the linked logon token")?;
        token = own(linked.LinkedToken);
    }
    // SAFETY: TokenStatistics writes TOKEN_STATISTICS.
    let stats: TOKEN_STATISTICS =
        unsafe { token_info(&token, TokenStatistics) }.context("read logon session")?;
    let id = stats.AuthenticationId;
    // AuthenticationId is unique only until reboot. Bind the marker to
    // the sign-in time as well, including when the same LUID is reused.
    let mut data = std::ptr::null_mut();
    // SAFETY: id is from this user's token and data is a writable out pointer.
    unsafe { LsaGetLogonSessionData(&id, &mut data).ok() }.context("read sign-in time")?;
    anyhow::ensure!(!data.is_null(), "missing logon session data");
    // SAFETY: LSA returned a non-null session buffer. Copy the time before
    // freeing it and do not retain any pointers into the buffer.
    let time = unsafe {
        let time = (*data).LogonTime;
        LsaFreeReturnBuffer(data.cast()).ok()?;
        time
    };
    Ok(crate::watchdog::Logon {
        luid: ((id.HighPart as u64) << 32) | u64::from(id.LowPart),
        time,
    })
}

/// Hold a reference to the mutex for its lifetime. No thread takes ownership
/// of the mutex itself, so the service and both children can hold it together.
pub(crate) fn hold_handover() -> Result<OwnedHandle> {
    acquire_handover(HANDOVER)
}

fn acquire_handover(name: &str) -> Result<OwnedHandle> {
    // SAFETY: the name lives through the call; the handle is not inheritable.
    unsafe { CreateMutexW(None, false, &HSTRING::from(name)) }
        .map(own)
        .context("hold the update handover guard")
}

pub(crate) fn handover_active() -> Result<bool> {
    handover_exists(HANDOVER)
}

fn handover_exists(name: &str) -> Result<bool> {
    // SAFETY: the name lives through the call; any returned handle is owned.
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, &HSTRING::from(name)) } {
        Ok(handle) => {
            drop(own(handle));
            Ok(true)
        }
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(false),
        // An unelevated launch may see a guard created by an elevated host.
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(true),
        Err(e) => Err(e).context("check the update handover guard"),
    }
}

/// A child signals only after acquiring the same guard. The parent keeps
/// its own handle until then, including when handing back a rolled-back exe.
pub(crate) fn hold_child_handover() -> Result<OwnedHandle> {
    acknowledge_handover(HANDOVER)
}

fn acknowledge_handover(guard_name: &str) -> Result<OwnedHandle> {
    let guard = acquire_handover(guard_name)?;
    if let Some(name) = std::env::var_os(HANDOVER_READY) {
        // SAFETY: the name lives through the call and the event handle is owned.
        let event = own(unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &HSTRING::from(name)) }?);
        // SAFETY: the event handle is owned and open.
        unsafe { SetEvent(HANDLE(event.as_raw_handle())) }?;
    }
    Ok(guard)
}

pub(crate) fn spawn_handover(command: &mut Command) -> Result<std::process::Child> {
    spawn_with_deadline(command, HANDOVER_ACK_MS)
}

fn spawn_with_deadline(command: &mut Command, timeout_ms: u32) -> Result<std::process::Child> {
    let name = format!(
        r"Local\LatchHostHandoverReady-{:032x}",
        rand::random::<u128>()
    );
    // SAFETY: the name lives through the call and the event handle is owned.
    let event = own(unsafe { CreateEventW(None, true, false, &HSTRING::from(&name)) }?);
    let mut child = command.env(HANDOVER_READY, name).spawn()?;
    // A child that cannot start (e.g. a missing DLL) cannot acknowledge.
    // Wait for either signal so it needn't exhaust the full deadline.
    let handles = [HANDLE(event.as_raw_handle()), HANDLE(child.as_raw_handle())];
    // SAFETY: both owned handles stay open for the entire wait.
    if unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) } == WAIT_OBJECT_0 {
        return Ok(child);
    }
    let _ = child.kill();
    let _ = child.wait();
    anyhow::bail!("the handover child did not acquire the update guard");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handover_guard_stays_up_until_the_last_holder_leaves() {
        let name = format!(
            r"Local\LatchThrowawayHandover-{:032x}",
            rand::random::<u128>()
        );
        assert!(!handover_exists(&name).unwrap());
        let service = acquire_handover(&name).unwrap();
        let watcher = acquire_handover(&name).unwrap();
        drop(service);
        assert!(handover_exists(&name).unwrap());
        let replacement = acquire_handover(&name).unwrap();
        drop(watcher);
        assert!(handover_exists(&name).unwrap());
        drop(replacement);
        assert!(!handover_exists(&name).unwrap());
    }

    #[test]
    fn handover_child() {
        let Ok(name) = std::env::var("LATCH_TEST_GUARD") else {
            return;
        };
        if name == "exit" {
            return;
        }
        let _guard = (name != "hang").then(|| acknowledge_handover(&name).unwrap());
        // The parent kills and reaps this process after the assertion.
        std::thread::sleep(std::time::Duration::from_secs(45));
    }

    #[test]
    fn only_a_child_holding_the_guard_can_complete_the_handoff() {
        let child = |name: &str| {
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", "windows_startup::tests::handover_child"])
                .env("LATCH_TEST_GUARD", name);
            command
        };
        let name = format!(r"Local\LatchTestGuard-{:032x}", rand::random::<u128>());
        let parent = acquire_handover(&name).unwrap();
        let mut replacement = spawn_handover(&mut child(&name)).unwrap();
        drop(parent);
        let covered = handover_exists(&name).unwrap();
        replacement.kill().unwrap();
        replacement.wait().unwrap();
        assert!(covered);
        assert!(!handover_exists(&name).unwrap());
        assert!(spawn_handover(&mut child("exit")).is_err());
        assert!(spawn_with_deadline(&mut child("hang"), 50).is_err());
    }

    #[test]
    fn the_current_sign_in_has_a_stable_identity() {
        let first = logon().unwrap();
        assert!(first.time > 0);
        assert_eq!(first, logon().unwrap());
    }
}
