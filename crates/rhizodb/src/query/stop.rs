use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::eval::Env;

const STEPS: u32 = 4096;

/// When a query must stop: once [`Interrupts::interrupt`] is called after it started, or once
/// its deadline passes. The default never stops.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stop {
    epoch: u64,
    epochs: Option<Arc<AtomicU64>>,
    deadline: Option<(Instant, Duration)>,
    #[cfg(test)]
    pub(crate) hook: Option<Arc<std::sync::atomic::AtomicI64>>,
}

/// The interruptions of every query of one database.
#[derive(Debug, Default)]
pub(crate) struct Interrupts {
    epochs: Arc<AtomicU64>,
    #[cfg(test)]
    pub(crate) hook: std::sync::Mutex<Option<Arc<std::sync::atomic::AtomicI64>>>,
}

impl Interrupts {
    /// Stops every query that started before this call.
    pub(crate) fn interrupt(&self) {
        self.epochs.fetch_add(1, Ordering::Relaxed);
    }

    /// When a query that starts now must stop, given how long it may run.
    pub(crate) fn stop(&self, time: Option<Duration>) -> Stop {
        Stop {
            epoch: self.epochs.load(Ordering::Relaxed),
            epochs: Some(Arc::clone(&self.epochs)),
            deadline: time.and_then(|time| Some((Instant::now().checked_add(time)?, time))),
            #[cfg(test)]
            hook: self
                .hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
        }
    }
}

impl Stop {
    /// Fails when the query must stop.
    pub(crate) fn check(&self) -> Result<(), Error> {
        if let Some(epochs) = &self.epochs
            && epochs.load(Ordering::Relaxed) != self.epoch
        {
            return Err(interrupted());
        }
        if let Some((deadline, time)) = self.deadline
            && Instant::now() >= deadline
        {
            return Err(Error::new(
                ErrorKind::QueryTimedOut,
                format!("the query ran longer than its limit of {time:?}"),
            ));
        }
        Ok(())
    }

    /// Counts `steps` more steps of work against `left`, the steps until the next look at
    /// whether the query must stop, and looks once they run out.
    pub(crate) fn tick(&self, left: &Cell<u32>, steps: u32) -> Result<(), Error> {
        #[cfg(test)]
        if let Some(hook) = &self.hook
            && hook.fetch_sub(i64::from(steps), Ordering::Relaxed) <= i64::from(steps)
        {
            return Err(interrupted());
        }
        match left.get().checked_sub(steps) {
            Some(rest) if rest > 0 => {
                left.set(rest);
                Ok(())
            }
            _ => {
                left.set(STEPS);
                self.check()
            }
        }
    }
}

impl Stop {
    /// The error of a query that must stop: the one [`Stop::check`] gives, and otherwise an
    /// interruption, which is what the test hook stands for.
    pub(crate) fn error(&self) -> Error {
        self.check().err().unwrap_or_else(interrupted)
    }
}

/// The steps of work left until a query next looks at whether it must stop, starting from
/// [`first_steps`].
pub(crate) struct Steps(pub(crate) Cell<u32>);

impl Default for Steps {
    fn default() -> Self {
        Self(first_steps())
    }
}

/// The steps a query takes before its first look at whether it must stop.
pub(crate) fn first_steps() -> Cell<u32> {
    Cell::new(STEPS)
}

fn interrupted() -> Error {
    Error::new(
        ErrorKind::QueryInterrupted,
        "the query was interrupted by Database::interrupt",
    )
}

/// Whether `error` stopped a query from outside it rather than came from what it computed.
pub(crate) fn stopped(error: &Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::QueryInterrupted | ErrorKind::QueryTimedOut
    )
}

impl<T: ReadTransaction> Env<'_, T> {
    /// Counts `steps` steps of work and says whether the query must stop, as [`Stop::tick`]
    /// does, with [`Env::stopped`] then giving the error. It returns no error itself, so the
    /// recursive loops that call it keep their frames small.
    #[inline(never)]
    pub(crate) fn stops(&self, steps: u32) -> bool {
        self.now.stop.tick(&self.caches.ticks.0, steps).is_err()
    }

    /// The error of a query that [`Env::stops`] says must stop, as the whole result, which a
    /// caller returns as it is without keeping an error of its own on the stack.
    #[cold]
    #[inline(never)]
    pub(crate) fn stopped<R>(&self) -> Result<R, Error> {
        Err(self.now.stop.error())
    }
}

#[cfg(test)]
#[path = "stop.test.rs"]
mod tests;
