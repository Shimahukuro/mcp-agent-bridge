use super::ManagedGuard;
use crate::executor::{ExecutionError, ExecutionScope};
use std::{
    sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
};
use tokio::sync::oneshot;

const READY: u8 = 0;
const BUSY: u8 = 1;
const FAILED: u8 = 2;
type Task = Box<dyn FnOnce() + Send>;

pub(super) struct ManagedValidation {
    guard: ManagedGuard,
    tasks: SyncSender<Task>,
    state: Arc<AtomicU8>,
}

impl ManagedValidation {
    pub(super) fn new(guard: ManagedGuard) -> Result<Self, ExecutionError> {
        // The single slot hands work to the OS thread. Reserving BUSY before
        // sending forbids a backlog behind an outstanding inspection.
        let (tasks, incoming) = sync_channel(1);
        let state = Arc::new(AtomicU8::new(READY));
        let on_exit = MarkFailed(Arc::clone(&state));
        // Detach. Dropping the last sender closes an idle worker; a hung
        // syscall cannot block Executor runtime drop or Bridge process exit.
        thread::Builder::new()
            .name("managed-validation".into())
            .spawn(move || worker(incoming, on_exit))
            .map_err(|_| ExecutionError::ManagedIsolationUnavailable)?;
        Ok(Self {
            guard,
            tasks,
            state,
        })
    }

    pub(super) fn available(&self) -> Result<(), ExecutionError> {
        match self.state.load(Ordering::Acquire) {
            READY => Ok(()),
            BUSY => Err(ExecutionError::Busy),
            _ => Err(ExecutionError::ManagedIsolationUnavailable),
        }
    }

    pub(super) async fn check(&self, scope: &ExecutionScope) -> Result<(), ExecutionError> {
        let guard = Arc::clone(&self.guard);
        let scope = scope.clone();
        self.inspect(move || guard(&scope)).await
    }

    pub(super) async fn inspect(
        &self,
        inspect: impl FnOnce() -> Result<(), ExecutionError> + Send + 'static,
    ) -> Result<(), ExecutionError> {
        self.state
            .compare_exchange(READY, BUSY, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|state| match state {
                BUSY => ExecutionError::Busy,
                _ => ExecutionError::ManagedIsolationUnavailable,
            })?;
        let (reply, result) = oneshot::channel();
        let state = Arc::clone(&self.state);
        let task = Box::new(move || {
            if reply.is_closed() {
                state.store(READY, Ordering::Release);
                return;
            }
            let result = inspect();
            state.store(READY, Ordering::Release);
            // Cancellation or expiry drops this request's receiver. No
            // subsequent inspection can observe the result.
            let _ = reply.send(result);
        });
        if self.tasks.try_send(task).is_err() {
            self.state.store(FAILED, Ordering::Release);
            return Err(ExecutionError::ManagedIsolationUnavailable);
        }
        result
            .await
            .unwrap_or(Err(ExecutionError::ManagedIsolationUnavailable))
    }
}

struct MarkFailed(Arc<AtomicU8>);

impl Drop for MarkFailed {
    fn drop(&mut self) {
        self.0.store(FAILED, Ordering::Release);
    }
}

fn worker(incoming: Receiver<Task>, _on_exit: MarkFailed) {
    // Fail permanently if a guard panics. The worker drops the sender for
    // that request during unwind, and never processes another task.
    while let Ok(task) = incoming.recv() {
        task();
    }
}
