use std::cmp::Ordering;
use std::fmt;

use crate::query::float_text;
use crate::query::float32_text;

/// The most coordinates a [`Vector`] holds.
pub const MAX_VECTOR_DIMENSION: usize = 4096;

/// The type of every coordinate of a [`Vector`], in Cypher's order from the smallest integers to
/// the widest floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum CoordinateType {
    /// 8-bit signed integers, Cypher's `INTEGER8`.
    Integer8,
    /// 16-bit signed integers, Cypher's `INTEGER16`.
    Integer16,
    /// 32-bit signed integers, Cypher's `INTEGER32`.
    Integer32,
    /// 64-bit signed integers, Cypher's `INTEGER`.
    Integer64,
    /// Single-precision floats, Cypher's `FLOAT32`.
    Float32,
    /// Double-precision floats, Cypher's `FLOAT`.
    Float64,
}

impl CoordinateType {
    /// Every coordinate type, in Cypher's order.
    pub const ALL: [CoordinateType; 6] = [
        CoordinateType::Integer8,
        CoordinateType::Integer16,
        CoordinateType::Integer32,
        CoordinateType::Integer64,
        CoordinateType::Float32,
        CoordinateType::Float64,
    ];

    /// The name Cypher gives the type: `INTEGER8`, `INTEGER16`, `INTEGER32`, `INTEGER`,
    /// `FLOAT32`, or `FLOAT`.
    pub fn name(self) -> &'static str {
        match self {
            CoordinateType::Integer8 => "INTEGER8",
            CoordinateType::Integer16 => "INTEGER16",
            CoordinateType::Integer32 => "INTEGER32",
            CoordinateType::Integer64 => "INTEGER",
            CoordinateType::Float32 => "FLOAT32",
            CoordinateType::Float64 => "FLOAT",
        }
    }

    /// The type a Cypher name or alias names, such as `INT8`, `INTEGER64`, `SIGNED INTEGER`, or
    /// `FLOAT64`, in any letter case.
    pub fn from_name(name: &str) -> Option<CoordinateType> {
        let words: Vec<String> = name
            .split_ascii_whitespace()
            .map(str::to_ascii_uppercase)
            .collect();
        Some(match words.join(" ").as_str() {
            "INTEGER8" | "INT8" => CoordinateType::Integer8,
            "INTEGER16" | "INT16" => CoordinateType::Integer16,
            "INTEGER32" | "INT32" => CoordinateType::Integer32,
            "INTEGER" | "INT" | "INT64" | "INTEGER64" | "SIGNED INTEGER" => {
                CoordinateType::Integer64
            }
            "FLOAT32" => CoordinateType::Float32,
            "FLOAT" | "FLOAT64" => CoordinateType::Float64,
            _ => return None,
        })
    }

    /// Whether the coordinates are floats.
    pub fn is_float(self) -> bool {
        matches!(self, CoordinateType::Float32 | CoordinateType::Float64)
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            CoordinateType::Integer8 => 0,
            CoordinateType::Integer16 => 1,
            CoordinateType::Integer32 => 2,
            CoordinateType::Integer64 => 3,
            CoordinateType::Float32 => 4,
            CoordinateType::Float64 => 5,
        }
    }

    pub(crate) fn from_code(code: u8) -> Option<CoordinateType> {
        CoordinateType::ALL.get(usize::from(code)).copied()
    }

    pub(crate) fn width(self) -> usize {
        match self {
            CoordinateType::Integer8 => 1,
            CoordinateType::Integer16 => 2,
            CoordinateType::Integer32 | CoordinateType::Float32 => 4,
            CoordinateType::Integer64 | CoordinateType::Float64 => 8,
        }
    }
}

impl fmt::Display for CoordinateType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

/// Why coordinates cannot make a [`Vector`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorError {
    message: String,
}

impl VectorError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for VectorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for VectorError {}

#[derive(Clone, Debug, PartialEq)]
enum Coordinates {
    Integer8(Box<[i8]>),
    Integer16(Box<[i16]>),
    Integer32(Box<[i32]>),
    Integer64(Box<[i64]>),
    Float32(Box<[f32]>),
    Float64(Box<[f64]>),
}

/// A value of Cypher 25's `VECTOR` type: between 1 and [`MAX_VECTOR_DIMENSION`] finite numbers
/// of one [`CoordinateType`], stored and compared as a unit.
///
/// Vectors are equal when their coordinate types, dimensions, and coordinates are. They sort by
/// coordinate type, then by dimension, then by their coordinates in turn.
///
/// ```
/// use rhizodb::CoordinateType;
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Value;
/// use rhizodb::Vector;
///
/// let db = Database::in_memory()?;
/// let embedding = Vector::from_floats(&[0.5, -1.25, 2.0], CoordinateType::Float32).unwrap();
/// let parameters = Parameters::from([("v".to_owned(), Value::Vector(embedding.clone()))]);
/// let result = db.execute("RETURN $v = vector([0.5, -1.25, 2], 3, FLOAT32) AS same", &parameters)?;
/// assert_eq!(result.rows()[0][0], Value::Boolean(true));
/// assert_eq!(embedding.to_string(), "vector([0.5, -1.25, 2.0], 3, FLOAT32 NOT NULL)");
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Debug, PartialEq)]
pub struct Vector {
    coordinates: Coordinates,
}

/// One coordinate as given, before it takes a [`CoordinateType`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Number {
    Integer(i64),
    Float(f64),
}

fn check_dimension(dimension: usize) -> Result<(), VectorError> {
    if dimension == 0 || dimension > MAX_VECTOR_DIMENSION {
        return Err(VectorError::new(format!(
            "a vector has between 1 and {MAX_VECTOR_DIMENSION} coordinates, not {dimension}"
        )));
    }
    Ok(())
}

fn overflow(value: impl fmt::Display, kind: CoordinateType) -> VectorError {
    VectorError::new(format!("{value} does not fit in a {kind} coordinate"))
}

fn narrowed<T: TryFrom<i64>>(
    values: &[i64],
    kind: CoordinateType,
) -> Result<Box<[T]>, VectorError> {
    values
        .iter()
        .map(|value| T::try_from(*value).map_err(|_| overflow(value, kind)))
        .collect()
}

fn truncated(value: f64, kind: CoordinateType) -> Result<i64, VectorError> {
    const TWO_TO_63: f64 = 9_223_372_036_854_775_808.0;
    let whole = value.trunc();
    let fits = match kind {
        CoordinateType::Integer8 => (-128.0..=127.0).contains(&whole),
        CoordinateType::Integer16 => (-32_768.0..=32_767.0).contains(&whole),
        CoordinateType::Integer32 => (-2_147_483_648.0..=2_147_483_647.0).contains(&whole),
        _ => (-TWO_TO_63..TWO_TO_63).contains(&whole),
    };
    if fits {
        Ok(whole as i64)
    } else {
        Err(overflow(float_text(value), kind))
    }
}

impl Vector {
    /// The vector of `values` as coordinates of `kind`. Floats are rounded to the nearest
    /// single-precision number for `Float32`.
    ///
    /// # Errors
    ///
    /// Fails when there are no values or more than [`MAX_VECTOR_DIMENSION`], or when a value
    /// does not fit in an integer `kind`.
    pub fn from_integers(values: &[i64], kind: CoordinateType) -> Result<Vector, VectorError> {
        check_dimension(values.len())?;
        let coordinates = match kind {
            CoordinateType::Integer8 => Coordinates::Integer8(narrowed(values, kind)?),
            CoordinateType::Integer16 => Coordinates::Integer16(narrowed(values, kind)?),
            CoordinateType::Integer32 => Coordinates::Integer32(narrowed(values, kind)?),
            CoordinateType::Integer64 => Coordinates::Integer64(values.into()),
            CoordinateType::Float32 => {
                Coordinates::Float32(values.iter().map(|value| *value as f32).collect())
            }
            CoordinateType::Float64 => {
                Coordinates::Float64(values.iter().map(|value| *value as f64).collect())
            }
        };
        Ok(Vector { coordinates })
    }

    /// The vector of `values` as coordinates of `kind`. Floats are rounded to the nearest
    /// single-precision number for `Float32`, and cut toward zero for an integer `kind`.
    ///
    /// # Errors
    ///
    /// Fails when there are no values or more than [`MAX_VECTOR_DIMENSION`], when a value is
    /// not finite, or when a value does not fit in `kind`.
    pub fn from_floats(values: &[f64], kind: CoordinateType) -> Result<Vector, VectorError> {
        check_dimension(values.len())?;
        if let Some(value) = values.iter().find(|value| !value.is_finite()) {
            return Err(VectorError::new(format!(
                "a vector coordinate cannot be {}",
                float_text(*value)
            )));
        }
        let coordinates = match kind {
            CoordinateType::Float64 => Coordinates::Float64(values.into()),
            CoordinateType::Float32 => Coordinates::Float32(
                values
                    .iter()
                    .map(|value| {
                        let single = *value as f32;
                        if single.is_finite() {
                            Ok(single)
                        } else {
                            Err(overflow(float_text(*value), kind))
                        }
                    })
                    .collect::<Result<_, _>>()?,
            ),
            integer => {
                let whole: Vec<i64> = values
                    .iter()
                    .map(|value| truncated(*value, integer))
                    .collect::<Result<_, _>>()?;
                return Vector::from_integers(&whole, integer);
            }
        };
        Ok(Vector { coordinates })
    }

    /// The vector of `values` as coordinates of `kind`, where each integer converts as in
    /// [`Vector::from_integers`] and each float as in [`Vector::from_floats`].
    pub(crate) fn from_numbers(
        values: &[Number],
        kind: CoordinateType,
    ) -> Result<Vector, VectorError> {
        if kind.is_float() {
            let floats: Vec<f64> = values
                .iter()
                .map(|value| match value {
                    Number::Integer(value) => *value as f64,
                    Number::Float(value) => *value,
                })
                .collect();
            return Vector::from_floats(&floats, kind);
        }
        let mut whole = Vec::with_capacity(values.len());
        for value in values {
            whole.push(match value {
                Number::Integer(value) => *value,
                Number::Float(value) if !value.is_finite() => {
                    return Err(VectorError::new(format!(
                        "a vector coordinate cannot be {}",
                        float_text(*value)
                    )));
                }
                Number::Float(value) => truncated(*value, kind)?,
            });
        }
        Vector::from_integers(&whole, kind)
    }

    /// The type of the coordinates.
    pub fn coordinate_type(&self) -> CoordinateType {
        match &self.coordinates {
            Coordinates::Integer8(_) => CoordinateType::Integer8,
            Coordinates::Integer16(_) => CoordinateType::Integer16,
            Coordinates::Integer32(_) => CoordinateType::Integer32,
            Coordinates::Integer64(_) => CoordinateType::Integer64,
            Coordinates::Float32(_) => CoordinateType::Float32,
            Coordinates::Float64(_) => CoordinateType::Float64,
        }
    }

    /// The number of coordinates.
    pub fn dimension(&self) -> usize {
        match &self.coordinates {
            Coordinates::Integer8(values) => values.len(),
            Coordinates::Integer16(values) => values.len(),
            Coordinates::Integer32(values) => values.len(),
            Coordinates::Integer64(values) => values.len(),
            Coordinates::Float32(values) => values.len(),
            Coordinates::Float64(values) => values.len(),
        }
    }

    /// The coordinates as floats.
    pub fn to_floats(&self) -> Vec<f64> {
        match &self.coordinates {
            Coordinates::Integer8(values) => values.iter().map(|value| f64::from(*value)).collect(),
            Coordinates::Integer16(values) => {
                values.iter().map(|value| f64::from(*value)).collect()
            }
            Coordinates::Integer32(values) => {
                values.iter().map(|value| f64::from(*value)).collect()
            }
            Coordinates::Integer64(values) => values.iter().map(|value| *value as f64).collect(),
            Coordinates::Float32(values) => values.iter().map(|value| f64::from(*value)).collect(),
            Coordinates::Float64(values) => values.to_vec(),
        }
    }

    /// The coordinates as integers, with floats cut toward zero and saturated at the ends of
    /// the 64-bit range.
    pub fn to_integers(&self) -> Vec<i64> {
        match &self.coordinates {
            Coordinates::Integer8(values) => values.iter().map(|value| i64::from(*value)).collect(),
            Coordinates::Integer16(values) => {
                values.iter().map(|value| i64::from(*value)).collect()
            }
            Coordinates::Integer32(values) => {
                values.iter().map(|value| i64::from(*value)).collect()
            }
            Coordinates::Integer64(values) => values.to_vec(),
            Coordinates::Float32(values) => values.iter().map(|value| *value as i64).collect(),
            Coordinates::Float64(values) => values.iter().map(|value| *value as i64).collect(),
        }
    }

    pub(crate) fn byte_size(&self) -> usize {
        self.dimension() * self.coordinate_type().width()
    }

    /// The coordinates as little-endian bytes, `width` bytes each.
    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.dimension() * self.coordinate_type().width());
        match &self.coordinates {
            Coordinates::Integer8(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Coordinates::Integer16(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Coordinates::Integer32(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Coordinates::Integer64(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Coordinates::Float32(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Coordinates::Float64(values) => {
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
        }
        out
    }

    /// The vector of `kind` whose coordinates `bytes` holds as [`Vector::to_bytes`] writes
    /// them, or `None` when the bytes do not make a valid vector.
    pub(crate) fn from_bytes(kind: CoordinateType, bytes: &[u8]) -> Option<Vector> {
        let width = kind.width();
        if !bytes.len().is_multiple_of(width) {
            return None;
        }
        check_dimension(bytes.len() / width).ok()?;
        let chunks = bytes.chunks_exact(width);
        let coordinates = match kind {
            CoordinateType::Integer8 => {
                Coordinates::Integer8(chunks.map(|chunk| chunk[0] as i8).collect())
            }
            CoordinateType::Integer16 => Coordinates::Integer16(
                chunks
                    .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
                    .collect(),
            ),
            CoordinateType::Integer32 => Coordinates::Integer32(
                chunks
                    .map(|chunk| i32::from_le_bytes(chunk.try_into().unwrap_or_default()))
                    .collect(),
            ),
            CoordinateType::Integer64 => Coordinates::Integer64(
                chunks
                    .map(|chunk| i64::from_le_bytes(chunk.try_into().unwrap_or_default()))
                    .collect(),
            ),
            CoordinateType::Float32 => {
                let values: Box<[f32]> = chunks
                    .map(|chunk| f32::from_le_bytes(chunk.try_into().unwrap_or_default()))
                    .collect();
                if !values.iter().all(|value| value.is_finite()) {
                    return None;
                }
                Coordinates::Float32(values)
            }
            CoordinateType::Float64 => {
                let values: Box<[f64]> = chunks
                    .map(|chunk| f64::from_le_bytes(chunk.try_into().unwrap_or_default()))
                    .collect();
                if !values.iter().all(|value| value.is_finite()) {
                    return None;
                }
                Coordinates::Float64(values)
            }
        };
        Some(Vector { coordinates })
    }

    /// Orders vectors by coordinate type, then dimension, then coordinates in turn.
    pub(crate) fn order(&self, other: &Vector) -> Ordering {
        self.coordinate_type()
            .cmp(&other.coordinate_type())
            .then(self.dimension().cmp(&other.dimension()))
            .then_with(|| match (&self.coordinates, &other.coordinates) {
                (Coordinates::Integer8(a), Coordinates::Integer8(b)) => a.cmp(b),
                (Coordinates::Integer16(a), Coordinates::Integer16(b)) => a.cmp(b),
                (Coordinates::Integer32(a), Coordinates::Integer32(b)) => a.cmp(b),
                (Coordinates::Integer64(a), Coordinates::Integer64(b)) => a.cmp(b),
                (Coordinates::Float32(a), Coordinates::Float32(b)) => a
                    .iter()
                    .zip(b.iter())
                    .map(|(a, b)| (a + 0.0).total_cmp(&(b + 0.0)))
                    .find(|order| order.is_ne())
                    .unwrap_or(Ordering::Equal),
                (Coordinates::Float64(a), Coordinates::Float64(b)) => a
                    .iter()
                    .zip(b.iter())
                    .map(|(a, b)| (a + 0.0).total_cmp(&(b + 0.0)))
                    .find(|order| order.is_ne())
                    .unwrap_or(Ordering::Equal),
                _ => Ordering::Equal,
            })
    }

    /// Feeds the vector to a hasher so that vectors [`Vector::order`] calls equal hash alike.
    pub(crate) fn hash_order<H: std::hash::Hasher>(&self, state: &mut H) {
        use std::hash::Hash;
        self.coordinate_type().hash(state);
        match &self.coordinates {
            Coordinates::Float32(values) => {
                for value in values.iter() {
                    (value + 0.0).to_bits().hash(state);
                }
            }
            Coordinates::Float64(values) => {
                for value in values.iter() {
                    (value + 0.0).to_bits().hash(state);
                }
            }
            _ => self.to_bytes().hash(state),
        }
    }
}

fn single_text(value: f32) -> String {
    let short = float32_text(value);
    if short.parse::<f64>().ok().map(|read| read as f32) == Some(value) {
        short
    } else {
        float_text(f64::from(value))
    }
}

impl fmt::Display for Vector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("vector([")?;
        let mut first = true;
        let mut item = |formatter: &mut fmt::Formatter<'_>, text: String| {
            let separator = if first { "" } else { ", " };
            first = false;
            write!(formatter, "{separator}{text}")
        };
        match &self.coordinates {
            Coordinates::Float32(values) => {
                for value in values.iter() {
                    item(formatter, single_text(*value))?;
                }
            }
            Coordinates::Float64(values) => {
                for value in values.iter() {
                    item(formatter, float_text(*value))?;
                }
            }
            _ => {
                for value in self.to_integers() {
                    item(formatter, value.to_string())?;
                }
            }
        }
        write!(
            formatter,
            "], {}, {} NOT NULL)",
            self.dimension(),
            self.coordinate_type()
        )
    }
}

#[cfg(test)]
#[path = "vector.test.rs"]
mod tests;
