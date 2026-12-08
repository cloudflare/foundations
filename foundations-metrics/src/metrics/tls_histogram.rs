use std::fmt;
use std::sync::Arc;
use thread_local::ThreadLocal;

use crate::{EncodeMetricValue, MetricFamily};

use super::MetricConstructor;
use super::exemplar::WithExemplar;
use super::histogram::{
    ClassicHistogramBounds, HistogramBuilder, HistogramSnapshot, PaddedShard, encode_snapshot,
    impl_classic_histogram_with_exemplar,
};

/// A classic fixed-bucket histogram with thread-local storage.
///
/// Each thread records independently using relaxed atomics stored in a
/// [`ThreadLocal`]. Collection iterates over the thread-local values and emits
/// one ordinary classic Prometheus histogram. Values belonging to exited
/// threads remain part of the aggregate, and their storage can be reused by
/// later threads.
///
/// # Examples
///
/// ```
/// use foundations_metrics::{EncodeMetric, NamedMetric, ThreadLocalHistogram};
///
/// // ThreadLocalHistogram is an ordinary runtime-created value.
/// let histogram = ThreadLocalHistogram::new([0.1, 1.0, 10.0]);
///
/// std::thread::scope(|scope| {
///     for value in [0.5, 2.0] {
///         let histogram = histogram.clone();
///         scope.spawn(move || histogram.observe(value));
///     }
/// });
///
/// let registered = NamedMetric::new(
///     "request_duration_seconds",
///     "Request duration.",
///     histogram,
/// );
/// assert_eq!(registered.encode()[0].name.as_deref(), Some("request_duration_seconds"));
/// ```
#[derive(Clone)]
pub struct ThreadLocalHistogram {
    state: Arc<ThreadLocalHistogramState>,
}

struct ThreadLocalHistogramState {
    bounds: ClassicHistogramBounds,
    shards: ThreadLocal<PaddedShard>,
}

impl ThreadLocalHistogram {
    /// Creates a thread-local histogram with the provided inclusive upper bounds.
    ///
    /// Bounds may be given in any order; they are sorted ascending. A terminal
    /// `f64::INFINITY` bucket is appended automatically.
    pub fn new(bounds: impl IntoIterator<Item = f64>) -> Self {
        Self {
            state: Arc::new(ThreadLocalHistogramState {
                bounds: ClassicHistogramBounds::new(bounds),
                shards: ThreadLocal::new(),
            }),
        }
    }

    /// Records an observed value in the current thread's histogram storage.
    #[inline]
    pub fn observe(&self, value: f64) {
        self.observe_and_bucket(value);
    }

    #[inline]
    pub(super) fn observe_and_bucket(&self, value: f64) -> Option<usize> {
        let shard = self
            .state
            .shards
            .get_or(|| PaddedShard::new(self.state.bounds.len()));
        let index = self.state.bounds.bucket_index(value);
        shard.observe_single_writer(value, index);
        index
    }

    /// Returns a point-in-time aggregate snapshot of all thread-local values.
    pub fn snapshot(&self) -> HistogramSnapshot {
        self.state
            .bounds
            .snapshot_shards(self.state.shards.iter().map(PaddedShard::view))
    }
}

impl fmt::Debug for ThreadLocalHistogram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("ThreadLocalHistogram")
            .field("sum", &snapshot.sum())
            .field("count", &snapshot.count())
            .field("buckets", &snapshot.buckets())
            .finish()
    }
}

impl EncodeMetricValue for ThreadLocalHistogram {
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        encode_snapshot(self.snapshot())
    }
}

impl MetricConstructor<ThreadLocalHistogram> for HistogramBuilder {
    fn new_metric(&self) -> ThreadLocalHistogram {
        ThreadLocalHistogram::new(self.buckets.iter().copied())
    }
}

impl_classic_histogram_with_exemplar!(ThreadLocalHistogram);

impl<S> MetricConstructor<WithExemplar<ThreadLocalHistogram, S>> for HistogramBuilder {
    fn new_metric(&self) -> WithExemplar<ThreadLocalHistogram, S> {
        WithExemplar::new(MetricConstructor::<ThreadLocalHistogram>::new_metric(self))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use foundations_metrics_registry::proto::MetricType;

    use super::*;
    use crate::{EncodeMetric, NamedMetric};

    #[test]
    fn clones_share_storage() {
        let histogram = ThreadLocalHistogram::new([1.0]);
        let clone = histogram.clone();

        histogram.observe(0.25);
        clone.observe(0.75);

        assert_eq!(histogram.snapshot().count(), 2);
        assert_eq!(
            histogram.snapshot().buckets(),
            &[(1.0, 2), (f64::INFINITY, 0)]
        );
    }

    #[test]
    fn aggregates_values_from_multiple_threads() {
        let histogram = ThreadLocalHistogram::new([1.0, 2.0]);
        let barrier = Arc::new(Barrier::new(5));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let histogram = histogram.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..1_000 {
                        histogram.observe(1.5);
                    }
                    barrier.wait();
                })
            })
            .collect();

        barrier.wait();
        barrier.wait();
        for thread in threads {
            thread.join().expect("histogram thread should not panic");
        }

        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.count(), 4_000);
        assert_eq!(snapshot.sum(), 6_000.0);
        assert_eq!(
            snapshot.buckets(),
            &[(1.0, 0), (2.0, 4_000), (f64::INFINITY, 0)]
        );
    }

    #[test]
    fn sorts_bounds_and_uses_inclusive_bucket_boundaries() {
        let histogram = ThreadLocalHistogram::new([2.0, 1.0]);

        for value in [0.5, 1.0, 1.5, 2.0, 3.0, f64::NAN] {
            histogram.observe(value);
        }

        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.count(), 6);
        assert!(snapshot.sum().is_nan());
        assert_eq!(
            snapshot.buckets(),
            &[(1.0, 2), (2.0, 2), (f64::INFINITY, 1)]
        );
    }

    #[test]
    fn histogram_builder_constructs_thread_local_histograms() {
        let histogram: ThreadLocalHistogram = HistogramBuilder {
            buckets: &[0.5, 1.0],
        }
        .new_metric();

        histogram.observe(0.75);
        assert_eq!(histogram.snapshot().buckets()[1], (1.0, 1));
    }

    #[test]
    fn encodes_one_classic_histogram_with_cumulative_buckets() {
        let histogram = ThreadLocalHistogram::new([1.0, 2.0]);
        histogram.observe(0.5);
        histogram.observe(1.5);
        histogram.observe(3.0);

        let families =
            NamedMetric::new("request_duration_seconds", "Request duration.", histogram).encode();
        assert_eq!(families.len(), 1);
        assert_eq!(
            families[0].name.as_deref(),
            Some("request_duration_seconds")
        );
        assert_eq!(families[0].help.as_deref(), Some("Request duration."));
        assert_eq!(families[0].r#type, Some(MetricType::Histogram as i32));

        let encoded = families[0].metric[0]
            .histogram
            .as_ref()
            .expect("encoded histogram should be present");
        assert_eq!(encoded.sample_count, Some(3));
        assert_eq!(encoded.sample_sum, Some(5.0));
        assert_eq!(
            encoded
                .bucket
                .iter()
                .map(|bucket| (bucket.upper_bound, bucket.cumulative_count))
                .collect::<Vec<_>>(),
            vec![
                (Some(1.0), Some(1)),
                (Some(2.0), Some(2)),
                (Some(f64::INFINITY), Some(3)),
            ]
        );
    }

    #[test]
    fn concurrent_snapshot_keeps_sample_count_equal_to_plus_inf_bucket() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let histogram = ThreadLocalHistogram::new([0.1, 1.0, 10.0]);
        let stop = Arc::new(AtomicBool::new(false));

        std::thread::scope(|scope| {
            for thread_idx in 0..4 {
                let histogram = histogram.clone();
                let stop = Arc::clone(&stop);
                scope.spawn(move || {
                    let value = match thread_idx {
                        0 => 0.05,
                        1 => 0.5,
                        2 => 5.0,
                        _ => 20.0,
                    };
                    while !stop.load(Ordering::Relaxed) {
                        for _ in 0..100 {
                            histogram.observe(value);
                        }
                    }
                });
            }

            let mut prev_count = 0_u64;
            for _ in 0..200 {
                let families = histogram.encode_metric_value();
                let encoded = families[0].metric[0].histogram.as_ref().unwrap();
                let sample_count = encoded.sample_count.unwrap();
                let inf_count = encoded.bucket.last().unwrap().cumulative_count.unwrap();
                assert_eq!(
                    sample_count, inf_count,
                    "sample_count ({sample_count}) diverged from +Inf bucket ({inf_count})"
                );
                assert!(sample_count >= prev_count);
                prev_count = sample_count;
                std::thread::yield_now();
            }

            stop.store(true, Ordering::Relaxed);
        });
    }

    #[test]
    fn with_exemplar_unsampled_observe_never_locks_exemplars() {
        use std::sync::mpsc;
        use std::time::Duration;

        #[derive(Clone, serde::Serialize)]
        struct TraceLabels {
            trace_id: &'static str,
        }

        let histogram = Arc::new(WithExemplar::<ThreadLocalHistogram, TraceLabels>::new(
            ThreadLocalHistogram::new([0.1, 1.0]),
        ));
        let guard = histogram.exemplars.lock();

        let writer = Arc::clone(&histogram);
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            writer.observe(0.5);
            tx.send(()).unwrap();
        });

        rx.recv_timeout(Duration::from_secs(1))
            .expect("unsampled observe must not block on exemplar lock");
        drop(guard);
        handle.join().unwrap();
        assert_eq!(histogram.snapshot().count(), 1);
    }

    #[test]
    fn with_exemplar_records_per_bucket_timestamps_and_ignores_nan() {
        use std::time::{Duration, UNIX_EPOCH};

        #[derive(Clone, serde::Serialize)]
        struct TraceLabels {
            trace_id: &'static str,
        }

        let histogram: WithExemplar<ThreadLocalHistogram, TraceLabels> = HistogramBuilder {
            buckets: &[0.1, 1.0],
        }
        .new_metric();

        histogram.observe_with_exemplar(TraceLabels { trace_id: "no_ts" }, 0.05);
        histogram.observe_with_exemplar_at(
            TraceLabels {
                trace_id: "with_ts",
            },
            0.5,
            Some(UNIX_EPOCH + Duration::new(1_700_000_000, 500_000_000)),
        );
        histogram.observe_with_exemplar_at(
            TraceLabels {
                trace_id: "pre_epoch",
            },
            5.0,
            Some(UNIX_EPOCH - Duration::from_secs(1)),
        );
        histogram.observe_with_exemplar_at(
            TraceLabels { trace_id: "nan" },
            f64::NAN,
            Some(UNIX_EPOCH + Duration::from_secs(10)),
        );

        let families = NamedMetric::new("tls_ex_seconds", "TLS exemplar.", histogram).encode();
        let encoded = families[0].metric[0].histogram.as_ref().unwrap();
        assert_eq!(encoded.sample_count, Some(4));
        assert_eq!(encoded.bucket.last().unwrap().cumulative_count, Some(3));

        let ex0 = encoded.bucket[0].exemplar.as_ref().unwrap();
        assert_eq!(ex0.label[0].value.as_deref(), Some("no_ts"));
        assert!(ex0.timestamp.is_none());

        let ex1 = encoded.bucket[1].exemplar.as_ref().unwrap();
        assert_eq!(ex1.label[0].value.as_deref(), Some("with_ts"));
        let ts = ex1.timestamp.unwrap();
        assert_eq!(ts.seconds, 1_700_000_000);
        assert_eq!(ts.nanos, 500_000_000);

        let ex2 = encoded.bucket[2].exemplar.as_ref().unwrap();
        assert_eq!(ex2.label[0].value.as_deref(), Some("pre_epoch"));
        assert!(ex2.timestamp.is_none());

        let text = crate::encode_to_text(&families);
        assert!(
            text.contains("trace_id=\"with_ts\""),
            "text output missing exemplar: {text}"
        );
    }
}
