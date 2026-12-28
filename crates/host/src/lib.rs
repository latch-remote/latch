//! Latch node: control service, streaming engine setup, and the unified
//! window that both views other machines and shares this one.

pub mod app;
pub mod clipboard;
pub mod config;
pub mod display;
pub mod legacy;
pub mod logfile;
pub mod power;
pub mod prep;
pub mod product;
pub mod service;
pub mod setup;
pub mod streamer;
#[cfg(not(windows))]
pub mod unix_setup;
pub mod update;
pub mod virtual_display;
pub mod wake;

mod local_control;
#[cfg(any(windows, test))]
mod watchdog;
#[cfg(windows)]
mod windows_startup;

#[cfg(test)]
#[path = "../../../tests/pairs/format.rs"]
pub(crate) mod pair_format;

/// Publish only a complete file, including when two windows are setting
/// up the same login item or the disk fills during an update.
fn publish_file(
    path: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

#[test]
fn a_failed_write_preserves_the_previous_file_and_removes_only_its_partial_copy() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("staged");
    std::fs::write(&dest, b"complete").unwrap();
    let result = publish_file(&dest, |file| {
        file.write_all(b"partial")?;
        Err(std::io::ErrorKind::StorageFull.into())
    });
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::StorageFull);
    assert_eq!(std::fs::read(&dest).unwrap(), b"complete");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    publish_file(&dest, |file| file.write_all(b"replacement")).unwrap();
    assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
}
