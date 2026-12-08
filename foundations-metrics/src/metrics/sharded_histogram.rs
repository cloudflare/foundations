use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use super::MetricConstructor;
use super::exemplar::WithExemplar;
use super::histogram::{
    ClassicHistogramBounds, HistogramBuilder, HistogramSnapshot, PaddedShard, encode_snapshot,
    impl_classic_histogram_with_exemplar,
};
use crate::{EncodeMetricValue, MetricFamily};

static NEXT_SHARD_ID: AtomicUsize = AtomicUsize::new(0);

std::thread_local! {
    static THREAD_SHARD_ID: usize = NEXT_SHARD_ID.fetch_add(1, Ordering::Relaxed);
}

/// A classic fixed-bucket histogram backed by a bounded array of lazily
/// allocated shards.
///
/// Each shard is a single cache-line-aligned and padded allocation (128 bytes on x86_64 and aarch64).
/// Threads are assigned deterministically to `thread_id % max_shards`, so memory
/// stays bounded even when threads are short-lived, while contention drops by
/// up to `max_shards`x compared to a single mutex. Unlike
/// [`ThreadLocalHistogram`](super::ThreadLocalHistogram), shards can be shared
/// by multiple threads and therefore use atomic RMW operations on updates.
///
/// # Examples
///
/// ```
/// use foundations_metrics::{EncodeMetric, NamedMetric, ShardedHistogram};
///
/// let histogram = ShardedHistogram::new([0.1, 1.0, 10.0], ShardedHistogram::DEFAULT_SHARDS);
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
pub struct ShardedHistogram {
    state: Arc<ShardedHistogramState>,
}

struct ShardedHistogramState {
    bounds: ClassicHistogramBounds,
    shards: Box<[OnceLock<PaddedShard>]>,
    shard_mask: Option<usize>,
}

impl ShardedHistogram {
    /// Default number of shards used by [`ShardedHistogramBuilder::new`] and
    /// [`HistogramBuilder`].
    pub const DEFAULT_SHARDS: usize = 16;

    /// Creates a sharded histogram with the provided inclusive upper bounds
    /// and at most `max_shards` lazily allocated shards.
    ///
    /// Bounds may be given in any order; they are sorted ascending. A terminal
    /// `f64::INFINITY` bucket is appended automatically.
    ///
    /// # Panics
    ///
    /// Panics if `max_shards` is `0`.
    #[track_caller]
    pub fn new(bounds: impl IntoIterator<Item = f64>, max_shards: usize) -> Self {
        assert!(
            max_shards > 0,
            "sharded histogram max_shards must be greater than 0"
        );

        let bounds = ClassicHistogramBounds::new(bounds);
        let shards = (0..max_shards).map(|_| OnceLock::new()).collect();
        let shard_mask = max_shards.is_power_of_two().then_some(max_shards - 1);

        Self {
            state: Arc::new(ShardedHistogramState {
                bounds,
                shards,
                shard_mask,
            }),
        }
    }

    /// Returns the maximum number of shards configured for this histogram.
    pub fn max_shards(&self) -> usize {
        self.state.shards.len()
    }

    /// Records an observed value in the current thread's assigned shard.
    #[inline]
    pub fn observe(&self, value: f64) {
        self.observe_and_bucket(value);
    }

    #[inline]
    pub(super) fn observe_and_bucket(&self, value: f64) -> Option<usize> {
        let shard_idx = THREAD_SHARD_ID.with(|&id| match self.state.shard_mask {
            Some(mask) => id & mask,
            None => id % self.state.shards.len(),
        });
        let shard =
            self.state.shards[shard_idx].get_or_init(|| PaddedShard::new(self.state.bounds.len()));
        let index = self.state.bounds.bucket_index(value);
        shard.observe_atomic(value, index);
        index
    }

    /// Returns a point-in-time aggregate snapshot across all initialized shards.
    pub fn snapshot(&self) -> HistogramSnapshot {
        self.state
            .bounds
            .snapshot_shards(self.state.shards.iter().filter_map(OnceLock::get))
    }
}

impl fmt::Debug for ShardedHistogram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("ShardedHistogram")
            .field("sum", &snapshot.sum())
            .field("count", &snapshot.count())
            .field("buckets", &snapshot.buckets())
            .field("max_shards", &self.max_shards())
            .finish()
    }
}

impl EncodeMetricValue for ShardedHistogram {
    fn encode_metric_value(&self) -> Vec<MetricFamily> {
        encode_snapshot(self.snapshot())
    }
}

impl_classic_histogram_with_exemplar!(ShardedHistogram);

/// Constructs [`ShardedHistogram`]s with fixed bucket bounds and shard cap.
///
/// # Examples
///
/// ```
/// use foundations_metrics::{Family, ShardedHistogram, ShardedHistogramBuilder};
/// use serde::Serialize;
///
/// #[derive(Clone, Eq, Hash, PartialEq, Serialize)]
/// struct Labels {
///     route: &'static str,
/// }
///
/// let builder = ShardedHistogramBuilder::new(&[0.1, 0.5, 1.0]).with_max_shards(8);
/// let latencies = Family::<Labels, ShardedHistogram, _>::new_with_constructor(builder);
/// latencies.get_or_create(&Labels { route: "/ok" }).observe(0.25);
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShardedHistogramBuilder {
    /// Inclusive upper bounds for the histogram buckets.
    pub buckets: &'static [f64],
    /// Maximum number of shards allocated per histogram. Must be greater than `0`
    /// (panics in `new_metric` otherwise).
    pub max_shards: usize,
}

impl ShardedHistogramBuilder {
    /// Creates a builder with `buckets` and [`ShardedHistogram::DEFAULT_SHARDS`].
    pub const fn new(buckets: &'static [f64]) -> Self {
        Self {
            buckets,
            max_shards: ShardedHistogram::DEFAULT_SHARDS,
        }
    }

    /// Sets the maximum number of shards per constructed histogram. Must be
    /// greater than `0` (panics in `new_metric` otherwise).
    pub const fn with_max_shards(mut self, max_shards: usize) -> Self {
        self.max_shards = max_shards;
        self
    }
}

impl From<HistogramBuilder> for ShardedHistogramBuilder {
    fn from(builder: HistogramBuilder) -> Self {
        Self::new(builder.buckets)
    }
}

impl MetricConstructor<ShardedHistogram> for ShardedHistogramBuilder {
    #[track_caller]
    fn new_metric(&self) -> ShardedHistogram {
        ShardedHistogram::new(self.buckets.iter().copied(), self.max_shards)
    }
}

impl<S> MetricConstructor<WithExemplar<ShardedHistogram, S>> for ShardedHistogramBuilder {
    #[track_caller]
    fn new_metric(&self) -> WithExemplar<ShardedHistogram, S> {
        WithExemplar::new(MetricConstructor::<ShardedHistogram>::new_metric(self))
    }
}

impl MetricConstructor<ShardedHistogram> for HistogramBuilder {
    fn new_metric(&self) -> ShardedHistogram {
        ShardedHistogram::new(
            self.buckets.iter().copied(),
            ShardedHistogram::DEFAULT_SHARDS,
        )
    }
}

impl<S> MetricConstructor<WithExemplar<ShardedHistogram, S>> for HistogramBuilder {
    fn new_metric(&self) -> WithExemplar<ShardedHistogram, S> {
        WithExemplar::new(MetricConstructor::<ShardedHistogram>::new_metric(self))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, UNIX_EPOCH};

    use foundations_metrics_registry::proto::MetricType;

    use super::*;
    use crate::{EncodeMetric, NamedMetric};

    #[test]
    fn clones_share_storage() {
        let histogram = ShardedHistogram::new([1.0], 4);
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
    #[should_panic(expected = "max_shards")]
    fn zero_max_shards_panics() {
        ShardedHistogram::new([1.0], 0);
    }

    #[test]
    fn shards_are_allocated_lazily_and_stay_bounded() {
        let histogram = ShardedHistogram::new([1.0, 2.0], 4);
        assert_eq!(histogram.max_shards(), 4);
        assert_eq!(
            histogram
                .state
                .shards
                .iter()
                .filter(|slot| slot.get().is_some())
                .count(),
            0
        );

        let barrier = Arc::new(Barrier::new(17));
        std::thread::scope(|scope| {
            for _ in 0..16 {
                let histogram = histogram.clone();
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    for _ in 0..50 {
                        histogram.observe(1.5);
                    }
                });
            }
            barrier.wait();
        });

        let initialized = histogram
            .state
            .shards
            .iter()
            .filter(|slot| slot.get().is_some())
            .count();
        assert!((1..=4).contains(&initialized));
        assert_eq!(histogram.snapshot().count(), 800);
        assert_eq!(histogram.snapshot().sum(), 1_200.0);
    }

    #[test]
    fn concurrent_observations_across_more_threads_than_shards_are_exact() {
        // Non-power-of-two shard count exercises modulo indexing.
        let histogram = ShardedHistogram::new([1.0, 2.0], 3);
        let stop = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(13));

        std::thread::scope(|scope| {
            let writers: Vec<_> = (0..12)
                .map(|i| {
                    let histogram = histogram.clone();
                    let barrier = Arc::clone(&barrier);
                    let value = match i % 3 {
                        0 => 0.5,
                        1 => 1.5,
                        _ => 3.0,
                    };
                    scope.spawn(move || {
                        barrier.wait();
                        for _ in 0..1_000 {
                            histogram.observe(value);
                        }
                    })
                })
                .collect();

            let reader_hist = histogram.clone();
            let reader_stop = Arc::clone(&stop);
            let reader = scope.spawn(move || {
                let mut prev = 0_u64;
                while !reader_stop.load(Ordering::Relaxed) {
                    let families = reader_hist.encode_metric_value();
                    let encoded = families[0].metric[0].histogram.as_ref().unwrap();
                    let count = encoded.sample_count.unwrap();
                    let inf = encoded.bucket.last().unwrap().cumulative_count.unwrap();
                    assert_eq!(count, inf);
                    assert!(count >= prev);
                    prev = count;
                    std::thread::yield_now();
                }
            });

            barrier.wait();
            for writer in writers {
                writer.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
            reader.join().unwrap();
        });

        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.count(), 12_000);
        assert_eq!(snapshot.sum(), 4_000.0 * (0.5 + 1.5 + 3.0));
        assert_eq!(
            snapshot.buckets(),
            &[(1.0, 4_000), (2.0, 4_000), (f64::INFINITY, 4_000)]
        );
    }

    #[test]
    fn sorts_bounds_and_handles_nan_and_inf() {
        let histogram = ShardedHistogram::new([2.0, 1.0], 2);

        for value in [0.5, 1.0, 1.5, 2.0, 3.0, f64::INFINITY, f64::NAN] {
            histogram.observe(value);
        }

        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.count(), 7);
        assert!(snapshot.sum().is_nan());
        assert_eq!(
            snapshot.buckets(),
            &[(1.0, 2), (2.0, 2), (f64::INFINITY, 2)]
        );
    }

    #[test]
    fn builders_construct_sharded_histograms_and_with_exemplar() {
        #[derive(Clone, serde::Serialize)]
        struct TraceLabels {
            trace_id: &'static str,
        }

        let default_builder = ShardedHistogramBuilder::new(&[0.5, 1.0]);
        assert_eq!(default_builder.max_shards, ShardedHistogram::DEFAULT_SHARDS);
        let hist: ShardedHistogram = default_builder.with_max_shards(8).new_metric();
        assert_eq!(hist.max_shards(), 8);
        hist.observe(0.75);
        assert_eq!(hist.snapshot().buckets()[1], (1.0, 1));

        let from_hist_builder: ShardedHistogram = HistogramBuilder {
            buckets: &[0.5, 1.0],
        }
        .new_metric();
        assert_eq!(
            from_hist_builder.max_shards(),
            ShardedHistogram::DEFAULT_SHARDS
        );

        let with_exemplar: WithExemplar<ShardedHistogram, TraceLabels> =
            default_builder.with_max_shards(4).new_metric();
        with_exemplar.observe_with_exemplar_at(
            TraceLabels {
                trace_id: "sharded",
            },
            0.25,
            Some(UNIX_EPOCH + Duration::from_secs(42)),
        );

        let families = NamedMetric::new("sharded_ex", "Sharded.", with_exemplar).encode();
        assert_eq!(families[0].r#type, Some(MetricType::Histogram as i32));
        let encoded = families[0].metric[0].histogram.as_ref().unwrap();
        let ex = encoded.bucket[0].exemplar.as_ref().unwrap();
        assert_eq!(ex.label[0].value.as_deref(), Some("sharded"));
        assert_eq!(ex.timestamp.unwrap().seconds, 42);
        let base = HistogramBuilder {
            buckets: &[0.5, 1.0],
        };
        assert_eq!(
            base,
            HistogramBuilder {
                buckets: &[0.5, 1.0],
            }
        );
        assert_eq!(
            ShardedHistogramBuilder::from(base),
            ShardedHistogramBuilder::new(&[0.5, 1.0])
        );
        assert_ne!(
            ShardedHistogramBuilder::from(base).with_max_shards(4),
            ShardedHistogramBuilder::new(&[0.5, 1.0])
        );
    }

    #[test]
    fn with_exemplar_unsampled_observe_never_locks_exemplars() {
        use std::sync::mpsc;

        #[derive(Clone, serde::Serialize)]
        struct TraceLabels {
            trace_id: &'static str,
        }

        let histogram = Arc::new(WithExemplar::<ShardedHistogram, TraceLabels>::new(
            ShardedHistogram::new([0.1, 1.0], 4),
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
}
