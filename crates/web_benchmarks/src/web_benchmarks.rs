//! Benchmarks of the work that the web client will do in the background, run in a browser on a
//! checkout of buck2: parsing with tree-sitter, matching paths for the file finder, decoding the
//! worktree's replication, allocating, and handing tasks to the background executor.
//!
//! They decide whether the web client needs threads (P2 of the web IDE's plan): the same
//! benchmarks run on the main thread in the single-threaded build and on web workers in the
//! multithreaded one, while the page measures how long the main thread can't draw. They stay in
//! the repository, to run again when GPUI or tree-sitter change. `script/build-web-benchmarks`
//! builds the page.

pub mod data;
pub mod thread_cache_allocator;

#[cfg(target_family = "wasm")]
mod browser;
#[cfg(target_family = "wasm")]
mod stress;

/// The prototype allocator, measured against std's in the parallel benchmarks of the
/// multithreaded build.
#[cfg(all(feature = "thread-cache-allocator", target_family = "wasm"))]
#[global_allocator]
static ALLOCATOR: thread_cache_allocator::ThreadCacheAllocator =
    thread_cache_allocator::ThreadCacheAllocator::new();
