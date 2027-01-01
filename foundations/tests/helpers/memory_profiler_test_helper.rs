// Run profiler initialization in a fresh process so each test controls jemalloc's startup state.
#[cfg(target_os = "linux")]
fn main() {
    use foundations::telemetry::MemoryProfiler;
    use foundations::telemetry::settings::MemoryProfilerSettings;
    use tikv_jemalloc_ctl::profiling;

    let enabled = match std::env::args().nth(1).as_deref() {
        Some("enabled") => true,
        Some("disabled") => false,
        _ => panic!("expected `enabled` or `disabled` argument"),
    };

    let profiler = MemoryProfiler::get_or_init_with(&MemoryProfilerSettings {
        enabled,
        sample_interval: 17,
    })
    .expect("failed to initialize memory profiler");

    let active = profiling::prof_active::read().expect("failed to read prof.active");
    let sample_interval = profiling::lg_sample::read().expect("failed to read prof.lg_sample");

    println!(
        "profiler={} active={active} sample_interval={sample_interval}",
        profiler.is_some()
    );
}

#[cfg(not(target_os = "linux"))]
fn main() {}
