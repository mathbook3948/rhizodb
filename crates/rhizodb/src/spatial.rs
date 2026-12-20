use std::cmp::Ordering;
use std::fmt;
use std::hash::Hash;
use std::hash::Hasher;

use crate::query::float_text;

/// The coordinate reference system of a [`Point`], which gives its coordinates their meaning.
///
/// The variants are declared in the order of their SRIDs, which is the order in which points of
/// different systems sort.
///
/// New variants may be added in any release, so a match needs a catch-all arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum Crs {
    /// WGS 84 longitude and latitude in degrees, SRID 4326.
    Wgs84,
    /// WGS 84 longitude and latitude in degrees and height in meters, SRID 4979.
    Wgs84_3d,
    /// Two Cartesian coordinates, SRID 7203.
    Cartesian,
    /// Three Cartesian coordinates, SRID 9157.
    Cartesian3d,
}

const SYSTEMS: [Crs; 4] = [Crs::Wgs84, Crs::Wgs84_3d, Crs::Cartesian, Crs::Cartesian3d];

impl Crs {
    /// The system's SRID: 4326, 4979, 7203, or 9157.
    pub fn srid(self) -> u32 {
        match self {
            Self::Wgs84 => 4326,
            Self::Wgs84_3d => 4979,
            Self::Cartesian => 7203,
            Self::Cartesian3d => 9157,
        }
    }

    /// The system's name as Cypher writes it: `wgs-84`, `wgs-84-3d`, `cartesian`, or
    /// `cartesian-3d`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Wgs84 => "wgs-84",
            Self::Wgs84_3d => "wgs-84-3d",
            Self::Cartesian => "cartesian",
            Self::Cartesian3d => "cartesian-3d",
        }
    }

    /// How many coordinates a point of the system has: 2 or 3.
    pub fn dimensions(self) -> usize {
        match self {
            Self::Wgs84 | Self::Cartesian => 2,
            Self::Wgs84_3d | Self::Cartesian3d => 3,
        }
    }

    /// Whether the system places points on the Earth, so its coordinates are a longitude, a
    /// latitude, and for 3D a height.
    pub fn is_geographic(self) -> bool {
        matches!(self, Self::Wgs84 | Self::Wgs84_3d)
    }

    /// The system with this SRID.
    pub fn from_srid(srid: i64) -> Option<Self> {
        SYSTEMS
            .into_iter()
            .find(|system| i64::from(system.srid()) == srid)
    }

    /// The system with this name, or with the 2D name `wgs-84-2d` or `cartesian-2d`, in any
    /// letter case.
    pub fn from_name(name: &str) -> Option<Self> {
        SYSTEMS.into_iter().find(|system| {
            system.name().eq_ignore_ascii_case(name)
                || system
                    .two_d_name()
                    .is_some_and(|alias| alias.eq_ignore_ascii_case(name))
        })
    }

    fn two_d_name(self) -> Option<&'static str> {
        match self {
            Self::Wgs84 => Some("wgs-84-2d"),
            Self::Cartesian => Some("cartesian-2d"),
            Self::Wgs84_3d | Self::Cartesian3d => None,
        }
    }

    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Wgs84 => 0,
            Self::Wgs84_3d => 1,
            Self::Cartesian => 2,
            Self::Cartesian3d => 3,
        }
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        SYSTEMS.get(usize::from(code)).copied()
    }
}

/// Why coordinates cannot make a [`Point`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PointError {
    message: String,
}

impl PointError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PointError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PointError {}

/// A 2D or 3D point of Cypher's `POINT` type: finite coordinates in a coordinate reference
/// system.
///
/// Its `Display` text is the `point()` call that builds it, such as
/// `point({x: 1.0, y: 2.0, crs: 'cartesian'})`.
///
/// ```
/// use rhizodb::Crs;
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Point;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let here = Point::new(Crs::Wgs84, &[12.56, 55.67]).unwrap();
/// let parameters = Parameters::from([("here".to_owned(), Value::Point(here))]);
/// let result = db.execute("RETURN $here.latitude AS latitude, $here.crs AS crs", &parameters)?;
/// assert_eq!(result.rows()[0], [Value::Float(55.67), Value::from("wgs-84")]);
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    crs: Crs,
    coordinates: [f64; 3],
}

impl Point {
    /// A point of `crs` at `coordinates`, which hold as many values as the system has
    /// dimensions, or an error when they do not, when one is not finite, or when a geographic
    /// latitude lies outside -90 to 90 degrees.
    ///
    /// A geographic longitude outside -180 to 180 degrees is wrapped around into that range, so
    /// 190 becomes -170.
    pub fn new(crs: Crs, coordinates: &[f64]) -> Result<Self, PointError> {
        if coordinates.len() != crs.dimensions() {
            return Err(PointError::new(format!(
                "a {} point has {} coordinates, not {}",
                crs.name(),
                crs.dimensions(),
                coordinates.len()
            )));
        }
        if coordinates.iter().any(|coordinate| !coordinate.is_finite()) {
            return Err(PointError::new("a point's coordinates must be finite"));
        }
        let mut stored = [0.0; 3];
        stored[..coordinates.len()].copy_from_slice(coordinates);
        if crs.is_geographic() {
            if !(-90.0..=90.0).contains(&stored[1]) {
                return Err(PointError::new(format!(
                    "the latitude {} lies outside -90 to 90 degrees",
                    stored[1]
                )));
            }
            if !(-180.0..=180.0).contains(&stored[0]) {
                stored[0] = (stored[0] + 180.0).rem_euclid(360.0) - 180.0;
            }
        }
        Ok(Self {
            crs,
            coordinates: stored,
        })
    }

    /// The point's coordinate reference system.
    pub fn crs(&self) -> Crs {
        self.crs
    }

    /// The point's coordinates: x and y, then z for a 3D point.
    pub fn coordinates(&self) -> &[f64] {
        &self.coordinates[..self.crs.dimensions()]
    }

    /// The first coordinate, which is the longitude of a geographic point.
    pub fn x(&self) -> f64 {
        self.coordinates[0]
    }

    /// The second coordinate, which is the latitude of a geographic point.
    pub fn y(&self) -> f64 {
        self.coordinates[1]
    }

    /// The third coordinate of a 3D point, which is the height of a geographic one.
    pub fn z(&self) -> Option<f64> {
        (self.crs.dimensions() == 3).then_some(self.coordinates[2])
    }

    /// How `self` sorts against `other`: by SRID, then by each coordinate in turn.
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        self.crs.cmp(&other.crs).then_with(|| {
            self.coordinates()
                .iter()
                .zip(other.coordinates())
                .map(|(a, b)| (a + 0.0).total_cmp(&(b + 0.0)))
                .find(|ordering| ordering.is_ne())
                .unwrap_or(Ordering::Equal)
        })
    }

    /// Feeds `hasher` the same bytes for every two points that [`order`](Self::order) finds
    /// equal.
    pub(crate) fn hash_order(&self, hasher: &mut impl Hasher) {
        self.crs.hash(hasher);
        for coordinate in self.coordinates() {
            (coordinate + 0.0).to_bits().hash(hasher);
        }
    }
}

impl fmt::Display for Point {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("point({")?;
        for (name, coordinate) in ["x", "y", "z"].iter().zip(self.coordinates()) {
            write!(formatter, "{name}: {}, ", float_text(*coordinate))?;
        }
        write!(formatter, "crs: '{}'}})", self.crs.name())
    }
}

#[cfg(test)]
#[path = "spatial.test.rs"]
mod tests;
