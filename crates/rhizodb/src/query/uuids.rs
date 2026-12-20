//! The UUID functions: `uuid()` and the `uuid` namespace.

use crate::error::Error;
use crate::error::ErrorKind;
use crate::uuid::Uuid;

use super::datum::Datum;
use super::functions::Function;
use super::functions::invalid_value;
use super::scalars::random_bits;

/// A UUID function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UuidFunction {
    Construct,
    MostSignificantBits,
    LeastSignificantBits,
}

/// Applies `function` to `args`, whose types the call already admitted.
pub(crate) fn call(function: UuidFunction, args: Vec<Datum>) -> Result<Datum, Error> {
    if args.iter().any(Datum::is_null) {
        return Ok(Datum::Null);
    }
    let called = Function::Uuid(function);
    let uuid = match (function, args.as_slice()) {
        (UuidFunction::Construct, []) => Uuid::from_u128(random_bits()),
        (UuidFunction::Construct, [Datum::Integer(most), Datum::Integer(least)]) => {
            Uuid::from_bits(*most, *least)
        }
        (UuidFunction::Construct, [text]) if let Some(text) = text.text() => {
            text.parse().map_err(|_| {
                Error::new(
                    ErrorKind::InvalidArgumentValue,
                    format!("`{text}` is not a UUID, which is 32 hexadecimal digits in the groups 8-4-4-4-12"),
                )
            })?
        }
        (UuidFunction::MostSignificantBits, [Datum::Uuid(uuid)]) => {
            return Ok(Datum::Integer(uuid.most_significant_bits()));
        }
        (UuidFunction::LeastSignificantBits, [Datum::Uuid(uuid)]) => {
            return Ok(Datum::Integer(uuid.least_significant_bits()));
        }
        (_, args) => {
            let wrong = args
                .iter()
                .find(|arg| !matches!(arg, Datum::Integer(_)))
                .or(args.first())
                .cloned()
                .unwrap_or(Datum::Null);
            return Err(invalid_value(called, &wrong));
        }
    };
    Ok(Datum::Uuid(uuid))
}
