#![cfg(unix)]

use foundations::telemetry::settings::{
    LogOutput, LoggingSettings, TelemetryServerSettings, TelemetrySettings,
};
use foundations::telemetry::{TelemetryConfig, log};
use nix::libc;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

/// Uses up all file descriptors of this process, except for one.
fn exhaust_file_descriptors() -> Vec<File> {
    let limit = libc::rlimit {
        rlim_cur: 128,
        rlim_max: 128,
    };
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

    let mut files: Vec<_> = std::iter::from_fn(|| File::open("/dev/null").ok()).collect();
    assert!(files.pop().is_some());

    files
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn accept_errors_do_not_flood_the_log() {
    let server_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 1339));
    let log_file = tempfile::NamedTempFile::new().unwrap();

    let settings = TelemetrySettings {
        server: TelemetryServerSettings {
            enabled: true,
            addr: server_addr.into(),
        },
        logging: LoggingSettings {
            output: LogOutput::File(log_file.path().into()),
            ..Default::default()
        },
        ..Default::default()
    };

    tokio::spawn(
        foundations::telemetry::init(TelemetryConfig {
            service_info: &foundations::service_info!(),
            settings: &settings,
            custom_server_routes: vec![],
        })
        .unwrap(),
    );

    let files = exhaust_file_descriptors();

    // The client takes the last descriptor, so the server can't accept the connection.
    let mut client = TcpStream::connect(server_addr).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    log::info!("service log");
    tokio::time::sleep(Duration::from_millis(300)).await;

    drop(files);

    let logs = std::fs::read_to_string(log_file.path()).unwrap();
    let accept_errors = logs.matches("failed to accept connection").count();

    assert!(
        (1..=3).contains(&accept_errors),
        "unexpected number of accept errors: {accept_errors}"
    );
    assert!(logs.contains("service log"));

    // The server accepts the connection once descriptors are available again.
    client
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    client
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();

    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
}
