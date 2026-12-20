use std::fmt;
use std::str::FromStr;

/// A 128-bit identifier of Cypher's `UUID` type.
///
/// It reads, in either letter case, and displays, in lowercase, as 32 hexadecimal digits in five groups, `8-4-4-4-12`, such as
/// `550e8400-e29b-41d4-a716-446655440000`, and sorts by its bits as an unsigned number. Its
/// version is whatever its bits say, since the type accepts any.
///
/// ```
/// use rhizodb::Database;
/// use rhizodb::Parameters;
/// use rhizodb::Uuid;
/// use rhizodb::Value;
///
/// let db = Database::in_memory()?;
/// let id: Uuid = "550e8400-e29b-41d4-a716-446655440000".parse().unwrap();
/// let parameters = Parameters::from([("id".to_owned(), Value::Uuid(id))]);
/// let result = db.execute("RETURN uuid.mostSignificantBits($id) AS high", &parameters)?;
/// assert_eq!(result.rows()[0][0], Value::Integer(6128981282234515924));
/// # Ok::<(), rhizodb::Error>(())
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uuid {
    most: u64,
    least: u64,
}

impl Uuid {
    /// The UUID whose bits are `bits`, the first digit in the highest four.
    pub fn from_u128(bits: u128) -> Self {
        Self {
            most: (bits >> 64) as u64,
            least: bits as u64,
        }
    }

    /// The UUID's bits, the first digit in the highest four.
    pub fn as_u128(self) -> u128 {
        (u128::from(self.most) << 64) | u128::from(self.least)
    }

    /// The UUID whose upper and lower 64 bits are `most` and `least` in two's complement, as
    /// Java's `UUID(long, long)` and Cypher's `uuid(most, least)` take them.
    pub fn from_bits(most: i64, least: i64) -> Self {
        Self {
            most: most as u64,
            least: least as u64,
        }
    }

    /// The upper 64 bits in two's complement, as `uuid.mostSignificantBits` gives them.
    pub fn most_significant_bits(self) -> i64 {
        self.most as i64
    }

    /// The lower 64 bits in two's complement, as `uuid.leastSignificantBits` gives them.
    pub fn least_significant_bits(self) -> i64 {
        self.least as i64
    }

    pub(crate) fn to_bytes(self) -> [u8; 16] {
        self.as_u128().to_be_bytes()
    }

    pub(crate) fn from_bytes(bytes: [u8; 16]) -> Self {
        Self::from_u128(u128::from_be_bytes(bytes))
    }
}

/// Text that is not 32 hexadecimal digits in the groups `8-4-4-4-12`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseUuidError;

impl fmt::Display for ParseUuidError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a UUID is 32 hexadecimal digits in the groups 8-4-4-4-12")
    }
}

impl std::error::Error for ParseUuidError {}

const HYPHENS: [usize; 4] = [8, 13, 18, 23];

impl FromStr for Uuid {
    type Err = ParseUuidError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = text.as_bytes();
        if bytes.len() != 36 {
            return Err(ParseUuidError);
        }
        let mut bits = 0u128;
        for (at, byte) in bytes.iter().enumerate() {
            if HYPHENS.contains(&at) {
                if *byte != b'-' {
                    return Err(ParseUuidError);
                }
                continue;
            }
            let digit = char::from(*byte).to_digit(16).ok_or(ParseUuidError)?;
            bits = (bits << 4) | u128::from(digit);
        }
        Ok(Self::from_u128(bits))
    }
}

impl fmt::Display for Uuid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = format!("{:032x}", self.as_u128());
        write!(
            formatter,
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
    }
}

#[cfg(test)]
#[path = "uuid.test.rs"]
mod tests;
