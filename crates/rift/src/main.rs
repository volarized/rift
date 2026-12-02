//! The `rift` executable.

/// Use one allocator for Rust and C allocations across Linux index rebuilds.
#[cfg(target_os = "linux")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    Box::pin(rift::run_process()).await
}
