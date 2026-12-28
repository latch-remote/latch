//! Exercise the real argument parser and exit status, without starting a service.
use std::process::Command;

fn relay() -> Command {
    Command::new(env!("CARGO_BIN_EXE_latch-relay"))
}

fn fails(command: &mut Command, status: i32, expected: &str) {
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(status));
    assert!(output.stdout.is_empty());
    let error = std::str::from_utf8(&output.stderr).unwrap();
    assert!(!error.contains("private-marker"));
    assert!(!error.contains(env!("CARGO_MANIFEST_DIR")));
    assert!(!error.contains("server-key.pem"));
    assert!(
        error.contains(expected),
        "expected a diagnostic naming {expected}"
    );
}

fn configured(cert: &str) -> Command {
    let mut command = relay();
    command.current_dir(env!("CARGO_MANIFEST_DIR")).args([
        "--cert",
        cert,
        "--key",
        "tests/certs/server-key.pem",
        "--quota-file",
        "private-marker/missing-ledger",
        "--listen",
        "127.0.0.1:0",
    ]);
    command
}

#[test]
fn help_and_invalid_arguments_do_not_read_operator_files() {
    let help = relay().arg("--help").output().unwrap();
    assert!(help.status.success() && help.stderr.is_empty());
    assert!(String::from_utf8(help.stdout).unwrap().contains("--cert"));
    fails(relay().arg("--private-marker"), 2, "unknown");
    fails(
        relay().args(["--key", "--cert", "private-marker"]),
        2,
        "--key",
    );
    fails(relay().args(["--cert", "private-marker"]), 2, "--key");
    fails(
        relay().args(["--key", "private-marker", "--key", "x"]),
        2,
        "duplicate --key",
    );
    fails(
        relay().args(["--initialize-quota", "--initialize-quota"]),
        2,
        "duplicate",
    );
    fails(
        configured("private-marker").args(["--monthly-bytes", "0"]),
        2,
        "--monthly-bytes",
    );
    fails(
        configured("private-marker").args(["--http-listen", "private-marker"]),
        2,
        "--http-listen",
    );
    fails(&mut configured("private-marker"), 1, "--cert");
}

#[cfg(unix)]
#[test]
fn non_unicode_argument_is_a_usage_error() {
    use std::os::unix::ffi::OsStrExt;
    fails(
        relay().arg(std::ffi::OsStr::from_bytes(b"--private-marker-\xff")),
        2,
        "unknown",
    );
}

#[test]
fn invalid_limits_report_location_or_known_field_without_echoing_json() {
    let path =
        std::env::temp_dir().join(format!("private-marker-{}-limits.json", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    use std::io::Write;
    file.write_all(b"{\n  \"private-marker\": 1\n}").unwrap();
    drop(file);
    let mut command = configured("private-marker");
    command.arg("--limits-json").arg(&path);
    fails(&mut command, 2, "line 2, column");
    std::fs::write(&path, r#"{"handshake_timeout":{"secs":0,"nanos":0}}"#).unwrap();
    fails(&mut command, 2, "handshake_timeout");
    std::fs::remove_file(path).unwrap();
}

#[test]
fn mismatched_identity_is_distinct_from_a_missing_ledger() {
    fails(&mut configured("tests/certs/ca.pem"), 2, "--key matches");
    fails(&mut configured("tests/certs/server.pem"), 1, "--quota-file");
}
