use std::convert::identity;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::ComparisonOp;

use super::compare::Comparison;
use super::compare::compare;
use super::compare::equals;
use super::datum::Datum;
use super::datum::Limits;
use super::datum::owned;
use super::eval::from_truth;
use super::eval::overflow;
use super::eval::truth;
use super::eval::type_error;
use super::string::StringValue;
use super::taint::Taint;
use super::temporals;

pub(super) fn list_operand(value: Datum) -> Result<Option<Vec<Datum>>, Error> {
    match value {
        Datum::Null => Ok(None),
        Datum::List(items) => Ok(Some(owned(items))),
        other => Err(type_error(format!(
            "expected a list, got {}",
            other.type_phrase()
        ))),
    }
}

pub(crate) fn list_position(length: usize, index: i64) -> Option<usize> {
    let length = i64::try_from(length).ok()?;
    let position = if index < 0 { length + index } else { index };
    if (0..length).contains(&position) {
        usize::try_from(position).ok()
    } else {
        None
    }
}

pub(super) fn slice(base: Datum, from: Option<&Datum>, to: Option<&Datum>) -> Result<Datum, Error> {
    let items = match base {
        Datum::Null => return Ok(Datum::Null),
        Datum::List(items) => owned(items),
        other => return Err(type_error(format!("cannot slice {}", other.type_phrase()))),
    };
    Ok(sliced(items, from, to)?.map_or(Datum::Null, Datum::list))
}

pub(super) fn sliced<T>(
    items: Vec<T>,
    from: Option<&Datum>,
    to: Option<&Datum>,
) -> Result<Option<Vec<T>>, Error> {
    Ok(slice_range(items.len(), from, to)?.map(|range| {
        items
            .into_iter()
            .skip(range.start)
            .take(range.len())
            .collect()
    }))
}

/// The positions a slice from `from` to `to` keeps of a list of `length` items, or `None` when
/// a bound is null.
pub(crate) fn slice_range(
    length: usize,
    from: Option<&Datum>,
    to: Option<&Datum>,
) -> Result<Option<std::ops::Range<usize>>, Error> {
    let length = i64::try_from(length).unwrap_or(i64::MAX);
    let bound = |bound: Option<&Datum>, default: i64| -> Result<Option<i64>, Error> {
        match bound {
            None => Ok(Some(default)),
            Some(Datum::Null) => Ok(None),
            Some(Datum::Integer(value)) => {
                let value = if *value < 0 { length + value } else { *value };
                Ok(Some(value.clamp(0, length)))
            }
            Some(other) => Err(type_error(format!(
                "a slice bound must be an integer, not {}",
                other.type_phrase()
            ))),
        }
    };
    let (Some(from), Some(to)) = (bound(from, 0)?, bound(to, length)?) else {
        return Ok(None);
    };
    let from = usize::try_from(from).unwrap_or(0);
    let to = usize::try_from(to).unwrap_or(0);
    Ok(Some(from..to.max(from)))
}

pub(super) fn negate(operand: Datum) -> Result<Datum, Error> {
    match operand {
        Datum::Null => Ok(Datum::Null),
        Datum::Integer(value) => value.checked_neg().map(Datum::Integer).ok_or_else(overflow),
        Datum::Float(value) => Ok(Datum::Float(-value)),
        other => Err(type_error(format!("cannot negate {}", other.type_phrase()))),
    }
}

pub(super) fn unary_plus(operand: Datum) -> Result<Datum, Error> {
    match operand {
        value @ (Datum::Null | Datum::Integer(_) | Datum::Float(_)) => Ok(value),
        other => Err(type_error(format!(
            "unary plus needs a number, not {}",
            other.type_phrase()
        ))),
    }
}

pub(super) fn settle(
    result: Result<Datum, Error>,
    doubtful: bool,
    taint: Taint,
) -> Result<(Datum, Taint), Error> {
    match result {
        Ok(value) => Ok((value, taint)),
        Err(_) if doubtful => Ok((Datum::Null, Taint::Whole)),
        Err(error) => Err(error),
    }
}

pub(crate) fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

pub(crate) fn or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(true), _) | (_, Some(true)) => Some(true),
        (Some(false), Some(false)) => Some(false),
        _ => None,
    }
}

pub(crate) fn comparison(op: ComparisonOp, left: &Datum, right: &Datum) -> Option<bool> {
    match op {
        ComparisonOp::Equal => equals(left, right),
        ComparisonOp::NotEqual => equals(left, right).map(|equal| !equal),
        _ => match compare(left, right)? {
            Comparison::Unordered => Some(false),
            Comparison::Identical => {
                matches!(op, ComparisonOp::LessEqual | ComparisonOp::GreaterEqual).then_some(true)
            }
            Comparison::Ordered(ordering) => Some(match op {
                ComparisonOp::Less => ordering.is_lt(),
                ComparisonOp::LessEqual => ordering.is_le(),
                ComparisonOp::Greater => ordering.is_gt(),
                _ => ordering.is_ge(),
            }),
        },
    }
}

pub(crate) fn binary(limits: Limits, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    match op {
        BinaryOp::And => Ok(from_truth(and(truth(&lhs)?, truth(&rhs)?))),
        BinaryOp::Or => Ok(from_truth(or(truth(&lhs)?, truth(&rhs)?))),
        BinaryOp::Xor => {
            let (lhs, rhs) = (truth(&lhs)?, truth(&rhs)?);
            Ok(from_truth(lhs.zip(rhs).map(|(a, b)| a != b)))
        }
        BinaryOp::In => membership(&lhs, rhs),
        BinaryOp::RegexMatch => Ok(Datum::Null),
        BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains => {
            Ok(match (lhs.text(), rhs.text()) {
                (Some(text), Some(part)) => Datum::Boolean(match op {
                    BinaryOp::StartsWith => text.starts_with(part),
                    BinaryOp::EndsWith => text.ends_with(part),
                    _ => text.contains(part),
                }),
                _ => Datum::Null,
            })
        }
        BinaryOp::Add => add(limits, lhs, rhs),
        BinaryOp::Concat => match (lhs, rhs) {
            (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
            (lhs @ Datum::List(_), rhs @ Datum::List(_)) => extended(limits, op, lhs, rhs),
            (lhs, rhs) if lhs.text().is_some() && rhs.text().is_some() => {
                text_joined(limits, op, lhs, rhs)
            }
            (lhs, rhs) => Err(type_error(format!(
                "|| cannot join {} and {}",
                lhs.type_phrase(),
                rhs.type_phrase()
            ))),
        },
        BinaryOp::Subtract
        | BinaryOp::Multiply
        | BinaryOp::Divide
        | BinaryOp::Modulo
        | BinaryOp::Power => arithmetic(op, lhs, rhs),
    }
}

fn membership(needle: &Datum, haystack: Datum) -> Result<Datum, Error> {
    let items = match haystack {
        Datum::Null => return Ok(Datum::Null),
        Datum::List(items) => items,
        other => {
            return Err(type_error(format!(
                "IN needs a list on the right, not {}",
                other.type_phrase()
            )));
        }
    };
    let mut unknown = false;
    for item in items.iter() {
        match equals(needle, item) {
            Some(true) => return Ok(Datum::Boolean(true)),
            None => unknown = true,
            Some(false) => {}
        }
    }
    Ok(if unknown {
        Datum::Null
    } else {
        Datum::Boolean(false)
    })
}

fn add(limits: Limits, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    match (lhs, rhs) {
        (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
        (lhs @ Datum::List(_), rhs) => extended(limits, BinaryOp::Add, lhs, rhs),
        (a, Datum::List(mut b)) => {
            limits.prepend(a, &mut b)?;
            Ok(Datum::List(b))
        }
        (lhs, rhs) if lhs.text().is_some() || rhs.text().is_some() => {
            text_joined(limits, BinaryOp::Add, lhs, rhs)
        }
        (lhs, rhs) => arithmetic(BinaryOp::Add, lhs, rhs),
    }
}

fn text_joined(limits: Limits, op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    let number =
        |value: &Datum| op == BinaryOp::Add && matches!(value, Datum::Integer(_) | Datum::Float(_));
    match (lhs.into_text(), rhs.into_text()) {
        (Ok(a), Ok(b)) => joined(limits, a, &b),
        (Ok(a), Err(b)) if number(&b) => joined(limits, a, &number_text(&b)),
        (Err(a), Ok(b)) if number(&a) => joined(limits, StringValue::from(number_text(&a)), &b),
        (lhs, rhs) => arithmetic(
            op,
            lhs.map_or_else(identity, Datum::from),
            rhs.map_or_else(identity, Datum::from),
        ),
    }
}

pub(super) fn extended(
    limits: Limits,
    op: BinaryOp,
    lhs: Datum,
    rhs: Datum,
) -> Result<Datum, Error> {
    let mut a = match lhs {
        Datum::List(a) if !rhs.is_null() => a,
        lhs => return binary(limits, op, lhs, rhs),
    };
    match rhs {
        Datum::List(b) => limits.extend(&mut a, b)?,
        b if op == BinaryOp::Add => limits.push(&mut a, b)?,
        b => return binary(limits, op, Datum::List(a), b),
    }
    Ok(Datum::List(a))
}

fn joined(limits: Limits, a: StringValue, b: &str) -> Result<Datum, Error> {
    limits.check_bytes(a.len().saturating_add(b.len()))?;
    let joined = match a.into_growable() {
        Ok(a) => a + b,
        Err(a) => [&*a, b].concat(),
    };
    Ok(Datum::string(joined))
}

/// Formats a number the way `toString` does.
pub(crate) fn number_text(value: &Datum) -> String {
    match value {
        Datum::Integer(value) => value.to_string(),
        Datum::Float(value) => float_text(*value),
        _ => String::new(),
    }
}

pub(crate) fn float_text(value: f64) -> String {
    let (plain, scientific) =
        tie_to_even(value, format!("{value}"), format!("{value:e}"), |text| {
            text.parse() == Ok(value)
        });
    java_text(value, plain, scientific, || format!("{value:.1e}"))
}

/// Formats a single-precision number the way Java's `Float.toString` does, with the shortest
/// digits that read back as the same single-precision number.
pub(crate) fn float32_text(value: f32) -> String {
    let (plain, scientific) = tie_to_even(
        f64::from(value),
        format!("{value}"),
        format!("{value:e}"),
        |text| text.parse() == Ok(value),
    );
    java_text(f64::from(value), plain, scientific, || {
        format!("{value:.1e}")
    })
}

// ast-grep-ignore
// The shortest digits of a number are those of the decimal nearest to it, and where the number lies exactly halfway between two decimals of that length Java takes the one whose last digit is even, while the standard library takes the upper one. Only an odd last digit can be the wrong one. With `places` digits after the point, the number is such a midpoint exactly when it is an odd integer over two to the power `places + 1` and twice the number times ten to the power `places`, an integer, lies one from twice the digits. The other decimal is taken only when it reads back as the number, which the lower one beside a power of two may not.
fn tie_to_even(
    value: f64,
    plain: String,
    scientific: String,
    reads_back: impl Fn(&str) -> bool,
) -> (String, String) {
    let even = (|| {
        let (mantissa, exponent) = scientific.split_once('e')?;
        let last = mantissa.bytes().last()?.checked_sub(b'0')?;
        if last % 2 == 0 {
            return None;
        }
        let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
        let places = (digits.len() as i32 - 1).checked_sub(exponent.parse().ok()?)?;
        let bits = value.abs().to_bits();
        let (fraction, biased) = (bits & ((1 << 52) - 1), (bits >> 52) as i32);
        let (whole, power) = if biased == 0 {
            (fraction, -1074)
        } else {
            (fraction | (1 << 52), biased - 1075)
        };
        let power = power + whole.trailing_zeros() as i32;
        if !(1..=24).contains(&places) || power != -places - 1 {
            return None;
        }
        let twice = u128::from(whole >> whole.trailing_zeros()) * 5_u128.pow(places as u32);
        let twice_digits = 2 * digits.parse::<u128>().ok()?;
        let even = if twice == twice_digits - 1 {
            last - 1
        } else if twice == twice_digits + 1 && last < 9 {
            last + 1
        } else {
            return None;
        };
        let with_even = |text: &str, end: usize| {
            let odd = char::from(b'0' + last);
            text[..end].strip_suffix(odd).map(|kept| {
                let kept = kept.len();
                format!(
                    "{}{}{}",
                    &text[..kept],
                    char::from(b'0' + even),
                    &text[end..]
                )
            })
        };
        let scientific = with_even(&scientific, mantissa.len())?;
        let plain = with_even(&plain, plain.len()).unwrap_or_else(|| plain.clone());
        reads_back(&scientific).then_some((plain, scientific))
    })();
    even.unwrap_or((plain, scientific))
}

fn java_text(
    value: f64,
    plain: String,
    scientific: String,
    rounded_to_two_digits: impl FnOnce() -> String,
) -> String {
    if value.is_nan() {
        "NaN".to_owned()
    } else if value.is_infinite() {
        if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned()
    } else if value == 0.0 || (1e-3..1e7).contains(&value.abs()) {
        with_fraction(plain)
    } else {
        match scientific.split_once('e') {
            Some((mantissa, _)) if !mantissa.contains('.') => {
                rounded_to_two_digits().replacen('e', "E", 1)
            }
            Some((mantissa, exponent)) => format!("{mantissa}E{exponent}"),
            None => scientific,
        }
    }
}

fn with_fraction(text: String) -> String {
    if text.contains('.') {
        text
    } else {
        text + ".0"
    }
}

pub(crate) fn arithmetic(op: BinaryOp, lhs: Datum, rhs: Datum) -> Result<Datum, Error> {
    if let Some(result) = temporals::arithmetic(op, &lhs, &rhs) {
        return result;
    }
    match (lhs, rhs) {
        (Datum::Null, _) | (_, Datum::Null) => Ok(Datum::Null),
        (Datum::Integer(a), Datum::Integer(b)) => integer_arithmetic(op, a, b),
        (Datum::Integer(a), Datum::Float(b)) => Ok(float_arithmetic(op, a as f64, b)),
        (Datum::Float(a), Datum::Integer(b)) => Ok(float_arithmetic(op, a, b as f64)),
        (Datum::Float(a), Datum::Float(b)) => Ok(float_arithmetic(op, a, b)),
        (a, b) => Err(type_error(format!(
            "cannot apply an arithmetic operator to {} and {}",
            a.type_phrase(),
            b.type_phrase()
        ))),
    }
}

fn integer_arithmetic(op: BinaryOp, a: i64, b: i64) -> Result<Datum, Error> {
    let divide_by_zero = || Error::new(ErrorKind::DivisionByZero, "integer division by zero");
    let result = match op {
        BinaryOp::Add => a.checked_add(b),
        BinaryOp::Subtract => a.checked_sub(b),
        BinaryOp::Multiply => a.checked_mul(b),
        BinaryOp::Divide => {
            if b == 0 {
                return Err(divide_by_zero());
            }
            a.checked_div(b)
        }
        BinaryOp::Modulo => {
            if b == 0 {
                return Err(divide_by_zero());
            }
            Some(a.wrapping_rem(b))
        }
        _ => return Ok(Datum::Float((a as f64).powf(b as f64))),
    };
    result.map(Datum::Integer).ok_or_else(overflow)
}

fn float_arithmetic(op: BinaryOp, a: f64, b: f64) -> Datum {
    Datum::Float(match op {
        BinaryOp::Add => a + b,
        BinaryOp::Subtract => a - b,
        BinaryOp::Multiply => a * b,
        BinaryOp::Divide => a / b,
        BinaryOp::Modulo => a % b,
        _ => a.powf(b),
    })
}
