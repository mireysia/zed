//! Matching in batches of candidates, each one a task of the background executor, for the
//! matchers of this crate and of `fuzzy_nucleo`.
//!
//! Natively, the batches run in parallel on the background threads. In a browser, background
//! tasks run on web workers when the page has them, and otherwise on the main thread, one after
//! the other: there, a batch must stay short enough to leave the frame its time, and a search
//! that a new query cancels must stop between two batches rather than run to its end.

use std::sync::{
    Arc,
    atomic::{self, AtomicBool},
};

use futures::{StreamExt as _, stream::FuturesUnordered};
use gpui::BackgroundExecutor;


/// Candidates per batch: about a millisecond of matching, for the paths of a large repository
/// in a browser.
pub const BATCH_SIZE: usize = 1000;

/// Whether background tasks run on the thread that waits for them: in a browser without
/// workers. Batches then run one at a time, so that a cancellation stops the search between
/// two of them.
const ONE_BATCH_AT_A_TIME: bool =
    cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

/// Sets the flag of the running batches when the search ends: they stop matching, whether
/// the search was cancelled or dropped.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, atomic::Ordering::Release);
    }
}

/// Runs each batch on the background executor, and returns what they return, in no particular
/// order. A batch gets a flag to check while it matches, set once the search ends. Returns `None`
/// as soon as `cancel_flag` is set: the batches that still run then stop.
///
/// The batches come made, rather than from an iterator over the caller's candidates: a search's
/// future may have to be `Send`, and one that held such an iterator across its awaits would only
/// be for some lifetimes of the candidates.
pub async fn run_batches<Batch, Output>(
    batches: Vec<Batch>,
    cancel_flag: Option<&AtomicBool>,
    executor: &BackgroundExecutor,
) -> Option<Vec<Output>>
where
    Batch: FnOnce(&AtomicBool) -> Output + Send + 'static,
    Output: Send + 'static,
{
    let stop = Arc::new(AtomicBool::new(false));
    let _stop_on_drop = StopOnDrop(stop.clone());
    let spawn = |batch: Batch| {
        let stop = stop.clone();
        executor.spawn(async move { batch(&stop) })
    };

    let mut batches = batches.into_iter();
    let in_flight = if ONE_BATCH_AT_A_TIME { 1 } else { usize::MAX };
    let mut running = batches
        .by_ref()
        .take(in_flight)
        .map(spawn)
        .collect::<FuturesUnordered<_>>();
    let mut outputs = Vec::new();
    while let Some(output) = running.next().await {
        if cancel_flag.is_some_and(|flag| flag.load(atomic::Ordering::Acquire)) {
            return None;
        }
        outputs.push(output);
        if let Some(batch) = batches.next() {
            running.push(spawn(batch));
        }
    }
    Some(outputs)
}
