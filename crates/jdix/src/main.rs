//! jdix: a Nix-compatible command for flakes, built on the jdix crates.
//!
//! See docs/design/jdix-cli.md for the command contract.
use std::process::ExitCode;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod app;

// Evaluation makes many small allocations, which this serves faster than glibc's
// allocator and much faster than musl's. Only the command sets it: a library
// must leave the choice to its host.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> ExitCode {
    app::main()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("error: jdix runs only on Linux and macOS");
    ExitCode::FAILURE
}
