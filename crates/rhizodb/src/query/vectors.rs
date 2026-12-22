//! The vector functions: `vector()`, which builds a `VECTOR` value from a list or its text,
//! `vector_dimension_count()`, `vector_distance()`, and `vector_norm()`, and the coordinates of a
//! vector as Cypher values.

use crate::error::Error;
use crate::error::ErrorKind;
use crate::vector::CoordinateType;
use crate::vector::MAX_VECTOR_DIMENSION;
use crate::vector::Number;
use crate::vector::Vector;

use super::datum::Datum;
use super::functions::Function;
use super::functions::invalid_value;

/// A vector function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum VectorFunction {
    Construct,
    DimensionCount,
    Distance,
    Norm,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidArgumentValue, message.into())
}

/// Applies `function` to `args`, whose types the call already admitted, the first not null. The
/// parser turns a coordinate type or metric into its name.
pub(crate) fn call(function: VectorFunction, args: Vec<Datum>) -> Result<Datum, Error> {
    let called = Function::Vector(function);
    if function == VectorFunction::Construct {
        return construct(args);
    }
    let mut vectors = Vec::with_capacity(2);
    let mut metric = None;
    for arg in &args {
        match arg {
            Datum::Null => return Ok(Datum::Null),
            Datum::Vector(vector) => vectors.push(&**vector),
            text if let Some(text) = text.text() => metric = Some(text),
            other => return Err(invalid_value(called, other)),
        }
    }
    match (function, vectors.as_slice(), metric) {
        (VectorFunction::DimensionCount, [vector], None) => Ok(Datum::Integer(
            i64::try_from(vector.dimension()).unwrap_or(i64::MAX),
        )),
        (VectorFunction::Distance, [a, b], Some(metric)) => distance(a, b, metric),
        (VectorFunction::Norm, [vector], Some(metric)) => norm(vector, metric),
        _ => Err(invalid(format!(
            "{}() got arguments of the wrong types",
            called.name()
        ))),
    }
}

fn singles(vector: &Vector) -> Vec<f32> {
    vector
        .to_floats()
        .into_iter()
        .map(|value| value as f32)
        .collect()
}

enum Sum {
    Single(f32),
    Double(f64),
}

impl Sum {
    fn of_products(
        pairs: impl Iterator<Item = (f32, f32)> + Clone,
        in_double: impl FnOnce() -> f64,
    ) -> Self {
        let single: f32 = pairs.clone().map(|(x, y)| x * y).sum();
        let mut products = pairs;
        let underflowed =
            products.any(|(x, y)| x != 0.0 && y != 0.0 && (x * y).abs() < f32::MIN_POSITIVE);
        if single.is_finite() && !underflowed {
            Self::Single(single)
        } else {
            Self::Double(in_double())
        }
    }

    fn single(self) -> f32 {
        match self {
            Self::Single(sum) => sum,
            Self::Double(sum) => sum as f32,
        }
    }

    fn double(self) -> f64 {
        match self {
            Self::Single(sum) => f64::from(sum),
            Self::Double(sum) => sum,
        }
    }

    fn root(self) -> f32 {
        match self {
            Self::Single(sum) => sum.sqrt(),
            Self::Double(sum) => sum.sqrt() as f32,
        }
    }
}

fn dot(a: &[f32], b: &[f32]) -> Sum {
    let pairs = a.iter().zip(b);
    Sum::of_products(pairs.clone().map(|(x, y)| (*x, *y)), || {
        pairs.map(|(x, y)| f64::from(*x) * f64::from(*y)).sum()
    })
}

fn squared_distance(a: &[f32], b: &[f32]) -> Sum {
    let pairs = a.iter().zip(b);
    Sum::of_products(pairs.clone().map(|(x, y)| (x - y, x - y)), || {
        pairs
            .map(|(x, y)| (f64::from(*x) - f64::from(*y)).powi(2))
            .sum()
    })
}

fn distance(a: &Vector, b: &Vector, metric: &str) -> Result<Datum, Error> {
    if a.dimension() != b.dimension() {
        return Err(invalid(format!(
            "vector_distance() takes two vectors of one dimension, not of {} and {}",
            a.dimension(),
            b.dimension()
        )));
    }
    let (a, b) = (singles(a), singles(b));
    let pairs = a.iter().zip(&b);
    let value = match metric {
        "EUCLIDEAN" => squared_distance(&a, &b).root(),
        "EUCLIDEAN_SQUARED" => squared_distance(&a, &b).single(),
        "MANHATTAN" => pairs.map(|(x, y)| (x - y).abs()).sum::<f32>(),
        "DOT" => -dot(&a, &b).single(),
        "HAMMING" => pairs.filter(|(x, y)| x != y).count() as f32,
        "COSINE" => {
            let lengths = dot(&a, &a).double() * dot(&b, &b).double();
            if lengths == 0.0 {
                return Ok(Datum::Null);
            }
            1.0 - (dot(&a, &b).double() / lengths.sqrt()) as f32
        }
        other => {
            return Err(invalid(format!(
                "vector_distance() takes EUCLIDEAN, EUCLIDEAN_SQUARED, MANHATTAN, COSINE, DOT, \
                 or HAMMING, not {other}"
            )));
        }
    };
    Ok(Datum::Float(f64::from(value)))
}

fn norm(vector: &Vector, metric: &str) -> Result<Datum, Error> {
    let coordinates = singles(vector);
    let value = match metric {
        "EUCLIDEAN" => dot(&coordinates, &coordinates).root(),
        "MANHATTAN" => coordinates.iter().map(|x| x.abs()).sum::<f32>(),
        other => {
            return Err(invalid(format!(
                "vector_norm() takes EUCLIDEAN or MANHATTAN, not {other}"
            )));
        }
    };
    Ok(Datum::Float(f64::from(value)))
}

fn construct(args: Vec<Datum>) -> Result<Datum, Error> {
    let mut args = args.into_iter();
    let value = args.next().unwrap_or(Datum::Null);
    let dimension = match args.next() {
        Some(Datum::Integer(dimension)) => dimension,
        Some(Datum::Null) | None => return Ok(Datum::Null),
        Some(other) => {
            return Err(invalid_value(
                Function::Vector(VectorFunction::Construct),
                &other,
            ));
        }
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
            None => {
                return Err(invalid_value(
                    Function::Vector(VectorFunction::Construct),
                    other,
                ));
            }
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
