#![cfg(feature = "telemetry")]

use foundations::telemetry::log::{set_verbosity, verbosity};
use foundations::telemetry::settings::{Level, LogVerbosity, LoggingSettings, TelemetrySettings};
use foundations::telemetry::{TelemetryConfig, init};

// This test initializes telemetry for the whole process, so it needs its own test binary.
#[tokio::test]
async fn root_log_verbosity() {
    assert_eq!(Level::from(verbosity()), Level::Info);

    init(TelemetryConfig {
        service_info: &foundations::service_info!(),
        settings: &TelemetrySettings {
            logging: LoggingSettings {
                verbosity: LogVerbosity::Warning,
                ..Default::default()
            },
            ..Default::default()
        },
        custom_server_routes: vec![],
    })
    .expect("telemetry should initialize");
    assert_eq!(Level::from(verbosity()), Level::Warning);

    set_verbosity(LogVerbosity::Debug).expect("set_verbosity");
    assert_eq!(Level::from(verbosity()), Level::Debug);

    // Threads without a telemetry scope use the root log too.
    let thread_verbosity = std::thread::spawn(verbosity).join().unwrap();
    assert_eq!(Level::from(thread_verbosity), Level::Debug);
}
