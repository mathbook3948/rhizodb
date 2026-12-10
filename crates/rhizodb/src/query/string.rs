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

use super::datum::Datum;

/// The longest string a query copies rather than shares. Sharing takes an allocation of its own,
/// which costs more than copying a string this short.
pub(crate) const COPIED_BYTES: usize = 64;

/// A string value while a query runs. A string longer than [`COPIED_BYTES`] is shared, so
/// copying any string value costs no more than copying that many bytes.
pub(crate) enum StringValue {
    Copied(String),
    Shared(Arc<Counted<String>>),
}

impl StringValue {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            StringValue::Copied(text) => text,
            StringValue::Shared(text) => text,
        }
    }

    /// Whether copies of the value share its text, which only a string longer than
    /// [`COPIED_BYTES`] does.
    #[inline]
    pub(crate) fn is_shared(&self) -> bool {
        matches!(self, StringValue::Shared(_))
    }

    /// The text to append to, or the value back when something else still holds the text.
    #[inline]
    pub(crate) fn into_growable(self) -> Result<String, Self> {
        match self {
            StringValue::Copied(text) => Ok(text),
            StringValue::Shared(text) => Arc::try_unwrap(text)
                .map(Counted::into_inner)
                .map_err(StringValue::Shared),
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

impl Clone for StringValue {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            StringValue::Copied(text) => StringValue::Copied(text.as_str().to_owned()),
            StringValue::Shared(text) => StringValue::Shared(Arc::clone(text)),
        }
    }
}

impl From<String> for StringValue {
    #[inline]
    fn from(text: String) -> Self {
        if text.len() <= COPIED_BYTES {
            StringValue::Copied(text)
        } else {
            shared(text)
        }
    }
}

impl From<&str> for StringValue {
    #[inline]
    fn from(text: &str) -> Self {
        if text.len() <= COPIED_BYTES {
            StringValue::Copied(text.to_owned())
        } else {
            shared(text.to_owned())
        }
    }
}

#[inline(never)]
fn shared(text: String) -> StringValue {
    StringValue::Shared(Arc::new(Counted::new(text)))
}

impl Deref for StringValue {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for StringValue {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl fmt::Display for StringValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl fmt::Debug for StringValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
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
                Datum::String(StringValue::Shared(text)) => {
                    let _ = text.ledger.set(Arc::clone(&elsewhere));
                }
                Datum::Bytes(bytes) => {
                    let _ = bytes.ledger.set(Arc::clone(&elsewhere));
                }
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

/// The text of a shared string or the bytes of a byte string, with the [`Ledger`] that counts
/// it once a row holding it was counted, which stops counting it as it drops.
pub(crate) struct Counted<T: Bytes> {
    value: T,
    ledger: OnceLock<Arc<Ledger>>,
}

impl<T: Bytes> Counted<T> {
    #[inline]
    pub(crate) fn new(value: T) -> Self {
        Self {
            value,
            ledger: OnceLock::new(),
        }
    }

    /// Counts the value in the [`Ledger`] this thread entered unless a ledger counts it already,
    /// and says whether a ledger counts it, which none does on a thread that entered none.
    #[inline]
    pub(crate) fn hold(&self) -> bool {
        self.ledger.get().is_some() || self.count()
    }

    #[inline(never)]
    fn count(&self) -> bool {
        ENTERED.with_borrow(|entered| match entered {
            Some(ledger) => {
                if self.ledger.set(Arc::clone(ledger)).is_ok() {
                    ledger.live.fetch_add(self.value.bytes(), Relaxed);
                }
                true
            }
            None => false,
        })
    }

    /// The bytes a ledger counts for the value.
    pub(crate) fn counted(&self) -> usize {
        if self.ledger.get().is_some() {
            self.value.bytes()
        } else {
            0
        }
    }

    /// The value, which no ledger counts once taken out.
    pub(crate) fn into_inner(mut self) -> T {
        if let Some(ledger) = self.ledger.take() {
            ledger.live.fetch_sub(self.value.bytes(), Relaxed);
        }
        std::mem::take(&mut self.value)
    }
}

impl<T: Bytes> Drop for Counted<T> {
    #[inline]
    fn drop(&mut self) {
        if let Some(ledger) = self.ledger.get() {
            ledger.live.fetch_sub(self.value.bytes(), Relaxed);
        }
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
