//! Run the real service on an ephemeral port in an isolated child. A local
//! Stop exits the process, just as it does on an installed host.
use super::*;
use std::fs;
use std::net::{TcpStream, UdpSocket};
use std::process::{Child, Command};

#[test]
fn service_child() {
    let Ok(port) = std::env::var("LATCH_WATCHDOG_TEST_PORT") else {
        return;
    };
    let mode = std::env::var("LATCH_WATCHDOG_TEST_MODE").unwrap();
    let service = Arc::new(Service::new());
    *service.tun.lock() = Some(true);
    // Deliberately skip preflight to exercise the check after binding.
    let result = service.run_at(
        mode == "replacement",
        mode == "scheduled",
        port.parse().unwrap(),
    );
    if mode == "udp-busy" {
        assert!(format!("{:#}", result.unwrap_err()).contains("UDP port"));
    } else {
        result.unwrap();
    }
}

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Host {
    fn expect_exit(mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "host did not exit");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[test]
fn scheduled_host_recovers_a_crash_but_respects_authenticated_stop_until_resume() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let exe = root.join("latch-host");
    fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
    let data = root.join("data");
    fs::create_dir(&data).unwrap();
    let config = data.join(crate::config::FILE);
    let marker = data.join("stopped-logon");
    let set_enabled = |on| {
        fs::write(
            &config,
            format!("start_with_windows = {on}\nstay_awake = false\n"),
        )
        .unwrap()
    };
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let start = |mode: &str| {
        Host(
            Command::new(&exe)
                .args([
                    "--exact",
                    "service::watchdog_tests::service_child",
                    "--nocapture",
                ])
                .env("LATCH_WATCHDOG_TEST_PORT", port.to_string())
                .env("LATCH_WATCHDOG_TEST_MODE", mode)
                .env("LATCH_DATA_DIR", &data)
                .env("HOME", root)
                .env("XDG_CONFIG_HOME", root.join("config"))
                .env("PATH", root)
                .spawn()
                .unwrap(),
        )
    };
    let request = |method, path, token: &str| -> Result<Response> {
        let mut tcp = TcpStream::connect(("127.0.0.1", port))?;
        tcp.set_read_timeout(Some(Duration::from_secs(2)))?;
        tcp.set_write_timeout(Some(Duration::from_secs(2)))?;
        http::exchange_with(
            &mut tcp,
            method,
            path,
            &format!("127.0.0.1:{CONTROL_PORT}"),
            &[
                ("Content-Type", "application/json"),
                (crate::local_control::HEADER, token),
            ],
            &[],
        )
    };
    let wait_for_status = |mut host: Host, mode: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            assert!(host.0.try_wait().unwrap().is_none(), "{mode} exited");
            if let Ok(response) = request("GET", "/v1/status", "") {
                assert_eq!(response.status, 200);
                return host;
            }
            assert!(Instant::now() < deadline, "{mode} never served");
            std::thread::sleep(Duration::from_millis(25));
        }
    };

    let serving = |mode| wait_for_status(start(mode), mode);
    set_enabled(false);
    start("scheduled").expect_exit(); // stale task after disabling
    set_enabled(true);
    fs::write(&marker, "previous-sign-in").unwrap();
    let first = serving("scheduled");
    start("scheduled").expect_exit(); // racing duplicate
    assert_eq!(request("POST", "/v1/quit", "wrong").unwrap().status, 403);
    assert_eq!(fs::read_to_string(&marker).unwrap(), "previous-sign-in");
    drop(first); // crash, without a quit request

    let recovered = serving("scheduled");
    let token = fs::read_to_string(data.join(crate::local_control::FILE)).unwrap();
    assert_eq!(request("POST", "/v1/quit", &token).unwrap().status, 200);
    recovered.expect_exit();
    let stopped = fs::read(&marker).unwrap();
    assert_ne!(stopped, b"previous-sign-in");
    start("scheduled").expect_exit();
    assert_eq!(fs::read(&marker).unwrap(), stopped);

    // An explicit start must have both sockets before it cancels Stop.
    set_enabled(false); // no real login registration in the fixture
    let udp = UdpSocket::bind(("0.0.0.0", port)).unwrap();
    start("udp-busy").expect_exit();
    assert_eq!(fs::read(&marker).unwrap(), stopped);
    drop(udp);
    let resumed = serving("manual");
    assert!(!marker.exists());
    drop(resumed);

    set_enabled(true);
    let old = serving("scheduled");
    set_enabled(false);
    let mut replacement = start("replacement");
    std::thread::sleep(Duration::from_millis(100));
    assert!(replacement.0.try_wait().unwrap().is_none());
    drop(old);
    let _replacement = wait_for_status(replacement, "replacement");
}
