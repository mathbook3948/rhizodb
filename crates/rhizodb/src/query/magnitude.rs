//! Lengths and deviations of floats whose squares would leave the range of a float although the
//! result fits.

const EXPONENT_BIAS: i64 = 1023;
const LARGEST_SCALE_EXPONENT: i64 = 1022;

/// A power of two that numbers are divided by before they are squared or multiplied, so that
/// the largest of them lies near one and no square overflows or underflows. Scaling by a power
/// of two is exact, so a result has the bits the same computation gives without a scale
/// wherever that computation stays in range.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scale {
    down: f64,
    up: f64,
}

impl Scale {
    /// The scale for numbers of which `largest` has the largest magnitude. Zero, an infinity,
    /// and NaN give the scale of one, which changes nothing.
    pub(crate) fn of(largest: f64) -> Self {
        if largest == 0.0 || !largest.is_finite() {
            return Self { down: 1.0, up: 1.0 };
        }
        let exponent = ((largest.to_bits() >> 52 & 0x7ff) as i64 - EXPONENT_BIAS)
            .clamp(-LARGEST_SCALE_EXPONENT, LARGEST_SCALE_EXPONENT);
        let power = |exponent: i64| f64::from_bits(((EXPONENT_BIAS + exponent) as u64) << 52);
        Self {
            down: power(-exponent),
            up: power(exponent),
        }
    }

    /// The scale for `numbers`.
    pub(crate) fn spanning(numbers: &[f64]) -> Self {
        let largest = numbers
            .iter()
            .fold(0.0_f64, |largest, number| largest.max(number.abs()));
        Self::of(largest)
    }

    /// `number` at the scale.
    pub(crate) fn lowered(self, number: f64) -> f64 {
        number * self.down
    }

    /// `number`, computed at the scale, as it is without the scale.
    pub(crate) fn raised(self, number: f64) -> f64 {
        number * self.up
    }
}

/// The square root of the sum of the squares of `numbers`.
pub(crate) fn length(numbers: &[f64]) -> f64 {
    let scale = Scale::spanning(numbers);
    let squares: f64 = numbers
        .iter()
        .map(|number| scale.lowered(*number) * scale.lowered(*number))
        .sum();
    scale.raised(squares.sqrt())
}

#[cfg(test)]
#[path = "magnitude.test.rs"]
mod tests;
