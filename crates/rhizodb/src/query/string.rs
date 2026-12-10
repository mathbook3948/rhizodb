use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

/// The longest string a query copies rather than shares. Sharing takes an allocation of its own,
/// which costs more than copying a string this short.
pub(crate) const COPIED_BYTES: usize = 64;

/// A string value while a query runs. A string longer than [`COPIED_BYTES`] is shared, so
/// copying any string value costs no more than copying that many bytes.
#[derive(Clone)]
pub(crate) enum StringValue {
    Copied(String),
    Shared(Arc<String>),
}

impl StringValue {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            StringValue::Copied(text) => text,
            StringValue::Shared(text) => text,
        }
    }

    /// The text to append to, or the value back when something else still holds the text.
    pub(crate) fn into_growable(self) -> Result<String, Self> {
        match self {
            StringValue::Copied(text) => Ok(text),
            StringValue::Shared(text) => Arc::try_unwrap(text).map_err(StringValue::Shared),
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

impl From<String> for StringValue {
    fn from(text: String) -> Self {
        if text.len() <= COPIED_BYTES {
            StringValue::Copied(text)
        } else {
            StringValue::Shared(Arc::new(text))
        }
    }
}

impl Deref for StringValue {
    type Target = str;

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
