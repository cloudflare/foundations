use foundations::telemetry::TelemetryContext;
use foundations::telemetry::TestTelemetryContext;
use foundations::telemetry::log::internal::LoggerWithKvNestingTracking;
use foundations::telemetry::log::{
    add_fields, freeze, is_frozen, set_verbosity, slog_logger, unfreeze, verbosity, warn,
};
use foundations::telemetry::settings::{
    Level, LogVerbosity, LoggingSettings, RateLimitingSettings,
};
use foundations_macros::with_test_telemetry;
use slog::Drain;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

#[with_test_telemetry(test)]
fn test_rate_limiter(mut ctx: TestTelemetryContext) {
    for i in 0..16 {
        warn!("{}", i);
    }

    assert_eq!(ctx.log_records().len(), 16);

    ctx.set_logging_settings(LoggingSettings {
        rate_limit: RateLimitingSettings {
            enabled: true,
            max_events_per_second: 5,
        },
        ..Default::default()
    });

    for i in 16..32 {
        warn!("{}", i);
    }

    assert!(ctx.log_records().len() < 32);
}

// Every time we call set_verbosity(), or the add_fields! macro, it adds one to the depth of the
// nested structure of Arcs inside the logger object. If the structure gets too deeply nested, it
// causes a stack overflow on drop.
//
// This test case makes sure that before it would hit a dangerous depth, it panics (with an error
// that gives you a hint as to where to go look in your code).
#[with_test_telemetry(test)]
fn test_exceed_limit_kv_nesting(_ctx: TestTelemetryContext) {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for _ in 0..((LoggerWithKvNestingTracking::MAX_NESTING / 2) + 1) {
            add_fields! { "key1" => "hello" }
            set_verbosity(LogVerbosity::Info).expect("set_verbosity");
        }
    })) {
        Ok(_) => panic!("test case exceeded the maximum log KV nesting, but there was no panic"),
        Err(err) => {
            if let Some(msg) = err.downcast_ref::<&'static str>() {
                assert_eq!(
                    *msg,
                    LoggerWithKvNestingTracking::EXCEEDED_MAX_NESTING_ERROR
                );
            } else if let Some(msg) = err.downcast_ref::<String>() {
                assert_eq!(
                    *msg,
                    LoggerWithKvNestingTracking::EXCEEDED_MAX_NESTING_ERROR
                );
            } else {
                panic!(
                    "test case exceeded the maximum log KV nesting, but the panic was not castable to the expected type"
                );
            }
        }
    }
}

// Negative version of above test. If we're just under the limit, we shouldn't get a panic, and we
// also shouldn't stack overflow. This helps us make sure we didn't set the limit too high. For
// example, if we set the limit to be 1,000,000, then having this test here would make sure that it
// doesn't cause a stack overflow at 999,990. And if it did cause a stack overflow at 999,990, then
// this test would make sure we notice that and don't set the limit that high!
#[with_test_telemetry(test)]
fn test_not_exceed_limit_kv_nesting(_ctx: TestTelemetryContext) {
    for _ in 0..((LoggerWithKvNestingTracking::MAX_NESTING / 2) - 5) {
        add_fields! { "key1" => "hello" }
        set_verbosity(LogVerbosity::Info).expect("set_verbosity");
    }
}

// Tests for freeze/unfreeze/is_frozen

// Verify that is_frozen() tracks the frozen state correctly and that
// unfreeze() re-enables mutations without panicking.
#[with_test_telemetry(test)]
fn test_is_frozen(_ctx: TestTelemetryContext) {
    assert!(!is_frozen(), "logger should start unfrozen");

    // mutating the log at this point should be OK
    add_fields! { "request_id" => "abc123" }
    set_verbosity(LogVerbosity::Debug).expect("set_verbosity on logger creation");

    freeze();
    assert!(is_frozen());

    unfreeze();

    // mutating the log at this point should be OK again
    add_fields! { "response_id" => "abc123" }
    set_verbosity(LogVerbosity::Info).expect("set_verbosity after unfreeze");

    assert!(!is_frozen());
}

// Verify that a forked logger starts unfrozen even when forked from a frozen parent.
#[with_test_telemetry(test)]
fn test_fork_resets_frozen(_ctx: TestTelemetryContext) {
    freeze();
    assert!(is_frozen());

    let forked_ctx = TelemetryContext::current().with_forked_log();
    let _scope = forked_ctx.scope();

    assert!(
        !is_frozen(),
        "forked logger should start unfrozen regardless of parent's frozen state"
    );

    // Mutations on the fork should work without panicking.
    add_fields! { "request_id" => "abc123" }
    set_verbosity(LogVerbosity::Info).expect("set_verbosity on forked logger");
}

// With the panic_on_frozen_logger feature, add_fields! on a frozen logger must panic with the
// expected message.
#[with_test_telemetry(test)]
fn test_frozen_logger_add_fields_panics(_ctx: TestTelemetryContext) {
    freeze();

    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        add_fields! { "key" => "value" }
    })) {
        Ok(_) => panic!("expected a panic when calling add_fields! on a frozen logger"),
        Err(err) => {
            if let Some(msg) = err.downcast_ref::<&'static str>() {
                assert_eq!(*msg, LoggerWithKvNestingTracking::FROZEN_LOGGER_ERROR);
            } else if let Some(msg) = err.downcast_ref::<String>() {
                assert_eq!(*msg, LoggerWithKvNestingTracking::FROZEN_LOGGER_ERROR);
            } else {
                panic!("panic payload was not castable to the expected type");
            }
        }
    }
}

/// Asserts that `verbosity()` returns `expected`, and that the current logger filters by it.
#[track_caller]
fn assert_verbosity(expected: Level) {
    assert_eq!(Level::from(verbosity()), expected);

    let log = slog_logger();
    let log = log.read();
    let most_verbose = [
        Level::Trace,
        Level::Debug,
        Level::Info,
        Level::Warning,
        Level::Error,
        Level::Critical,
    ]
    .into_iter()
    .find(|level| log.is_enabled(*level));

    assert_eq!(most_verbose, Some(expected));
}

// Verify that verbosity() follows the current logger, not the settings of the first one.
#[with_test_telemetry(test)]
fn test_verbosity(mut ctx: TestTelemetryContext) {
    assert_verbosity(Level::Trace);

    set_verbosity(LogVerbosity::Warning).expect("set_verbosity");
    add_fields! { "request_id" => "abc123" }
    assert_verbosity(Level::Warning);

    {
        let _scope = TelemetryContext::current().with_forked_log().scope();
        assert_verbosity(Level::Warning);

        set_verbosity(LogVerbosity::Debug).expect("set_verbosity on forked logger");
        assert_verbosity(Level::Debug);
    }

    assert_verbosity(Level::Warning);

    ctx.set_logging_settings(LoggingSettings {
        verbosity: LogVerbosity::Error,
        ..Default::default()
    });
    assert_verbosity(Level::Error);
}

// The log macros hold a read lock on the logger while they evaluate their arguments. Verify that
// verbosity() can be one of them, even if another thread is waiting to change the logger.
#[with_test_telemetry(test)]
fn test_verbosity_does_not_wait_for_writers(_ctx: TestTelemetryContext) {
    let log = slog_logger();
    let read_guard = log.read();

    let telemetry_ctx = TelemetryContext::current();
    thread::spawn(move || {
        let _scope = telemetry_ctx.scope();
        set_verbosity(LogVerbosity::Info).expect("set_verbosity");
    });

    // New readers are only turned away once the writer is waiting.
    while log.try_read().is_some() {
        thread::yield_now();
    }

    let telemetry_ctx = TelemetryContext::current();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let _scope = telemetry_ctx.scope();
        let _ = tx.send(verbosity());
    });

    let verbosity = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("verbosity() should not block");
    assert_eq!(Level::from(verbosity), Level::Trace);

    drop(read_guard);
}

#[cfg(feature = "tracing-rs-compat")]
mod tracing_rs_compat {
    use std::io;
    use std::sync::{Arc, Mutex};

    use foundations::telemetry::TelemetryContext;
    use foundations::telemetry::log::{TestLogRecord, warn};
    use foundations::telemetry::settings::LoggingSettings;
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::util::SubscriberInitExt as _;

    struct TestWriter {
        log_entries: Arc<Mutex<Vec<String>>>,
    }

    impl TestWriter {
        fn with_entries(entries: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                log_entries: entries,
            }
        }
    }

    impl io::Write for TestWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let s = String::from_utf8(buf.to_vec()).unwrap();
            self.log_entries.lock().unwrap().push(s.trim().to_string());
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            unimplemented!()
        }
    }

    #[test]
    fn test_tracing_rs_compat() {
        let entries = Arc::new(Mutex::new(Vec::new()));
        let tracing_log_entries = Arc::clone(&entries);
        let _subscriber = tracing_subscriber::fmt()
            .with_max_level(LevelFilter::TRACE)
            .with_writer(move || TestWriter::with_entries(Arc::clone(&entries)))
            .without_time()
            .with_level(true)
            .with_ansi(false)
            .set_default();

        let settings = LoggingSettings {
            output: foundations::telemetry::settings::LogOutput::TracingRsCompat,
            ..Default::default()
        };

        let mut ctx = TelemetryContext::test();
        ctx.set_tracing_rs_log_drain(settings);

        let _scope = ctx.scope();

        warn!("compat-layer-works");

        // Validate slog is seeing all of the records
        let slog_records = ctx.log_records();
        let expected_slog_records = TestLogRecord {
            level: slog::Level::Warning,
            message: "compat-layer-works".to_string(),
            fields: vec![],
        };

        assert_eq!(*slog_records, vec![expected_slog_records]);

        let tracing_record = tracing_log_entries
            .lock()
            .unwrap()
            .first()
            .cloned()
            .unwrap();
        assert!(tracing_record.contains("WARN slog: compat-layer-works"));
    }
}
