//! Takes from the queue only what the worker has free slots for.
//!
//! apalis takes `batch_size` jobs whenever one slot is free, and keeps those it cannot run yet. No
//! other worker gets them, more urgent ones come after them, and as apalis sends no heartbeat while
//! it has such jobs, the worker looks dead after a while and others run its jobs as well. It also
//! stores results in between, which [`crate::saving`] does on its own instead.

use crate::saving::{self, Flush, SaveLayer};
use apalis_core::backend::{Backend, BackendConfig, WireFormatBackend};
use apalis_core::worker::context::WorkerContext;
use apalis_postgres::PostgresStorage;
use futures::FutureExt;
use std::task::{ready, Context, Poll};
use tokio::sync::{mpsc, oneshot};

pub struct FairStorage<Args> {
    /// Always there, except while its configuration is replaced.
    storage: Option<PostgresStorage<Args>>,
    concurrency: usize,
    /// The most jobs to take at once.
    batch_size: usize,
    flush: Option<mpsc::UnboundedSender<Flush>>,
    /// Until the last results are stored.
    flushed: Option<oneshot::Receiver<()>>,
    closed: bool,
}

impl<Args> FairStorage<Args> {
    /// `one_by_one`: for queues with a rate limit, where a free slot does not mean that a job can
    /// start.
    pub fn new(storage: PostgresStorage<Args>, concurrency: usize, one_by_one: bool) -> Self {
        let batch_size = if one_by_one {
            1
        } else {
            storage.config().batch_size
        };
        Self {
            storage: Some(storage),
            concurrency,
            batch_size,
            flush: None,
            flushed: None,
            closed: false,
        }
    }

    fn get(&self) -> &PostgresStorage<Args> {
        self.storage.as_ref().expect("the storage is there")
    }

    fn get_mut(&mut self) -> &mut PostgresStorage<Args> {
        self.storage.as_mut().expect("the storage is there")
    }

    fn take_at_most(&mut self, jobs: usize) {
        if self.get().config().batch_size != jobs {
            let config = self.get().config().clone().batch_size(jobs);
            let storage = self.storage.take().expect("the storage is there");
            self.storage = Some(storage.with_config(config));
        }
    }
}

/// How many jobs to take: half of what fits, so that other workers with free slots get a part of a
/// few jobs. The rest is taken in the next round, a moment later. At least one, as the worker only
/// asks when it can run one.
fn jobs_to_take(concurrency: usize, running: usize, batch_size: usize) -> usize {
    let free = concurrency.saturating_sub(running);
    free.div_ceil(2).clamp(1, batch_size)
}

impl<Args> Backend for FairStorage<Args> {
    type Task = <PostgresStorage<Args> as Backend>::Task;
    type Error = <PostgresStorage<Args> as Backend>::Error;

    fn poll_ready(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        self.get_mut().poll_ready(cx, worker)
    }

    fn poll_next(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Option<Result<Self::Task, Self::Error>>> {
        self.take_at_most(jobs_to_take(
            self.concurrency,
            worker.task_count(),
            self.batch_size,
        ));
        self.get_mut().poll_next(cx, worker)
    }

    fn poll_close(
        &mut self,
        cx: &mut Context<'_>,
        worker: &WorkerContext,
    ) -> Poll<Result<(), Self::Error>> {
        if !self.closed {
            ready!(self.get_mut().poll_close(cx, worker))?;
            self.closed = true;
        }
        if let Some(flush) = self.flush.take() {
            let (done, flushed) = oneshot::channel();
            let _ = flush.send(done);
            self.flushed = Some(flushed);
        }
        if let Some(flushed) = &mut self.flushed {
            // An error means that the task is gone, and has nothing left to store
            let _ = ready!(flushed.poll_unpin(cx));
            self.flushed = None;
        }
        Poll::Ready(Ok(()))
    }
}

impl<Args> BackendConfig for FairStorage<Args> {
    type Args = Args;
    type Id = <PostgresStorage<Args> as BackendConfig>::Id;
    type Kind = <PostgresStorage<Args> as BackendConfig>::Kind;
    type Config = <PostgresStorage<Args> as BackendConfig>::Config;
    type Layer = SaveLayer;

    fn config(&self) -> &Self::Config {
        self.get().config()
    }

    fn middleware(&mut self, worker: &mut WorkerContext) -> Self::Layer {
        let (layer, flush) = saving::start(self.get().pool().clone(), worker.name().to_string());
        self.flush = Some(flush);
        layer
    }
}

impl<Args> WireFormatBackend for FairStorage<Args> {
    type Codec = <PostgresStorage<Args> as WireFormatBackend>::Codec;
    type Compact = <PostgresStorage<Args> as WireFormatBackend>::Compact;

    fn codec(&self) -> &Self::Codec {
        self.get().codec()
    }
}

#[cfg(test)]
mod tests {
    use super::jobs_to_take;

    #[test]
    fn takes_half_of_what_fits() {
        assert_eq!(jobs_to_take(4, 0, 20), 2);
        assert_eq!(jobs_to_take(4, 3, 20), 1);
        assert_eq!(jobs_to_take(100, 10, 20), 20);
        // The last job is still counted for a moment after its slot is free
        assert_eq!(jobs_to_take(1, 1, 20), 1);
    }
}
