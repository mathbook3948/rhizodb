use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::mpsc::Sender;

thread_local! {
    static REAPING: Cell<bool> = const { Cell::new(false) };
}

static REAPER: OnceLock<Option<Sender<Box<dyn Send>>>> = OnceLock::new();

#[cfg(test)]
thread_local! {
    pub(crate) static REAPED: Cell<usize> = const { Cell::new(0) };
}

/// Whether this thread is letting go of what a stopped query held, which [`reap`] then frees
/// on another thread.
pub(crate) fn reaping() -> bool {
    REAPING.with(Cell::get)
}

/// Marks this thread as letting go of what a stopped query held, until the [`Reaping`] around
/// the query ends.
pub(crate) fn begin() {
    REAPING.with(|reaping| reaping.set(true));
}

/// Frees `held` on a thread of its own, so a query that stops returns without waiting for it.
/// Without that thread it frees `held` here.
pub(crate) fn reap<T: Send + 'static>(held: T) {
    #[cfg(test)]
    REAPED.with(|reaped| reaped.set(reaped.get() + 1));
    let reaper = REAPER.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<Box<dyn Send>>();
        std::thread::Builder::new()
            .name("rhizodb-reaper".to_owned())
            .spawn(move || receiver.into_iter().for_each(drop))
            .ok()
            .map(|_| sender)
    });
    if let Some(reaper) = reaper {
        let _ = reaper.send(Box::new(held));
    }
}

/// The span of one query, or of one part of a query on a worker thread: it begins without
/// reaping and ends the reaping that a stop inside it began, after everything the span held is
/// gone.
pub(crate) struct Reaping {
    before: bool,
}

impl Reaping {
    pub(crate) fn new() -> Self {
        Self {
            before: REAPING.with(|reaping| reaping.replace(false)),
        }
    }
}

impl Drop for Reaping {
    fn drop(&mut self) {
        REAPING.with(|reaping| reaping.set(self.before));
    }
}

/// Holds `T` and, when dropped while its thread is [`reaping`], has [`reap`] free it.
#[derive(Debug, Default)]
pub(crate) struct Reaped<T: Send + Default + 'static>(pub(crate) T);

impl<T: Send + Default + 'static> Reaped<T> {
    /// Gives back the held value, which the caller then frees itself.
    pub(crate) fn into_inner(mut self) -> T {
        std::mem::take(&mut self.0)
    }
}

impl<T: Send + Default + 'static> Drop for Reaped<T> {
    fn drop(&mut self) {
        if reaping() {
            reap(std::mem::take(&mut self.0));
        }
    }
}

#[cfg(test)]
#[path = "reap.test.rs"]
mod tests;
