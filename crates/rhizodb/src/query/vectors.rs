//! The `vector()` function, which builds a `VECTOR` value from a list or its text, and the
//! coordinates of a vector as Cypher values.

use crate::error::Error;
use crate::error::ErrorKind;
use crate::vector::CoordinateType;
use crate::vector::MAX_VECTOR_DIMENSION;
use crate::vector::Number;
use crate::vector::Vector;

use super::datum::Datum;
use super::functions::Function;
use super::functions::invalid_value;

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidArgumentValue, message.into())
}

/// `vector(value, dimension, coordinateType)`, whose types the call already admitted and whose
/// first argument is not null. The parser turns the coordinate type into its name.
pub(crate) fn construct(args: Vec<Datum>) -> Result<Datum, Error> {
    let mut args = args.into_iter();
    let value = args.next().unwrap_or(Datum::Null);
    let dimension = match args.next() {
        Some(Datum::Integer(dimension)) => dimension,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => return Err(invalid_value(Function::Vector, &other)),
    };
    let kind = args
        .next()
        .as_ref()
        .and_then(Datum::text)
        .and_then(CoordinateType::from_name)
        .ok_or_else(|| invalid("vector() takes a coordinate type as its third argument"))?;
    let dimension = usize::try_from(dimension)
        .ok()
        .filter(|dimension| (1..=MAX_VECTOR_DIMENSION).contains(dimension))
        .ok_or_else(|| {
            invalid(format!(
                "vector() takes a dimension between 1 and {MAX_VECTOR_DIMENSION}, not {dimension}"
            ))
        })?;
    let numbers = match &value {
        Datum::List(items) => listed(items, dimension)?,
        other => match other.text() {
            Some(text) => parsed(text, dimension, kind)?,
            None => return Err(invalid_value(Function::Vector, other)),
        },
    };
    if numbers.len() != dimension {
        return Err(invalid(format!(
            "vector() got {} coordinates for a dimension of {dimension}",
            numbers.len()
        )));
    }
    Vector::from_numbers(&numbers, kind)
        .map(|vector| Datum::Vector(vector.into()))
        .map_err(|error| invalid(format!("vector() cannot build the vector: {error}")))
}

fn listed(items: &[Datum], dimension: usize) -> Result<Vec<Number>, Error> {
    if items.len() != dimension {
        return Err(invalid(format!(
            "vector() got {} coordinates for a dimension of {dimension}",
            items.len()
        )));
    }
    items
        .iter()
        .map(|item| match item {
            Datum::Integer(value) => Ok(Number::Integer(*value)),
            Datum::Float(value) => Ok(Number::Float(*value)),
            other => Err(invalid(format!(
                "vector() takes numbers as coordinates, not {}",
                other.type_phrase()
            ))),
        })
        .collect()
}

fn parsed(text: &str, dimension: usize, kind: CoordinateType) -> Result<Vec<Number>, Error> {
    let malformed =
        || invalid("vector() takes text of comma-separated numbers between square brackets");
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(malformed)?;
    let mut numbers = Vec::with_capacity(dimension);
    for part in inner.split(',') {
        if numbers.len() == dimension {
            return Err(invalid(format!(
                "vector() got more than {dimension} coordinates for a dimension of {dimension}"
            )));
        }
        let part = part.trim();
        let number = number(part).ok_or_else(malformed)?;
        if !kind.is_float() && matches!(number, Number::Float(_)) && is_whole(part) {
            return Err(invalid(format!(
                "vector() cannot build the vector: {part} does not fit in a {kind} coordinate"
            )));
        }
        numbers.push(number);
    }
    Ok(numbers)
}

fn is_whole(text: &str) -> bool {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn number(text: &str) -> Option<Number> {
    let digits = text.strip_prefix(['-', '+']).unwrap_or(text);
    let mut seen_digit = false;
    for byte in digits.bytes() {
        match byte {
            b'0'..=b'9' => seen_digit = true,
            b'.' | b'e' | b'E' | b'-' | b'+' => {}
            _ => return None,
        }
    }
    if !seen_digit {
        return None;
    }
    if digits.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(value) = text.parse::<i64>()
    {
        return Some(Number::Integer(value));
    }
    text.parse::<f64>().ok().map(Number::Float)
}

/// The coordinates of `vector` as Cypher integers or floats, as its coordinate type holds them.
pub(crate) fn coordinates(vector: &Vector) -> Vec<Datum> {
    if vector.coordinate_type().is_float() {
        vector.to_floats().into_iter().map(Datum::Float).collect()
    } else {
        vector
            .to_integers()
            .into_iter()
            .map(Datum::Integer)
            .collect()
    }
}
