use std::cell::RefCell;
use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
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
    Shared(Shared),
}

/// The text of a long string, which every copy of the value shares.
#[derive(Clone)]
pub(crate) enum Shared {
    Read(Arc<str>),
    Built(Arc<String>),
}

impl StringValue {
    #[inline]
    pub(crate) fn as_str(&self) -> &str {
        match self {
            StringValue::Copied(text) => text,
            StringValue::Shared(Shared::Read(text)) => text,
            StringValue::Shared(Shared::Built(text)) => text,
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
            StringValue::Shared(Shared::Built(text)) => {
                Arc::try_unwrap(text).map_err(|text| StringValue::Shared(Shared::Built(text)))
            }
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

impl Clone for StringValue {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            StringValue::Copied(text) => StringValue::Copied(text.as_str().to_owned()),
            StringValue::Shared(text) => StringValue::Shared(text.clone()),
        }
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
    StringValue::Shared(Shared::Built(Arc::new(text)))
}

#[inline(never)]
fn read(text: &str) -> StringValue {
    StringValue::Shared(Shared::Read(Arc::from(text)))
}

impl Shared {
    fn bytes(&self) -> usize {
        match self {
            Shared::Read(text) => text.len(),
            Shared::Built(text) => text.len(),
        }
    }

    fn mark(&self) -> Option<Mark> {
        match self {
            Shared::Read(text) => {
                (Arc::weak_count(text) == 0).then(|| Mark::Read(Arc::downgrade(text)))
            }
            Shared::Built(text) => {
                (Arc::weak_count(text) == 0).then(|| Mark::Built(Arc::downgrade(text)))
            }
        }
    }

    /// The bytes the result takes over rather than copies, which only a built text that one
    /// value alone holds has, and which a [`Ledger`] counts once a row held it.
    pub(crate) fn moving(&self) -> usize {
        match self {
            Shared::Built(text) if Arc::strong_count(text) == 1 && Arc::weak_count(text) > 0 => {
                text.len()
            }
            _ => 0,
        }
    }

    /// Counts the text in the [`Ledger`] this thread entered, unless a ledger counts it already.
    #[inline]
    pub(crate) fn hold(&self) {
        let unmarked = match self {
            Shared::Read(text) => Arc::weak_count(text) == 0,
            Shared::Built(text) => Arc::weak_count(text) == 0,
        };
        if unmarked {
            count(self.bytes(), || self.mark());
        }
    }
}

/// Counts `bytes` in the [`Ledger`] this thread entered, unless a ledger counts them already.
#[inline]
pub(crate) fn hold_bytes(bytes: &Arc<Vec<u8>>) {
    if Arc::weak_count(bytes) == 0 {
        count(bytes.len(), || {
            (Arc::weak_count(bytes) == 0).then(|| Mark::Bytes(Arc::downgrade(bytes)))
        });
    }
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

const LOOK_AFTER_BYTES: usize = 1 << 20;

enum Mark {
    Read(Weak<str>),
    Built(Weak<String>),
    Bytes(Weak<Vec<u8>>),
}

impl Mark {
    fn is_held(&self) -> bool {
        match self {
            Mark::Read(text) => text.strong_count() > 0,
            Mark::Built(text) => text.strong_count() > 0,
            Mark::Bytes(bytes) => bytes.strong_count() > 0,
        }
    }
}

impl fmt::Debug for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.is_held() { "held" } else { "gone" })
    }
}

/// The bytes of the shared strings and byte strings that a query's rows held, each counted once
/// however many rows share it, from when a row it is in is first counted until the ledger finds
/// that no value holds it. It looks once what it counts doubles, and before the query fails for
/// holding too much.
///
/// A ledger marks a string it counts with the one weak reference the string has, so a row that
/// meets a string some ledger counts already counts nothing, and no string counts twice.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    live: AtomicUsize,
    counted: Mutex<Counted>,
    exempt: Mutex<Vec<Mark>>,
}

#[derive(Debug, Default)]
struct Counted {
    marks: Vec<(Mark, usize)>,
    bytes: usize,
    look_at: usize,
}

thread_local! {
    static ENTERED: RefCell<Option<Arc<Ledger>>> = const { RefCell::new(None) };
}

#[inline(never)]
fn count(bytes: usize, mark: impl FnOnce() -> Option<Mark>) {
    ENTERED.with_borrow(|entered| {
        if let Some(ledger) = entered {
            ledger.count(bytes, mark);
        }
    });
}

impl Counted {
    fn forget_gone(&mut self) -> usize {
        let mut gone = 0;
        self.marks.retain(|(mark, bytes)| {
            let held = mark.is_held();
            if !held {
                gone += *bytes;
            }
            held
        });
        self.bytes = self.bytes.saturating_sub(gone);
        self.look_at = self.bytes.saturating_mul(2);
        gone
    }
}

impl Ledger {
    fn count(&self, bytes: usize, mark: impl FnOnce() -> Option<Mark>) {
        let mut counted = self.counted.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mark) = mark() {
            counted.marks.push((mark, bytes));
            self.live.fetch_add(bytes, Relaxed);
            counted.bytes = counted.bytes.saturating_add(bytes);
            if counted.bytes > counted.look_at.max(LOOK_AFTER_BYTES) {
                let gone = counted.forget_gone();
                self.live.fetch_sub(gone, Relaxed);
            }
        }
    }

    /// Marks the shared strings and byte strings of `parameters` so that no row counts them,
    /// since the caller holds each parameter already.
    pub(crate) fn exempt(&self, parameters: &[Datum]) {
        let marks = parameters.iter().filter_map(|value| match value {
            Datum::String(StringValue::Shared(text)) => text.mark(),
            Datum::Bytes(bytes) => {
                (Arc::weak_count(bytes) == 0).then(|| Mark::Bytes(Arc::downgrade(bytes)))
            }
            _ => None,
        });
        self.exempt
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend(marks);
    }

    /// The bytes counted here now, which may still count strings that are gone.
    pub(crate) fn live(&self) -> usize {
        self.live.load(Relaxed)
    }

    /// The bytes counted here once the strings that are gone are forgotten, which a query takes
    /// before it fails for holding too much.
    pub(crate) fn settled(&self) -> usize {
        let gone = self
            .counted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .forget_gone();
        self.live.fetch_sub(gone, Relaxed);
        self.live()
    }

    /// Counts here the shared strings and byte strings in the rows this thread counts until the
    /// scope drops.
    pub(crate) fn enter(self: &Arc<Self>) -> Scope {
        Scope {
            previous: ENTERED.with_borrow_mut(|entered| entered.replace(Arc::clone(self))),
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
