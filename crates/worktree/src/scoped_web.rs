//! `BackgroundExecutor::scoped` in a browser, where GPUI doesn't have it: its `Scope` waits for
//! its tasks when dropped, and a browser's main thread can't block. Here, the futures run in
//! place, concurrently, on the task that awaits them: the scanner of local worktrees, which the
//! web client doesn't have, and the workers of a project search, which run in one task there.

use std::{future::Future, pin::Pin};

use futures::FutureExt as _;
use gpui::{BackgroundExecutor, Priority};

pub struct Scope<'scope> {
    futures: Vec<Pin<Box<dyn Future<Output = ()> + Send + 'scope>>>,
}

impl<'scope> Scope<'scope> {
    pub fn spawn<F>(&mut self, future: F)
    where
        F: Future<Output = ()> + Send + 'scope,
    {
        self.futures.push(Box::pin(future));
    }
}

pub trait ScopedExt {
    fn scoped<'scope, F>(&self, scheduler: F) -> impl Future<Output = ()> + Send + 'scope
    where
        F: FnOnce(&mut Scope<'scope>);

    fn scoped_priority<'scope, F>(
        &self,
        priority: Priority,
        scheduler: F,
    ) -> impl Future<Output = ()> + Send + 'scope
    where
        F: FnOnce(&mut Scope<'scope>);
}

impl ScopedExt for BackgroundExecutor {
    fn scoped<'scope, F>(&self, scheduler: F) -> impl Future<Output = ()> + Send + 'scope
    where
        F: FnOnce(&mut Scope<'scope>),
    {
        let mut scope = Scope {
            futures: Vec::new(),
        };
        scheduler(&mut scope);
        futures::future::join_all(scope.futures).map(|_| ())
    }

    fn scoped_priority<'scope, F>(
        &self,
        _priority: Priority,
        scheduler: F,
    ) -> impl Future<Output = ()> + Send + 'scope
    where
        F: FnOnce(&mut Scope<'scope>),
    {
        self.scoped(scheduler)
    }
}
