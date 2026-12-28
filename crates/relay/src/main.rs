use latch_relay::{
    daemon::{Daemon, DaemonConfig, PilotLimits},
    Cancel,
};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::mpsc,
    thread,
    time::Duration,
};

const HELP: &str = "latch-relay --cert certificate-chain.pem --key private-key.pem --quota-file persistent-ledger\n\
  [--listen 127.0.0.1:8443] [--monthly-bytes 10737418240]\n\
  [--limits-json pilot-limits.json] [--initialize-quota]\n\
  [--http-listen [::]:80] [--acme-webroot /var/www/latch-relay]\n\n\
Explicitly select --listen [::]:443 only after TLS, persistent budget storage\n\
and operator limits are configured. Initialize the ledger once. Later starts\n\
require the same retained file. Counters are emitted to stdout every 30 seconds.";
fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
fn bounded_read(option: &str, path: &Path, max: u64) -> io::Result<zeroize::Zeroizing<Vec<u8>>> {
    use std::io::Read;
    let read_error = |error: io::Error| {
        io::Error::other(format!("cannot read {option} file ({:?})", error.kind()))
    };
    let file = std::fs::File::open(path).map_err(read_error)?;
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(max as usize + 1));
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    if bytes.len() as u64 > max {
        return Err(invalid(format!("{option} file exceeds {max} bytes")));
    }
    Ok(bytes)
}

fn private_key(bytes: &[u8]) -> io::Result<PrivateKeyDer<'static>> {
    let mut keys = PrivateKeyDer::pem_slice_iter(bytes);
    match (keys.next(), keys.next()) {
        (Some(Ok(key)), None) => Ok(key),
        _ => Err(invalid(
            "--key requires exactly one unencrypted PEM private key",
        )),
    }
}

fn configuration() -> io::Result<Option<DaemonConfig>> {
    let mut args = std::env::args_os().skip(1);
    let mut values = HashMap::new();
    let mut initialize = false;
    while let Some(arg) = args.next() {
        let arg = arg.to_str().unwrap_or_default();
        match arg {
            "--help" | "-h" => return Ok(None),
            "--initialize-quota" => {
                if initialize {
                    return Err(invalid("duplicate --initialize-quota"));
                }
                initialize = true;
                continue;
            }
            "--cert" | "--key" | "--quota-file" | "--listen" | "--monthly-bytes"
            | "--limits-json" | "--http-listen" | "--acme-webroot" => (),
            _ => return Err(invalid("unknown relay option, use --help")),
        }
        // Only the known option name may appear in a diagnostic.
        let value = args
            .next()
            .filter(|v| !v.is_empty() && !v.as_encoded_bytes().starts_with(b"-"))
            .ok_or_else(|| invalid(format!("missing value for {arg}")))?;
        if values.insert(arg.to_owned(), value).is_some() {
            return Err(invalid(format!("duplicate {arg}")));
        }
    }
    let required = |name: &str| {
        values
            .get(name)
            .map(Path::new)
            .ok_or_else(|| invalid(format!("missing {name}, use --help")))
    };
    let cert_path = required("--cert")?;
    let key_path = required("--key")?;
    let quota_path = required("--quota-file")?;
    let listen: SocketAddr = values
        .get("--listen")
        .map(|v| v.to_str().unwrap_or_default())
        .unwrap_or("127.0.0.1:8443")
        .parse()
        .map_err(|_| invalid("--listen requires an IP address and port"))?;
    let monthly = values
        .get("--monthly-bytes")
        .map(|v| v.to_str().unwrap_or_default())
        .unwrap_or("10737418240")
        .parse()
        .map_err(|_| invalid("--monthly-bytes requires a whole number of bytes"))?;
    if monthly < DaemonConfig::MIN_MONTHLY_BYTES {
        return Err(invalid(format!(
            "--monthly-bytes must be at least {}",
            DaemonConfig::MIN_MONTHLY_BYTES
        )));
    }
    let http_listen = values
        .get("--http-listen")
        .map(|v| {
            v.to_str()
                .unwrap_or_default()
                .parse()
                .map_err(|_| invalid("--http-listen requires an IP address and port"))
        })
        .transpose()?;
    let acme_webroot = values.get("--acme-webroot").map(PathBuf::from);
    if acme_webroot.is_some() && http_listen.is_none() {
        return Err(invalid("--acme-webroot requires --http-listen"));
    }
    let limits = if let Some(path) = values.get("--limits-json") {
        let bytes = bounded_read("--limits-json", Path::new(path), 16 * 1024)?;
        serde_json::from_slice(&bytes).map_err(|e| {
            invalid(format!(
                "check --limits-json syntax and fields at line {}, column {}",
                e.line(),
                e.column()
            ))
        })?
    } else {
        PilotLimits::default()
    };
    limits
        .validate()
        .map_err(|e| invalid(format!("--limits-json: {e}")))?;
    let cert = bounded_read("--cert", cert_path, 128 * 1024)?;
    let certificates = CertificateDer::pem_slice_iter(&cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| invalid("--cert requires a PEM certificate chain"))?;
    if certificates.is_empty() {
        return Err(invalid("--cert contains no PEM certificates"));
    }
    let bytes = bounded_read("--key", key_path, 16 * 1024)?;
    let key = private_key(&bytes)?;
    let mut config = DaemonConfig::new(listen, certificates, key, quota_path.to_owned(), monthly)
        .map_err(|error| {
        if error.kind() == io::ErrorKind::InvalidData {
            invalid("check that --key matches the first certificate in --cert")
        } else {
            error
        }
    })?;
    config.initialize_quota = initialize;
    config.http_listen = http_listen;
    config.acme_webroot = acme_webroot;
    config.limits = limits;
    Ok(Some(config))
}

fn run(config: DaemonConfig) -> io::Result<()> {
    let daemon = Daemon::bind(config).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => io::Error::other(
            "check --quota-file and any --acme-webroot. Use --initialize-quota only for a new ledger",
        ),
        io::ErrorKind::AlreadyExists => io::Error::other(
            "quota ledger exists. Omit --initialize-quota to reuse it",
        ),
        _ => error,
    })?;
    let metrics = daemon.metrics();
    if let Some(address) = daemon.http_addr()? {
        eprintln!("latch-relay HTTP probe on {address}");
    }
    eprintln!("latch-relay listening on {}", daemon.local_addr()?);
    let (stop, stopped) = mpsc::channel();
    let logger = thread::spawn(move || {
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            stopped.recv_timeout(Duration::from_secs(30))
        {
            println!("{}", metrics.snapshot());
        }
    });
    let result = daemon.run(&Cancel::new());
    let _ = stop.send(());
    let _ = logger.join();
    result
}
fn main() -> ExitCode {
    let config = match configuration() {
        Ok(Some(config)) => config,
        Ok(None) => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("latch-relay: {error}");
            return if error.kind() == io::ErrorKind::InvalidInput {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            };
        }
    };
    if let Err(error) = run(config) {
        eprintln!("latch-relay stopped: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[test]
fn key_file_must_select_one_identity() {
    let pem = include_bytes!("../tests/certs/server-key.pem");
    assert!(private_key(pem).is_ok());
    assert!(private_key(&pem.repeat(2)).is_err());
    assert!(private_key(b"").is_err());
}
