use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use criterion::measurement::WallTime;
use criterion::{Criterion, criterion_group, criterion_main};
use crossbeam_utils::CachePadded;
use foundations::telemetry::metrics::{
    Histogram as MutexHistogram, ShardedHistogram, ThreadLocalHistogram, WithExemplar,
};
use serde::Serialize;

type BenchmarkGroup<'a> = criterion::BenchmarkGroup<'a, WallTime>;

const BOUNDS: [f64; 8] = [0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1.0, 5.0];

trait BenchHistogram: Clone + Send + Sync + 'static {
    const NAME: &'static str;
    fn new_bench() -> Self;
    fn observe_val(&self, value: f64);
}

impl BenchHistogram for MutexHistogram {
    const NAME: &'static str = "Histogram";

    fn new_bench() -> Self {
        MutexHistogram::new(BOUNDS)
    }

    #[inline(always)]
    fn observe_val(&self, value: f64) {
        MutexHistogram::observe(self, value);
    }
}

impl BenchHistogram for ThreadLocalHistogram {
    const NAME: &'static str = "ThreadLocalHistogram";

    fn new_bench() -> Self {
        ThreadLocalHistogram::new(BOUNDS)
    }

    #[inline(always)]
    fn observe_val(&self, value: f64) {
        ThreadLocalHistogram::observe(self, value);
    }
}

impl BenchHistogram for ShardedHistogram {
    const NAME: &'static str = "ShardedHistogram";

    fn new_bench() -> Self {
        ShardedHistogram::new(BOUNDS, ShardedHistogram::DEFAULT_SHARDS)
    }

    #[inline(always)]
    fn observe_val(&self, value: f64) {
        ShardedHistogram::observe(self, value);
    }
}

#[derive(Clone, Serialize)]
struct TraceLabels {
    trace_id: &'static str,
}

fn bench_histogram_with_threads<H: BenchHistogram>(group: &mut BenchmarkGroup<'_>, threads: usize) {
    let stop = Arc::new(CachePadded::new(AtomicBool::new(false)));
    let histogram = H::new_bench();

    let handles: Vec<_> = (1..threads)
        .map(|_| {
            let stop = Arc::clone(&stop);
            let histogram = H::clone(&histogram);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..1000 {
                        histogram.observe_val(0.042);
                    }
                }
            })
        })
        .collect();

    group.bench_function(H::NAME, |b| b.iter(|| histogram.observe_val(0.042)));

    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("bench thread panicked");
    }
}

fn bench_histograms(c: &mut Criterion) {
    for threads in [1, 2, 4, 8, 32] {
        let mut group = c.benchmark_group(format!("histogram/{threads} threads"));
        bench_histogram_with_threads::<MutexHistogram>(&mut group, threads);
        bench_histogram_with_threads::<ThreadLocalHistogram>(&mut group, threads);
        bench_histogram_with_threads::<ShardedHistogram>(&mut group, threads);
    }

    let mut exemplar_group = c.benchmark_group("WithExemplar<ThreadLocalHistogram>");
    let tls_ex =
        WithExemplar::<ThreadLocalHistogram, TraceLabels>::new(ThreadLocalHistogram::new(BOUNDS));
    exemplar_group.bench_function("unsampled", |b| b.iter(|| tls_ex.observe(0.042)));

    let mut counter = 0_u64;
    let ts = Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000));
    exemplar_group.bench_function("1pct_sampled", |b| {
        b.iter(|| {
            counter = counter.wrapping_add(1);
            if counter.is_multiple_of(100) {
                tls_ex.observe_with_exemplar_at(TraceLabels { trace_id: "bench" }, 0.042, ts);
            } else {
                tls_ex.observe(0.042);
            }
        })
    });
}

criterion_group!(benches, bench_histograms);
criterion_main!(benches);
