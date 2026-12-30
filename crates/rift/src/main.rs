//! The `rift` executable.

#[global_allocator]
static ALLOCATOR: stats_alloc::StatsAlloc<mimalloc::MiMalloc> =
    stats_alloc::StatsAlloc::new(mimalloc::MiMalloc);

fn main() -> std::process::ExitCode {
    rift_tracing::install_heap_reader(|| {
        let stats = ALLOCATOR.stats();
        stats
            .bytes_allocated
            .saturating_sub(stats.bytes_deallocated) as u64
    });
    rift::run_process()
}
