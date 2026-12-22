use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

use triomphe::HeaderSlice;

use super::datum::Datum;

/// The longest string a query copies rather than shares. A shared string carries a header in
/// front of its text, and up to this length the allocator serves that larger block slower than
/// it copies the string, so a string read once and dropped would cost more shared.
pub(crate) const COPIED_BYTES: usize = 8 << 10;

/// A string value while a query runs. A string longer than [`COPIED_BYTES`] is shared, so
/// copying any string value costs no more than copying that many bytes.
pub(crate) enum StringValue {
    Copied(String),
    Shared(Shared),
}

/// The text of a long string, which every copy of the value shares, with what counts it.
#[derive(Clone)]
pub(crate) enum Shared {
    /// Text read from the store, copied once into the allocation that also counts it.
    Read(triomphe::Arc<HeaderSlice<Counter, str>>),
    /// Text a query built, which keeps the buffer it was built in.
    Built(Arc<Counted<String>>),
}

impl StringValue {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            StringValue::Copied(text) => text,
            StringValue::Shared(text) => text.as_str(),
        }
    }

    /// The text to append to, or the value back when something else still holds the text.
    #[inline]
    pub(crate) fn into_growable(self) -> Result<String, Self> {
        match self {
            StringValue::Copied(text) => Ok(text),
            StringValue::Shared(Shared::Built(text)) => Arc::try_unwrap(text)
                .map(Counted::into_inner)
                .map_err(|text| StringValue::Shared(Shared::Built(text))),
            read @ StringValue::Shared(Shared::Read(_)) => Err(read),
        }
    }

    /// The text as an owned string, copied only when something else still holds it.
    pub(crate) fn into_string(self) -> String {
        match self.into_growable() {
            Ok(text) => text,
            Err(held) => held.as_str().to_owned(),
        }
    }
}

impl Shared {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Shared::Read(text) => &text.slice,
            Shared::Built(text) => &text.value,
        }
    }

    #[inline]
    fn counter(&self) -> &Counter {
        match self {
            Shared::Read(text) => &text.header,
            Shared::Built(text) => &text.counter,
        }
    }

    /// Counts the text as [`Counter::hold`] does.
    #[inline]
    pub(crate) fn hold(&self) -> bool {
        self.counter().hold()
    }

    /// The bytes the result takes over from a ledger rather than copies, which only a built text
    /// that one value alone holds has.
    pub(crate) fn moving(&self) -> usize {
        match self {
            Shared::Built(text) if Arc::strong_count(text) == 1 => text.counter.counted(),
            _ => 0,
        }
    }
}

impl Deref for Shared {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for Shared {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl fmt::Debug for Shared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl From<String> for StringValue {
    #[inline]
    fn from(text: String) -> Self {
        if text.len() <= COPIED_BYTES {
            StringValue::Copied(text)
        } else {
            built(text)
        }
    }
}

impl From<&str> for StringValue {
    #[inline]
    fn from(text: &str) -> Self {
        if text.len() <= COPIED_BYTES {
            StringValue::Copied(text.to_owned())
        } else {
            read(text)
        }
    }
}

#[inline(never)]
fn built(text: String) -> StringValue {
    StringValue::Shared(Shared::Built(Arc::new(Counted::new(text))))
}

#[inline(never)]
fn read(text: &str) -> StringValue {
    StringValue::Shared(Shared::Read(triomphe::Arc::from_header_and_str(
        Counter::new(text.len()),
        text,
    )))
}

impl Deref for StringValue {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

/// The bytes of the shared strings and byte strings that a query's rows held, each counted once
/// however many rows share it, from when a row it is in is first counted until it drops.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    live: AtomicUsize,
}

thread_local! {
    static ENTERED: RefCell<Option<Arc<Ledger>>> = const { RefCell::new(None) };
}

impl Ledger {
    /// The bytes counted here now.
    pub(crate) fn live(&self) -> usize {
        self.live.load(Relaxed)
    }

    /// Counts here the shared strings and byte strings in the rows this thread counts until the
    /// scope drops.
    pub(crate) fn enter(self: &Arc<Self>) -> Scope {
        Scope {
            previous: ENTERED.with_borrow_mut(|entered| entered.replace(Arc::clone(self))),
        }
    }

    /// Takes the shared strings and byte strings of `parameters` as counted elsewhere, so that no
    /// row counts them, since the caller holds each parameter already.
    pub(crate) fn exempt(parameters: &[Datum]) {
        let elsewhere = Arc::new(Ledger::default());
        for value in parameters {
            match value {
                Datum::LongString(text) => text.counter().exempt(&elsewhere),
                Datum::Bytes(bytes) => bytes.counter.exempt(&elsewhere),
                _ => {}
            }
        }
    }
}

/// While it lives, the shared strings and byte strings in the rows its thread counts count in
/// one [`Ledger`].
pub(crate) struct Scope {
    previous: Option<Arc<Ledger>>,
}

impl Drop for Scope {
    fn drop(&mut self) {
        let previous = self.previous.take();
        ENTERED.with_borrow_mut(|entered| *entered = previous);
    }
}

/// What a [`Counted`] value holds, and how many bytes that takes.
pub(crate) trait Bytes: Default {
    fn bytes(&self) -> usize;
}

impl Bytes for String {
    #[inline]
    fn bytes(&self) -> usize {
        self.len()
    }
}

impl Bytes for Vec<u8> {
    #[inline]
    fn bytes(&self) -> usize {
        self.len()
    }
}

/// The bytes of a shared string or byte string, with the [`Ledger`] that counts them once a
/// row holding the value was counted, which stops counting them as the counter drops.
pub(crate) struct Counter {
    ledger: OnceLock<Arc<Ledger>>,
    bytes: usize,
}

impl Counter {
    /// A counter of `bytes` that no ledger counts yet.
    pub(crate) fn new(bytes: usize) -> Self {
        Self {
            ledger: OnceLock::new(),
            bytes,
        }
    }

    /// Counts the bytes in the [`Ledger`] this thread entered unless a ledger counts them
    /// already, and says whether a ledger counts them, which none does on a thread that entered
    /// none.
    #[inline]
    pub(crate) fn hold(&self) -> bool {
        self.ledger.get().is_some() || self.count()
    }

    #[inline(never)]
    fn count(&self) -> bool {
        ENTERED.with_borrow(|entered| match entered {
            Some(ledger) => {
                if self.ledger.set(Arc::clone(ledger)).is_ok() {
                    ledger.live.fetch_add(self.bytes, Relaxed);
                }
                true
            }
            None => false,
        })
    }

    fn counted(&self) -> usize {
        if self.ledger.get().is_some() {
            self.bytes
        } else {
            0
        }
    }

    fn exempt(&self, elsewhere: &Arc<Ledger>) {
        let _ = self.ledger.set(Arc::clone(elsewhere));
    }

    fn release(&mut self) {
        if let Some(ledger) = self.ledger.take() {
            ledger.live.fetch_sub(self.bytes, Relaxed);
        }
    }
}

impl Drop for Counter {
    #[inline]
    fn drop(&mut self) {
        self.release();
    }
}

/// A built string or a byte string, with the [`Counter`] of its bytes.
pub(crate) struct Counted<T: Bytes> {
    value: T,
    counter: Counter,
}

impl<T: Bytes> Counted<T> {
    #[inline]
    pub(crate) fn new(value: T) -> Self {
        let counter = Counter::new(value.bytes());
        Self { value, counter }
    }

    /// Counts the value as [`Counter::hold`] does.
    #[inline]
    pub(crate) fn hold(&self) -> bool {
        self.counter.hold()
    }

    /// The value, which no ledger counts once taken out.
    pub(crate) fn into_inner(mut self) -> T {
        self.counter.release();
        self.value
    }
}

impl<T: Bytes> Deref for Counted<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: Bytes + PartialEq> PartialEq for Counted<T> {
    fn eq(&self, other: &Self) -> bool {
        self.value == other.value
    }
}

impl<T: Bytes + Eq> Eq for Counted<T> {}

impl<T: Bytes + Ord> PartialOrd for Counted<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: Bytes + Ord> Ord for Counted<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.value.cmp(&other.value)
    }
}

impl<T: Bytes + Hash> Hash for Counted<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl<T: Bytes + fmt::Debug> fmt::Debug for Counted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(f)
    }
}

#[cfg(test)]
#[path = "string.test.rs"]
mod tests;
