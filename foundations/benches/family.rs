use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use criterion::measurement::WallTime;
use criterion::{Criterion, criterion_group, criterion_main};
use crossbeam_utils::CachePadded;
use foundations::telemetry::metrics::{Family, ReadMostlyFamily, ThreadLocalCounter};
use serde::Serialize;

type BenchmarkGroup<'a> = criterion::BenchmarkGroup<'a, WallTime>;

#[derive(Clone, Eq, Hash, PartialEq, Serialize)]
struct Labels {
    method: &'static str,
    route: &'static str,
}

const KEYS: [Labels; 8] = [
    Labels {
        method: "GET",
        route: "/a",
    },
    Labels {
        method: "GET",
        route: "/b",
    },
    Labels {
        method: "POST",
        route: "/a",
    },
    Labels {
        method: "POST",
        route: "/b",
    },
    Labels {
        method: "PUT",
        route: "/a",
    },
    Labels {
        method: "PUT",
        route: "/b",
    },
    Labels {
        method: "DELETE",
        route: "/a",
    },
    Labels {
        method: "DELETE",
        route: "/b",
    },
];

const BORROWED_KEYS: [&str; 8] = [
    "route_0", "route_1", "route_2", "route_3", "route_4", "route_5", "route_6", "route_7",
];

fn bench_contended<F>(group: &mut BenchmarkGroup<'_>, name: &str, threads: usize, op: F)
where
    F: Fn(usize) + Send + Sync + 'static,
{
    let stop = Arc::new(CachePadded::new(AtomicBool::new(false)));
    let op = Arc::new(op);

    let handles: Vec<_> = (1..threads)
        .map(|tid| {
            let stop = Arc::clone(&stop);
            let op = Arc::clone(&op);
            std::thread::spawn(move || {
                let mut idx = tid;
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..1000 {
                        idx = idx.wrapping_add(1);
                        op(idx & 7);
                    }
                }
            })
        })
        .collect();

    let mut idx = 0_usize;
    group.bench_function(name, |b| {
        b.iter(|| {
            idx = idx.wrapping_add(1);
            op(std::hint::black_box(idx & 7));
        })
    });

    stop.store(true, Ordering::Relaxed);
    for handle in handles {
        handle.join().expect("bench thread panicked");
    }
}

fn bench_family_reads(group: &mut BenchmarkGroup<'_>, threads: usize) {
    let family = Family::<Labels, ThreadLocalCounter>::default();
    for key in &KEYS {
        let _ = family.get_or_create(key);
    }
    bench_contended(group, "Family::get_or_create", threads, move |i| {
        family.get_or_create(&KEYS[i]).inc();
    });

    let family = ReadMostlyFamily::<Labels, ThreadLocalCounter>::default();
    for key in &KEYS {
        let _ = family.get_or_create(key);
    }
    bench_contended(
        group,
        "ReadMostlyFamily::get_or_create",
        threads,
        move |i| {
            family.get_or_create(&KEYS[i]).inc();
        },
    );

    let family = Family::<String, ThreadLocalCounter>::default();
    for key in BORROWED_KEYS {
        let _ = family.get_or_create_with(key, || key.to_owned());
    }
    bench_contended(group, "Family::get_or_create_with", threads, move |i| {
        family
            .get_or_create_with(BORROWED_KEYS[i], || BORROWED_KEYS[i].to_owned())
            .inc();
    });

    let family = ReadMostlyFamily::<String, ThreadLocalCounter>::default();
    for key in BORROWED_KEYS {
        let _ = family.get_or_create_with(key, || key.to_owned());
    }
    bench_contended(
        group,
        "ReadMostlyFamily::get_or_create_with",
        threads,
        move |i| {
            let key = BORROWED_KEYS[i];
            family.get_or_create_with(key, || key.to_owned()).inc();
        },
    );
}

fn bench_families(c: &mut Criterion) {
    for threads in [1, 2, 4, 8, 32] {
        let mut group = c.benchmark_group(format!("family/{threads} threads"));
        bench_family_reads(&mut group, threads);
    }
}

criterion_group!(benches, bench_families);
criterion_main!(benches);
