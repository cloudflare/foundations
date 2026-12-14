#![cfg(all(feature = "metrics", feature = "foundations-metrics-backend"))]

use std::time::{Duration, UNIX_EPOCH};

use foundations::telemetry::metrics::{
    HistogramBuilder, ScrapeFormat, ShardedHistogram, ShardedHistogramBuilder,
    ThreadLocalHistogram, WithExemplar, collect_format, metrics,
};
use foundations::telemetry::settings::{MetricsSettings, ServiceNameFormat};
use serde::Serialize;

mod common;
use common::collect_text;

#[derive(Clone, Debug, Serialize)]
struct TraceLabels {
    trace_id: &'static str,
}

#[metrics]
mod generated {
    /// Sharded request duration.
    #[ctor = ShardedHistogramBuilder {
        buckets: &[0.1, 1.0, 2.0],
        max_shards: 8,
    }]
    pub fn sharded_request_duration_seconds() -> ShardedHistogram;

    /// Default-builder sharded request duration.
    #[ctor = HistogramBuilder {
        buckets: &[1.0, 2.0],
    }]
    pub fn default_sharded_duration_seconds() -> ShardedHistogram;

    /// Thread-local histogram with exemplars.
    #[ctor = HistogramBuilder {
        buckets: &[0.5, 1.0],
    }]
    pub fn tls_exemplar_duration_seconds() -> WithExemplar<ThreadLocalHistogram, super::TraceLabels>;
    /// Sharded histogram with exemplars.
    #[ctor = ShardedHistogramBuilder {
        buckets: &[0.5, 1.0],
        max_shards: 4,
    }]
    pub fn sharded_exemplar_duration_seconds() -> WithExemplar<ShardedHistogram, super::TraceLabels>;
}

#[test]
fn sharded_and_exemplar_histograms_work_with_metrics_macro() {
    let sharded = generated::sharded_request_duration_seconds();
    assert_eq!(sharded.max_shards(), 8);
    sharded.observe(0.05);
    sharded.observe(1.5);

    let default_sharded = generated::default_sharded_duration_seconds();
    assert_eq!(
        default_sharded.max_shards(),
        ShardedHistogram::DEFAULT_SHARDS
    );
    default_sharded.observe(1.5);

    let tls_ex = generated::tls_exemplar_duration_seconds();
    tls_ex.observe(0.25);
    tls_ex.observe_with_exemplar_at(
        TraceLabels {
            trace_id: "tls-trace",
        },
        0.75,
        Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
    );

    let sharded_ex = generated::sharded_exemplar_duration_seconds();
    sharded_ex.observe_with_exemplar_at(
        TraceLabels {
            trace_id: "sharded-trace",
        },
        0.25,
        Some(UNIX_EPOCH + Duration::from_secs(1_700_000_001)),
    );

    let settings = MetricsSettings {
        service_name_format: ServiceNameFormat::MetricPrefix,
        report_optional: false,
    };

    let text = collect_text(&settings);
    assert!(
        text.contains("undefined_generated_sharded_request_duration_seconds_count 2"),
        "collected output was: {text}"
    );
    assert!(
        text.contains("undefined_generated_default_sharded_duration_seconds_count 1"),
        "collected output was: {text}"
    );
    assert!(
        text.contains("trace_id=\"tls-trace\""),
        "collected output was: {text}"
    );
    assert!(
        text.contains("trace_id=\"sharded-trace\""),
        "collected output was: {text}"
    );

    let protobuf = collect_format(ScrapeFormat::Protobuf, &settings)
        .expect("protobuf metrics should be collectable");
    assert!(!protobuf.is_empty());
    assert!(
        protobuf
            .windows(b"tls-trace".len())
            .any(|window| window == b"tls-trace")
    );
    assert!(
        protobuf
            .windows(b"sharded-trace".len())
            .any(|window| window == b"sharded-trace")
    );
}
