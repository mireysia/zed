//! Running cooperative futures in place, on the calling thread, without blocking it.
//!
//! Some computations are futures only so that they yield, with `yield_now`, to let other work
//! run: they never wait for anything else, and progress each time they are polled. Natively, a
//! thread may block on them (`block_on`, `block_with_timeout`). A browser's main thread can't
//! block, but doesn't need to for such a future: polling it again is all it takes.
//!
//! A future that waits for something else, such as a timer or a channel, would make these spin.

use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

/// Polls `future` until it completes, or until `keep_polling` says to stop between two polls:
/// then hands it back, to be awaited elsewhere.
pub fn poll_in_place<F: Future>(
    future: F,
    mut keep_polling: impl FnMut() -> bool,
) -> Result<F::Output, Pin<Box<F>>> {
    let mut future = Box::pin(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Ok(output);
        }
        if !keep_polling() {
            return Err(future);
        }
    }
}

/// Polls `future` until it completes.
pub fn poll_until_done<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;

    /// Counts to `steps`, yielding after each step.
    async fn count(steps: usize) -> usize {
        let mut counted = 0;
        for _ in 0..steps {
            counted += 1;
            futures_lite::future::yield_now().await;
        }
        counted
    }

    #[test]
    fn a_future_that_yields_completes_in_place() {
        assert_eq!(poll_until_done(count(5)), 5);
        assert!(matches!(poll_in_place(count(5), || true), Ok(5)));
    }

    #[test]
    fn a_future_stopped_between_polls_completes_where_it_is_awaited() {
        let mut polls_left = 2;
        let rest = match poll_in_place(count(5), || {
            polls_left -= 1;
            polls_left > 0
        }) {
            Ok(_) => panic!("the future completed despite its budget"),
            Err(rest) => rest,
        };
        assert_eq!(block_on(rest), 5);
    }
}
