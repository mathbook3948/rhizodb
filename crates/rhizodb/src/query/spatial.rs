//! The spatial functions, such as `point()`, and the components of a point.

use crate::error::Error;
use crate::error::ErrorKind;
use crate::spatial::Crs;
use crate::spatial::Point;

use super::datum::Datum;
use super::functions::Function;
use super::functions::invalid_value;

/// A spatial function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SpatialFunction {
    Point,
}

const KEYS: [&str; 8] = [
    "x",
    "y",
    "z",
    "longitude",
    "latitude",
    "height",
    "crs",
    "srid",
];

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidArgumentValue, message.into())
}

/// Applies `function` to `args`, whose types the call already admitted, the first not null.
pub(crate) fn call(function: SpatialFunction, args: Vec<Datum>) -> Result<Datum, Error> {
    let first = args.into_iter().next().unwrap_or(Datum::Null);
    match function {
        SpatialFunction::Point => match first {
            Datum::Map(entries) => {
                let mut fields: [Option<&Datum>; 8] = [None; 8];
                for (key, value) in entries.iter() {
                    let Some(at) = KEYS.iter().position(|known| *known == &**key) else {
                        return Err(invalid(format!("point() does not take the key `{key}`")));
                    };
                    fields[at] = Some(value);
                }
                if fields.iter().flatten().any(|value| value.is_null()) {
                    return Ok(Datum::Null);
                }
                build(fields).map(Datum::Point)
            }
            other => Err(invalid_value(Function::Spatial(function), &other)),
        },
    }
}

fn coordinate(name: &str, value: Option<&Datum>) -> Result<Option<f64>, Error> {
    match value {
        None => Ok(None),
        Some(Datum::Integer(value)) => Ok(Some(*value as f64)),
        Some(Datum::Float(value)) => Ok(Some(*value)),
        Some(other) => Err(invalid(format!(
            "the point coordinate `{name}` is {}, not a number",
            other.type_phrase()
        ))),
    }
}

fn either(
    cartesian: (&str, Option<f64>),
    geographic: (&str, Option<f64>),
) -> Result<Option<f64>, Error> {
    match (cartesian.1, geographic.1) {
        (Some(_), Some(_)) => Err(invalid(format!(
            "point() takes `{}` or `{}`, not both",
            cartesian.0, geographic.0
        ))),
        (one, other) => Ok(one.or(other)),
    }
}

fn build(fields: [Option<&Datum>; 8]) -> Result<Point, Error> {
    let [x, y, z, longitude, latitude, height, crs, srid] = fields;
    let named = match crs {
        None => None,
        Some(Datum::String(name)) => Some(name.as_str()),
        Some(Datum::LongString(name)) => Some(name.as_str()),
        Some(other) => {
            return Err(invalid(format!(
                "the point field `crs` is {}, not a string",
                other.type_phrase()
            )));
        }
    }
    .map(|name| {
        Crs::from_name(name)
            .or_else(|| match name.to_ascii_lowercase().as_str() {
                "wgs-84-2d" => Some(Crs::Wgs84),
                "cartesian-2d" => Some(Crs::Cartesian),
                _ => None,
            })
            .ok_or_else(|| {
                invalid(format!(
                    "`{name}` is not a known coordinate reference system"
                ))
            })
    })
    .transpose()?;
    let numbered = match srid {
        None => None,
        Some(Datum::Integer(srid)) => Some(
            Crs::from_srid(*srid).ok_or_else(|| invalid(format!("{srid} is not a known SRID")))?,
        ),
        Some(other) => {
            return Err(invalid(format!(
                "the point field `srid` is {}, not an integer",
                other.type_phrase()
            )));
        }
    };
    let chosen = match (named, numbered) {
        (Some(named), Some(numbered)) if named != numbered => {
            return Err(invalid(format!(
                "the point's crs `{}` and srid {} name different systems",
                named.name(),
                numbered.srid()
            )));
        }
        (named, numbered) => named.or(numbered),
    };
    let longitude = coordinate("longitude", longitude)?;
    let latitude = coordinate("latitude", latitude)?;
    let height = coordinate("height", height)?;
    let geographic_keys = longitude.is_some() || latitude.is_some() || height.is_some();
    let x = either(("x", coordinate("x", x)?), ("longitude", longitude))?;
    let y = either(("y", coordinate("y", y)?), ("latitude", latitude))?;
    let z = either(("z", coordinate("z", z)?), ("height", height))?;
    let (Some(x), Some(y)) = (x, y) else {
        return Err(invalid(
            "point() needs `x` and `y`, or `longitude` and `latitude`",
        ));
    };
    let coordinates: &[f64] = match z {
        Some(z) => &[x, y, z],
        None => &[x, y],
    };
    let crs = match chosen {
        Some(crs) => crs,
        None => match (geographic_keys, z.is_some()) {
            (true, false) => Crs::Wgs84,
            (true, true) => Crs::Wgs84_3d,
            (false, false) => Crs::Cartesian,
            (false, true) => Crs::Cartesian3d,
        },
    };
    if geographic_keys && !crs.is_geographic() {
        return Err(invalid(format!(
            "a {} point takes `x`, `y`, and `z`, not geographic coordinates",
            crs.name()
        )));
    }
    if coordinates.len() != crs.dimensions() {
        return Err(invalid(format!(
            "a {} point has {} coordinates, not {}",
            crs.name(),
            crs.dimensions(),
            coordinates.len()
        )));
    }
    if coordinates.iter().any(|coordinate| !coordinate.is_finite()) {
        return Err(invalid("a point's coordinates must be finite"));
    }
    Point::new(crs, coordinates).ok_or_else(|| {
        invalid(format!(
            "the latitude {} lies outside -90 to 90 degrees",
            coordinates[1]
        ))
    })
}

/// The component `key` of `point`, as a property access such as `p.x` reads it.
pub(crate) fn component(point: &Point, key: &str) -> Result<Datum, Error> {
    let crs = point.crs();
    let geographic = crs.is_geographic();
    let value = match key {
        "x" => Some(Datum::Float(point.x())),
        "y" => Some(Datum::Float(point.y())),
        "z" => point.z().map(Datum::Float),
        "longitude" if geographic => Some(Datum::Float(point.x())),
        "latitude" if geographic => Some(Datum::Float(point.y())),
        "height" if geographic => point.z().map(Datum::Float),
        "crs" => Some(Datum::string(crs.name().to_owned())),
        "srid" => Some(Datum::Integer(i64::from(crs.srid()))),
        _ => None,
    };
    value.ok_or_else(|| invalid(format!("a {} point has no component `{key}`", crs.name())))
}
