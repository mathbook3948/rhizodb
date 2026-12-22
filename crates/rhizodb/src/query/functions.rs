use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::storage::ReadTransaction;

use super::collections::CollFunction;
use super::compare::equals;
use super::datum::Datum;
use super::datum::Limits;
use super::eval::Env;
use super::operators::arithmetic;
use super::operators::float_text;
use super::scalars;
use super::shape::INSTANT;
use super::shape::NUMBER;
use super::shape::Shape;
use super::shape::admits;
use super::spatial;
use super::spatial::SpatialFunction;
use super::string::StringValue;
use super::string_functions::StringFunction;
use super::temporals::Moment;
use super::temporals::TemporalFunction;
use super::types;
use super::uuids;
use super::uuids::UuidFunction;
use super::vectors;
use super::vectors::VectorFunction;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::NormalForm;
use crate::temporal::arithmetic::Span;
use crate::temporal::build::Kind;

/// A scalar function, resolved by name when the query is bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Function {
    Id,
    Labels,
    Type,
    Keys,
    Properties,
    Size,
    Length,
    Head,
    Last,
    Tail,
    Range,
    Reverse,
    Coalesce,
    ToInteger,
    ToFloat,
    ToString,
    ToBoolean,
    Abs,
    Sign,
    Ceil,
    Floor,
    Round,
    Sqrt,
    Exp,
    Log,
    Log10,
    Sin,
    Cos,
    Tan,
    Asin,
    Acos,
    Atan,
    Atan2,
    Degrees,
    Radians,
    Pi,
    E,
    Rand,
    StartNode,
    EndNode,
    Nodes,
    Relationships,
    ToUpper,
    ToLower,
    Trim,
    LTrim,
    RTrim,
    Substring,
    Replace,
    Split,
    Left,
    Right,
    Exists,
    CharLength,
    ByteLength,
    Cardinality,
    IsEmpty,
    IsNaN,
    NullIf,
    ElementId,
    Power,
    Mod,
    Sinh,
    Cosh,
    Tanh,
    Cot,
    Coth,
    BTrim,
    ToStringOrNull,
    ToIntegerOrNull,
    ToFloatOrNull,
    ToBooleanOrNull,
    Normalize,
    ValueType,
    RandomUuid,
    Haversin,
    Timestamp,
    ToBooleanList,
    ToIntegerList,
    ToFloatList,
    ToStringList,
    CosineSimilarity,
    EuclideanSimilarity,
    Temporal(TemporalFunction),
    Coll(CollFunction),
    String(StringFunction),
    Spatial(SpatialFunction),
    Uuid(UuidFunction),
    Vector(VectorFunction),
}

type Accepted = &'static [Shape];

const ANY: Accepted = &[];
const INTEGER: Accepted = &[Shape::Integer];
const STRING: Accepted = &[Shape::String];
const LIST: Accepted = &[Shape::List];
const PATH: Accepted = &[Shape::Path];
const NODE: Accepted = &[Shape::Node];
const RELATIONSHIP: Accepted = &[Shape::Relationship];
const ELEMENT: Accepted = &[Shape::Node, Shape::Relationship];
const ENTITY: Accepted = &[Shape::Node, Shape::Relationship, Shape::Map];
const LIST_OR_STRING: Accepted = &[Shape::List, Shape::String];
const SIZED: Accepted = &[Shape::List, Shape::String, Shape::Vector];
const LIST_OR_VECTOR: Accepted = &[Shape::List, Shape::Vector];
const VECTOR: Accepted = &[Shape::Vector];
const LIST_STRING_OR_MAP: Accepted = &[Shape::List, Shape::String, Shape::Map];
const INTEGER_CONVERTIBLE: Accepted =
    &[Shape::Integer, Shape::Float, Shape::Boolean, Shape::String];
const FLOAT_CONVERTIBLE: Accepted = &[Shape::Integer, Shape::Float, Shape::String];
const BOOLEAN_CONVERTIBLE: Accepted = &[Shape::Boolean, Shape::Integer, Shape::String];
const STRING_CONVERTIBLE: Accepted = &[
    Shape::String,
    Shape::Integer,
    Shape::Float,
    Shape::Boolean,
    Shape::Date,
    Shape::LocalTime,
    Shape::Time,
    Shape::LocalDateTime,
    Shape::DateTime,
    Shape::Duration,
    Shape::Point,
    Shape::Uuid,
];
const MAP: Accepted = &[Shape::Map];
const POINT: Accepted = &[Shape::Point];
const UUID: Accepted = &[Shape::Uuid];
const UUID_SOURCE: Accepted = &[Shape::String, Shape::Integer];
const DATE_SOURCE: Accepted = &[
    Shape::String,
    Shape::Map,
    Shape::Date,
    Shape::LocalDateTime,
    Shape::DateTime,
];
const TIME_SOURCE: Accepted = &[
    Shape::String,
    Shape::Map,
    Shape::LocalTime,
    Shape::Time,
    Shape::LocalDateTime,
    Shape::DateTime,
];
const DATETIME_SOURCE: Accepted = &[
    Shape::String,
    Shape::Map,
    Shape::LocalDateTime,
    Shape::DateTime,
];
const DURATION_SOURCE: Accepted = &[Shape::String, Shape::Map];
const TEMPORAL: Accepted = &[
    Shape::Date,
    Shape::LocalTime,
    Shape::Time,
    Shape::LocalDateTime,
    Shape::DateTime,
    Shape::Duration,
];
const DATED: Accepted = &[Shape::Date, Shape::LocalDateTime, Shape::DateTime];
const TIMED: Accepted = &[
    Shape::LocalTime,
    Shape::Time,
    Shape::LocalDateTime,
    Shape::DateTime,
];

const fn construct(kind: Kind) -> Function {
    Function::Temporal(TemporalFunction::Construct(kind))
}

const fn clock(kind: Kind, moment: Moment) -> Function {
    Function::Temporal(TemporalFunction::Clock(kind, moment))
}

const fn truncate(kind: Kind) -> Function {
    Function::Temporal(TemporalFunction::Truncate(kind))
}

const fn coll(function: CollFunction) -> Function {
    Function::Coll(function)
}

const fn string(function: StringFunction) -> Function {
    Function::String(function)
}

const fn between(span: Span) -> Function {
    Function::Temporal(TemporalFunction::Between(span))
}

const SIGNATURES: [(&str, Function, usize, usize, &[Accepted]); 153] = [
    ("id", Function::Id, 1, 1, &[ELEMENT]),
    ("labels", Function::Labels, 1, 1, &[NODE]),
    ("type", Function::Type, 1, 1, &[RELATIONSHIP]),
    ("keys", Function::Keys, 1, 1, &[ENTITY]),
    ("properties", Function::Properties, 1, 1, &[ENTITY]),
    ("size", Function::Size, 1, 1, &[SIZED]),
    ("length", Function::Length, 1, 1, &[PATH]),
    ("head", Function::Head, 1, 1, &[LIST]),
    ("last", Function::Last, 1, 1, &[LIST]),
    ("tail", Function::Tail, 1, 1, &[LIST]),
    ("range", Function::Range, 2, 3, &[INTEGER]),
    ("reverse", Function::Reverse, 1, 1, &[LIST_OR_STRING]),
    ("coalesce", Function::Coalesce, 1, usize::MAX, &[ANY]),
    (
        "tointeger",
        Function::ToInteger,
        1,
        1,
        &[INTEGER_CONVERTIBLE],
    ),
    ("tofloat", Function::ToFloat, 1, 1, &[FLOAT_CONVERTIBLE]),
    ("tostring", Function::ToString, 1, 1, &[STRING_CONVERTIBLE]),
    (
        "point",
        Function::Spatial(SpatialFunction::Point),
        1,
        1,
        &[MAP],
    ),
    (
        "uuid",
        Function::Uuid(UuidFunction::Construct),
        0,
        2,
        &[UUID_SOURCE, INTEGER],
    ),
    (
        "uuid.mostsignificantbits",
        Function::Uuid(UuidFunction::MostSignificantBits),
        1,
        1,
        &[UUID],
    ),
    (
        "uuid.leastsignificantbits",
        Function::Uuid(UuidFunction::LeastSignificantBits),
        1,
        1,
        &[UUID],
    ),
    (
        "point.distance",
        Function::Spatial(SpatialFunction::Distance),
        2,
        2,
        &[POINT],
    ),
    (
        "point.withinbbox",
        Function::Spatial(SpatialFunction::WithinBBox),
        3,
        3,
        &[POINT],
    ),
    (
        "toboolean",
        Function::ToBoolean,
        1,
        1,
        &[BOOLEAN_CONVERTIBLE],
    ),
    ("abs", Function::Abs, 1, 1, &[NUMBER]),
    ("sign", Function::Sign, 1, 1, &[NUMBER]),
    ("ceil", Function::Ceil, 1, 1, &[NUMBER]),
    ("ceiling", Function::Ceil, 1, 1, &[NUMBER]),
    ("floor", Function::Floor, 1, 1, &[NUMBER]),
    ("round", Function::Round, 1, 3, &[NUMBER, INTEGER, STRING]),
    ("sqrt", Function::Sqrt, 1, 1, &[NUMBER]),
    ("exp", Function::Exp, 1, 1, &[NUMBER]),
    ("log", Function::Log, 1, 2, &[NUMBER]),
    ("ln", Function::Log, 1, 2, &[NUMBER]),
    ("log10", Function::Log10, 1, 1, &[NUMBER]),
    ("sin", Function::Sin, 1, 1, &[NUMBER]),
    ("cos", Function::Cos, 1, 1, &[NUMBER]),
    ("tan", Function::Tan, 1, 1, &[NUMBER]),
    ("asin", Function::Asin, 1, 1, &[NUMBER]),
    ("acos", Function::Acos, 1, 1, &[NUMBER]),
    ("atan", Function::Atan, 1, 1, &[NUMBER]),
    ("atan2", Function::Atan2, 2, 2, &[NUMBER]),
    ("degrees", Function::Degrees, 1, 1, &[NUMBER]),
    ("radians", Function::Radians, 1, 1, &[NUMBER]),
    ("pi", Function::Pi, 0, 0, &[]),
    ("e", Function::E, 0, 0, &[]),
    ("rand", Function::Rand, 0, 0, &[]),
    ("startnode", Function::StartNode, 1, 1, &[RELATIONSHIP]),
    ("endnode", Function::EndNode, 1, 1, &[RELATIONSHIP]),
    ("nodes", Function::Nodes, 1, 1, &[PATH]),
    ("relationships", Function::Relationships, 1, 1, &[PATH]),
    ("toupper", Function::ToUpper, 1, 1, &[STRING]),
    ("upper", Function::ToUpper, 1, 1, &[STRING]),
    ("tolower", Function::ToLower, 1, 1, &[STRING]),
    ("lower", Function::ToLower, 1, 1, &[STRING]),
    ("trim", Function::Trim, 1, 2, &[STRING]),
    ("btrim", Function::BTrim, 1, 2, &[STRING]),
    ("ltrim", Function::LTrim, 1, 2, &[STRING]),
    ("rtrim", Function::RTrim, 1, 2, &[STRING]),
    ("char_length", Function::CharLength, 1, 1, &[STRING]),
    ("character_length", Function::CharLength, 1, 1, &[STRING]),
    ("byte_length", Function::ByteLength, 1, 1, &[STRING]),
    ("octet_length", Function::ByteLength, 1, 1, &[STRING]),
    ("cardinality", Function::Cardinality, 1, 1, &[LIST]),
    ("path_length", Function::Length, 1, 1, &[PATH]),
    ("isempty", Function::IsEmpty, 1, 1, &[LIST_STRING_OR_MAP]),
    ("isnan", Function::IsNaN, 1, 1, &[NUMBER]),
    ("nullif", Function::NullIf, 2, 2, &[ANY]),
    ("elementid", Function::ElementId, 1, 1, &[ELEMENT]),
    ("power", Function::Power, 2, 2, &[NUMBER]),
    ("mod", Function::Mod, 2, 2, &[NUMBER]),
    ("sinh", Function::Sinh, 1, 1, &[NUMBER]),
    ("cosh", Function::Cosh, 1, 1, &[NUMBER]),
    ("tanh", Function::Tanh, 1, 1, &[NUMBER]),
    ("cot", Function::Cot, 1, 1, &[NUMBER]),
    ("coth", Function::Coth, 1, 1, &[NUMBER]),
    ("tostringornull", Function::ToStringOrNull, 1, 1, &[ANY]),
    ("tointegerornull", Function::ToIntegerOrNull, 1, 1, &[ANY]),
    ("tofloatornull", Function::ToFloatOrNull, 1, 1, &[ANY]),
    ("tobooleanornull", Function::ToBooleanOrNull, 1, 1, &[ANY]),
    ("substring", Function::Substring, 2, 3, &[STRING, INTEGER]),
    ("replace", Function::Replace, 3, 3, &[STRING]),
    ("split", Function::Split, 2, 2, &[STRING]),
    ("left", Function::Left, 2, 2, &[STRING, INTEGER]),
    ("right", Function::Right, 2, 2, &[STRING, INTEGER]),
    ("exists", Function::Exists, 1, 1, &[ANY]),
    ("normalize", Function::Normalize, 1, 2, &[STRING]),
    ("valuetype", Function::ValueType, 1, 1, &[ANY]),
    ("randomuuid", Function::RandomUuid, 0, 0, &[]),
    ("haversin", Function::Haversin, 1, 1, &[NUMBER]),
    ("timestamp", Function::Timestamp, 0, 0, &[]),
    ("tobooleanlist", Function::ToBooleanList, 1, 1, &[LIST]),
    (
        "tointegerlist",
        Function::ToIntegerList,
        1,
        1,
        &[LIST_OR_VECTOR],
    ),
    (
        "tofloatlist",
        Function::ToFloatList,
        1,
        1,
        &[LIST_OR_VECTOR],
    ),
    ("tostringlist", Function::ToStringList, 1, 1, &[LIST]),
    ("coll.distinct", coll(CollFunction::Distinct), 1, 1, &[LIST]),
    (
        "coll.flatten",
        coll(CollFunction::Flatten),
        1,
        2,
        &[LIST, INTEGER],
    ),
    ("coll.hasallof", coll(CollFunction::HasAllOf), 2, 2, &[LIST]),
    ("coll.hasanyof", coll(CollFunction::HasAnyOf), 2, 2, &[LIST]),
    (
        "coll.hasnoneof",
        coll(CollFunction::HasNoneOf),
        2,
        2,
        &[LIST],
    ),
    (
        "coll.indexof",
        coll(CollFunction::IndexOf),
        2,
        2,
        &[LIST, ANY],
    ),
    (
        "coll.insert",
        coll(CollFunction::Insert),
        3,
        3,
        &[LIST, INTEGER, ANY],
    ),
    ("coll.max", coll(CollFunction::Max), 1, 1, &[LIST]),
    ("coll.min", coll(CollFunction::Min), 1, 1, &[LIST]),
    (
        "coll.remove",
        coll(CollFunction::Remove),
        2,
        2,
        &[LIST, INTEGER],
    ),
    ("coll.sort", coll(CollFunction::Sort), 1, 1, &[LIST]),
    ("coll.zip", coll(CollFunction::Zip), 2, usize::MAX, &[LIST]),
    (
        "string.indexof",
        string(StringFunction::IndexOf),
        2,
        2,
        &[STRING],
    ),
    (
        "string.join",
        string(StringFunction::Join),
        2,
        2,
        &[LIST, STRING],
    ),
    (
        "string.regexreplace",
        string(StringFunction::RegexReplace),
        3,
        3,
        &[STRING],
    ),
    (
        "vector",
        Function::Vector(VectorFunction::Construct),
        3,
        3,
        &[LIST_OR_STRING, INTEGER, STRING],
    ),
    (
        "vector_dimension_count",
        Function::Vector(VectorFunction::DimensionCount),
        1,
        1,
        &[VECTOR],
    ),
    (
        "vector_distance",
        Function::Vector(VectorFunction::Distance),
        3,
        3,
        &[VECTOR, VECTOR, STRING],
    ),
    (
        "vector_norm",
        Function::Vector(VectorFunction::Norm),
        2,
        2,
        &[VECTOR, STRING],
    ),
    (
        "vector.similarity.cosine",
        Function::CosineSimilarity,
        2,
        2,
        &[LIST_OR_VECTOR],
    ),
    (
        "vector.similarity.euclidean",
        Function::EuclideanSimilarity,
        2,
        2,
        &[LIST_OR_VECTOR],
    ),
    ("date", construct(Kind::Date), 0, 2, &[DATE_SOURCE, STRING]),
    (
        "localtime",
        construct(Kind::LocalTime),
        0,
        2,
        &[TIME_SOURCE, STRING],
    ),
    ("time", construct(Kind::Time), 0, 2, &[TIME_SOURCE, STRING]),
    (
        "localdatetime",
        construct(Kind::LocalDateTime),
        0,
        2,
        &[DATETIME_SOURCE, STRING],
    ),
    (
        "datetime",
        construct(Kind::DateTime),
        0,
        2,
        &[DATETIME_SOURCE, STRING],
    ),
    (
        "date.transaction",
        clock(Kind::Date, Moment::Transaction),
        0,
        1,
        &[STRING],
    ),
    (
        "date.statement",
        clock(Kind::Date, Moment::Statement),
        0,
        1,
        &[STRING],
    ),
    (
        "date.realtime",
        clock(Kind::Date, Moment::Realtime),
        0,
        1,
        &[STRING],
    ),
    (
        "localtime.transaction",
        clock(Kind::LocalTime, Moment::Transaction),
        0,
        1,
        &[STRING],
    ),
    (
        "localtime.statement",
        clock(Kind::LocalTime, Moment::Statement),
        0,
        1,
        &[STRING],
    ),
    (
        "localtime.realtime",
        clock(Kind::LocalTime, Moment::Realtime),
        0,
        1,
        &[STRING],
    ),
    (
        "time.transaction",
        clock(Kind::Time, Moment::Transaction),
        0,
        1,
        &[STRING],
    ),
    (
        "time.statement",
        clock(Kind::Time, Moment::Statement),
        0,
        1,
        &[STRING],
    ),
    (
        "time.realtime",
        clock(Kind::Time, Moment::Realtime),
        0,
        1,
        &[STRING],
    ),
    (
        "localdatetime.transaction",
        clock(Kind::LocalDateTime, Moment::Transaction),
        0,
        1,
        &[STRING],
    ),
    (
        "localdatetime.statement",
        clock(Kind::LocalDateTime, Moment::Statement),
        0,
        1,
        &[STRING],
    ),
    (
        "localdatetime.realtime",
        clock(Kind::LocalDateTime, Moment::Realtime),
        0,
        1,
        &[STRING],
    ),
    (
        "datetime.transaction",
        clock(Kind::DateTime, Moment::Transaction),
        0,
        1,
        &[STRING],
    ),
    (
        "datetime.statement",
        clock(Kind::DateTime, Moment::Statement),
        0,
        1,
        &[STRING],
    ),
    (
        "datetime.realtime",
        clock(Kind::DateTime, Moment::Realtime),
        0,
        1,
        &[STRING],
    ),
    (
        "date.truncate",
        truncate(Kind::Date),
        2,
        3,
        &[STRING, DATED, MAP],
    ),
    (
        "localtime.truncate",
        truncate(Kind::LocalTime),
        2,
        3,
        &[STRING, TIMED, MAP],
    ),
    (
        "time.truncate",
        truncate(Kind::Time),
        2,
        3,
        &[STRING, TIMED, MAP],
    ),
    (
        "localdatetime.truncate",
        truncate(Kind::LocalDateTime),
        2,
        3,
        &[STRING, DATED, MAP],
    ),
    (
        "datetime.truncate",
        truncate(Kind::DateTime),
        2,
        3,
        &[STRING, DATED, MAP],
    ),
    (
        "datetime.fromepoch",
        Function::Temporal(TemporalFunction::FromEpoch),
        2,
        2,
        &[INTEGER],
    ),
    (
        "datetime.fromepochmillis",
        Function::Temporal(TemporalFunction::FromEpochMillis),
        1,
        1,
        &[INTEGER],
    ),
    (
        "duration",
        Function::Temporal(TemporalFunction::Duration),
        1,
        1,
        &[DURATION_SOURCE],
    ),
    ("duration.between", between(Span::Whole), 2, 2, &[INSTANT]),
    ("duration_between", between(Span::Whole), 2, 2, &[INSTANT]),
    (
        "format",
        Function::Temporal(TemporalFunction::Format),
        1,
        2,
        &[TEMPORAL, STRING],
    ),
    (
        "zoned_datetime",
        construct(Kind::DateTime),
        0,
        2,
        &[DATETIME_SOURCE, STRING],
    ),
    (
        "local_datetime",
        construct(Kind::LocalDateTime),
        0,
        2,
        &[DATETIME_SOURCE, STRING],
    ),
    (
        "local_time",
        construct(Kind::LocalTime),
        0,
        2,
        &[TIME_SOURCE, STRING],
    ),
    (
        "zoned_time",
        construct(Kind::Time),
        0,
        2,
        &[TIME_SOURCE, STRING],
    ),
    ("duration.inmonths", between(Span::Months), 2, 2, &[INSTANT]),
    ("duration.indays", between(Span::Days), 2, 2, &[INSTANT]),
    (
        "duration.inseconds",
        between(Span::Seconds),
        2,
        2,
        &[INSTANT],
    ),
];

impl Function {
    pub(crate) fn lookup(name: &str) -> Option<Function> {
        SIGNATURES
            .iter()
            .find(|(candidate, ..)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, function, ..)| *function)
    }

    pub(crate) fn accepts(self, count: usize) -> bool {
        SIGNATURES
            .iter()
            .find(|(_, function, ..)| *function == self)
            .is_some_and(|(_, _, min, max, _)| (*min..=*max).contains(&count))
    }

    /// The shapes the argument at `index` accepts, where none means any. The binder checks the
    /// arguments whose shape the query text decides against them, and a call checks the values it
    /// gets against them, so a function takes the same types whichever way they arrive.
    pub(crate) fn parameter(self, index: usize) -> &'static [Shape] {
        SIGNATURES
            .iter()
            .find(|(_, function, ..)| *function == self)
            .and_then(|(.., parameters)| parameters.get(index).or(parameters.last()))
            .copied()
            .unwrap_or(ANY)
    }

    /// The error kind for an argument of a type the function does not take, when it differs
    /// from the kind a type error has elsewhere: every argument of `range()` raises
    /// [`ErrorKind::NonIntegerArgument`].
    pub(crate) fn argument_error(self) -> Option<ErrorKind> {
        (self == Function::Range).then_some(ErrorKind::NonIntegerArgument)
    }

    #[cfg(test)]
    pub(crate) fn arities() -> impl Iterator<Item = (&'static str, usize, usize)> {
        SIGNATURES
            .iter()
            .map(|(name, _, min, max, _)| (*name, *min, *max))
    }

    pub(crate) fn name(self) -> &'static str {
        SIGNATURES
            .iter()
            .find(|(_, function, ..)| *function == self)
            .map_or("function", |(name, ..)| name)
    }
}

/// A function got a value whose type it cannot work with.
pub(crate) fn invalid_value(function: Function, value: &Datum) -> Error {
    Error::rejecting_type(
        ErrorKind::InvalidArgumentValue,
        format!("{}() cannot take {}", function.name(), value.type_phrase()),
    )
}

fn integer(value: usize) -> Datum {
    Datum::Integer(i64::try_from(value).unwrap_or(i64::MAX))
}

fn random_unit() -> f64 {
    let bits = RandomState::new().hash_one(std::time::SystemTime::now());
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

impl<T: ReadTransaction> Env<'_, T> {
    pub(crate) fn call(&self, function: Function, args: Vec<Datum>) -> Result<Datum, Error> {
        admit_arguments(function, &args)?;
        let count = args.len();
        let mut args = args.into_iter();
        let first = args.next().unwrap_or(Datum::Null);
        let second = args.next();
        let third = args.next();
        if !matches!(
            function,
            Function::Pi
                | Function::E
                | Function::Rand
                | Function::Exists
                | Function::Coalesce
                | Function::ValueType
                | Function::RandomUuid
                | Function::Uuid(_)
                | Function::Timestamp
                | Function::Temporal(_)
        ) && first.is_null()
        {
            return Ok(Datum::Null);
        }
        let invalid = |value: &Datum| invalid_value(function, value);
        match function {
            Function::Coalesce => Ok([Some(first), second, third]
                .into_iter()
                .flatten()
                .chain(args)
                .find(|value| !value.is_null())
                .unwrap_or(Datum::Null)),
            Function::NullIf => Ok(match second {
                Some(other) if equals(&first, &other) == Some(true) => Datum::Null,
                _ => first,
            }),
            Function::ElementId => match first {
                Datum::Node(id) => Ok(Datum::string(format!("node:{}", id.0))),
                Datum::Relationship(id) => Ok(Datum::string(format!("relationship:{}", id.0))),
                other => Err(invalid(&other)),
            },
            Function::CharLength => Ok(integer(string_argument(function, first)?.chars().count())),
            Function::ByteLength => Ok(integer(string_argument(function, first)?.len())),
            Function::Cardinality => match first {
                Datum::List(items) => Ok(integer(items.len())),
                other => Err(invalid(&other)),
            },
            Function::IsEmpty => match first {
                Datum::List(items) => Ok(Datum::Boolean(items.is_empty())),
                ref text if let Some(text) = text.text() => Ok(Datum::Boolean(text.is_empty())),
                Datum::Map(entries) => Ok(Datum::Boolean(entries.is_empty())),
                other => Err(invalid(&other)),
            },
            Function::IsNaN => match first {
                Datum::Integer(_) => Ok(Datum::Boolean(false)),
                Datum::Float(value) => Ok(Datum::Boolean(value.is_nan())),
                other => Err(invalid(&other)),
            },
            Function::Power | Function::Mod => {
                let Some(second) = second.filter(|value| !value.is_null()) else {
                    return Ok(Datum::Null);
                };
                let op = if function == Function::Power {
                    BinaryOp::Power
                } else {
                    BinaryOp::Modulo
                };
                for value in [&first, &second] {
                    if !matches!(value, Datum::Integer(_) | Datum::Float(_)) {
                        return Err(invalid(value));
                    }
                }
                arithmetic(op, first, second)
            }
            Function::ToStringOrNull => Ok(to_string(first).unwrap_or(Datum::Null)),
            Function::ToIntegerOrNull => Ok(to_integer(first).unwrap_or(Datum::Null)),
            Function::ToFloatOrNull => Ok(to_float(first).unwrap_or(Datum::Null)),
            Function::ToBooleanOrNull => Ok(to_boolean(first).unwrap_or(Datum::Null)),
            Function::Exists => Ok(Datum::Boolean(!first.is_null())),
            Function::ValueType => Ok(Datum::string(types::type_name(&first))),
            Function::RandomUuid => Ok(scalars::random_uuid()),
            Function::Timestamp => Ok(Datum::Integer(
                i64::try_from(self.now.statement.epoch_nanos().div_euclid(1_000_000))
                    .unwrap_or(i64::MAX),
            )),
            Function::Haversin => Ok(Datum::Float(
                (1.0 - float_argument(function, &first)?.cos()) / 2.0,
            )),
            Function::ToBooleanList => scalars::convert_list("toBooleanList", first, |item| {
                to_boolean(item).ok().filter(|value| !value.is_null())
            }),
            Function::ToIntegerList => scalars::convert_list("toIntegerList", first, |item| {
                to_integer(item).ok().filter(|value| !value.is_null())
            }),
            Function::ToFloatList => scalars::convert_list("toFloatList", first, |item| {
                to_float(item).ok().filter(|value| !value.is_null())
            }),
            Function::ToStringList => scalars::convert_list("toStringList", first, |item| {
                to_string(item).ok().filter(|value| !value.is_null())
            }),
            Function::CosineSimilarity | Function::EuclideanSimilarity => {
                let name = function.name();
                let Some(second) = second.filter(|value| !value.is_null()) else {
                    return Ok(Datum::Null);
                };
                match (
                    scalars::vector(name, &first)?,
                    scalars::vector(name, &second)?,
                ) {
                    (Some(a), Some(b)) => {
                        scalars::similarity(name, function == Function::CosineSimilarity, &a, &b)
                    }
                    _ => Ok(Datum::Null),
                }
            }
            Function::Round if count > 1 => {
                let value = float_argument(function, &first)?;
                let precision = match second {
                    Some(Datum::Integer(precision)) => precision,
                    Some(Datum::Null) | None => return Ok(Datum::Null),
                    Some(other) => return Err(invalid(&other)),
                };
                match third {
                    None => scalars::round(value, precision, None),
                    Some(Datum::Null) => Ok(Datum::Null),
                    Some(ref mode) if let Some(mode) = mode.text() => {
                        scalars::round(value, precision, Some(mode))
                    }
                    Some(other) => Err(invalid(&other)),
                }
            }
            Function::Normalize => {
                let text = string_argument(function, first)?;
                let form = match second {
                    None => NormalForm::Nfc,
                    Some(Datum::Null) => return Ok(Datum::Null),
                    Some(ref name) if let Some(name) = name.text() => NormalForm::named(name)
                        .ok_or_else(|| {
                            Error::new(
                                ErrorKind::InvalidArgumentValue,
                                format!("normalize() knows no normal form `{name}`"),
                            )
                        })?,
                    Some(other) => return Err(invalid(&other)),
                };
                self.limits.text(normalized(&text, form))
            }
            Function::Pi => Ok(Datum::Float(std::f64::consts::PI)),
            Function::E => Ok(Datum::Float(std::f64::consts::E)),
            Function::Rand => Ok(Datum::Float(random_unit())),
            Function::Id => match first {
                Datum::Node(id) => Ok(Datum::Integer(id.0 as i64)),
                Datum::Relationship(id) => Ok(Datum::Integer(id.0 as i64)),
                other => Err(invalid(&other)),
            },
            Function::Labels => match first {
                Datum::Node(id) => {
                    let mut names = self.node_label_names(id)?;
                    names.sort_unstable();
                    Ok(Datum::list(names.into_iter().map(Datum::string).collect()))
                }
                other => Err(invalid(&other)),
            },
            Function::Type => match first {
                Datum::Relationship(id) => {
                    Ok(Datum::string(self.relationship_type(id)?.to_string()))
                }
                other => Err(invalid(&other)),
            },
            Function::Keys => {
                let names = match first {
                    Datum::Node(id) => self.node_keys(id)?,
                    Datum::Relationship(id) => self.relationship_keys(id)?,
                    Datum::Map(entries) => entries.keys().cloned().collect(),
                    other => return Err(invalid(&other)),
                };
                Ok(Datum::list(
                    names
                        .iter()
                        .map(|name| Datum::string(name.to_string()))
                        .collect(),
                ))
            }
            Function::Properties => Ok(Datum::Map(match first {
                Datum::Node(id) => Arc::new(self.property_map(&self.node(id)?.properties)?.into()),
                Datum::Relationship(id) => Arc::new(
                    self.property_map(&self.relationship(id)?.properties)?
                        .into(),
                ),
                Datum::Map(entries) => entries,
                other => return Err(invalid(&other)),
            })),
            Function::Size => match first {
                Datum::List(items) => Ok(integer(items.len())),
                Datum::Vector(vector) => Ok(integer(vector.dimension())),
                ref text if let Some(text) = text.text() => Ok(integer(text.chars().count())),
                other => Err(invalid(&other)),
            },
            Function::Length => match first {
                Datum::Path(path) => Ok(integer(path.relationships.len())),
                other => Err(invalid(&other)),
            },
            Function::Head | Function::Last | Function::Tail => match first {
                Datum::List(items) => Ok(match function {
                    Function::Head => items.first().cloned().unwrap_or(Datum::Null),
                    Function::Last => items.last().cloned().unwrap_or(Datum::Null),
                    _ => self.call_tail(&items)?,
                }),
                other => Err(invalid(&other)),
            },
            Function::Reverse => self.call_reverse(function, first),
            Function::Range => self.call_range(first, second, third),
            Function::ToInteger => to_integer(first),
            Function::ToFloat => to_float(first),
            Function::ToString => to_string(first),
            Function::ToBoolean => to_boolean(first),
            Function::Abs => match first {
                Datum::Integer(value) => value
                    .checked_abs()
                    .map(Datum::Integer)
                    .ok_or_else(|| Error::new(ErrorKind::IntegerOverflow, "abs() overflowed")),
                Datum::Float(value) => Ok(Datum::Float(value.abs())),
                other => Err(invalid(&other)),
            },
            Function::Sign => match first {
                Datum::Integer(value) => Ok(Datum::Integer(value.signum())),
                Datum::Float(value) if value == 0.0 || value.is_nan() => Ok(Datum::Integer(0)),
                Datum::Float(value) => Ok(Datum::Integer(if value > 0.0 { 1 } else { -1 })),
                other => Err(invalid(&other)),
            },
            Function::Atan2 => {
                let y = float_argument(function, &first)?;
                match second {
                    Some(Datum::Null) | None => Ok(Datum::Null),
                    Some(x) => Ok(Datum::Float(y.atan2(float_argument(function, &x)?))),
                }
            }
            Function::Ceil
            | Function::Floor
            | Function::Round
            | Function::Sqrt
            | Function::Exp
            | Function::Log
            | Function::Log10
            | Function::Sinh
            | Function::Cosh
            | Function::Tanh
            | Function::Cot
            | Function::Coth
            | Function::Sin
            | Function::Cos
            | Function::Tan
            | Function::Asin
            | Function::Acos
            | Function::Atan
            | Function::Degrees
            | Function::Radians => {
                let value = float_argument(function, &first)?;
                if function == Function::Log && count == 2 {
                    return match second {
                        Some(Datum::Null) | None => Ok(Datum::Null),
                        Some(argument) => Ok(Datum::Float(
                            float_argument(function, &argument)?.log(value),
                        )),
                    };
                }
                Ok(Datum::Float(match function {
                    Function::Ceil => value.ceil(),
                    Function::Floor => value.floor(),
                    Function::Round => round_half_up(value),
                    Function::Sqrt => value.sqrt(),
                    Function::Exp => value.exp(),
                    Function::Log => value.ln(),
                    Function::Log10 => value.log10(),
                    Function::Sinh => value.sinh(),
                    Function::Cosh => value.cosh(),
                    Function::Tanh => value.tanh(),
                    Function::Cot => 1.0 / value.tan(),
                    Function::Coth => 1.0 / value.tanh(),
                    Function::Sin => value.sin(),
                    Function::Cos => value.cos(),
                    Function::Tan => value.tan(),
                    Function::Asin => value.asin(),
                    Function::Acos => value.acos(),
                    Function::Atan => value.atan(),
                    Function::Degrees => value.to_degrees(),
                    _ => value.to_radians(),
                }))
            }
            Function::StartNode | Function::EndNode => match first {
                Datum::Relationship(id) => {
                    let record = self.relationship(id)?;
                    Ok(Datum::Node(if function == Function::StartNode {
                        record.source
                    } else {
                        record.target
                    }))
                }
                other => Err(invalid(&other)),
            },
            Function::Nodes => match first {
                Datum::Path(path) => Ok(Datum::list(
                    path.nodes.into_iter().map(Datum::Node).collect(),
                )),
                other => Err(invalid(&other)),
            },
            Function::Relationships => match first {
                Datum::Path(path) => Ok(Datum::list(
                    path.relationships
                        .into_iter()
                        .map(Datum::Relationship)
                        .collect(),
                )),
                other => Err(invalid(&other)),
            },
            Function::ToUpper | Function::ToLower => self.call_case(function, first),
            Function::Trim | Function::BTrim | Function::LTrim | Function::RTrim => {
                self.call_trim(function, first, second)
            }
            Function::Substring => self.call_substring(function, first, second, third),
            Function::Left | Function::Right => self.call_side(function, first, second),
            Function::Replace => self.call_replace(function, first, second, third),
            Function::Temporal(temporal) => {
                let args = std::iter::once(first).chain(second).chain(third);
                self.call_temporal(temporal, args.take(count).collect())
            }
            Function::Split => self.call_split(function, first, second),
            Function::String(string) => {
                let all = std::iter::once(first).chain(second).chain(third);
                self.call_string(string, all.collect())
            }
            Function::Uuid(uuid) => {
                let all = std::iter::once(first).chain(second).chain(third);
                uuids::call(uuid, all.take(count).collect())
            }
            Function::Spatial(spatial) => {
                let all = std::iter::once(first).chain(second).chain(third);
                spatial::call(spatial, all.collect())
            }
            Function::Vector(vector) => {
                let all = std::iter::once(first).chain(second).chain(third);
                vectors::call(vector, all.collect())
            }
            Function::Coll(coll) => {
                let all = std::iter::once(first)
                    .chain(second)
                    .chain(third)
                    .chain(args);
                self.call_coll(coll, all.collect())
            }
        }
    }

    #[inline(never)]
    fn call_tail(&self, items: &[Datum]) -> Result<Datum, Error> {
        let mut tail = Vec::with_capacity(items.len().saturating_sub(1));
        self.pour(&mut tail, items.iter().skip(1).cloned())?;
        Ok(Datum::list(tail))
    }

    #[inline(never)]
    fn call_reverse(&self, function: Function, first: Datum) -> Result<Datum, Error> {
        match first {
            Datum::List(items) => self.reversed_list(items),
            ref text if let Some(text) = text.text() => self.reversed_text(text).map(Datum::string),
            other => Err(invalid_value(function, &other)),
        }
    }

    #[inline(never)]
    fn call_range(
        &self,
        first: Datum,
        second: Option<Datum>,
        third: Option<Datum>,
    ) -> Result<Datum, Error> {
        match range_span(first, second, third, self.limits)? {
            Some(items) => {
                let mut built = Vec::with_capacity(items.size_hint().1.unwrap_or(0));
                self.pour(&mut built, items.map(Datum::Integer))?;
                Ok(Datum::list(built))
            }
            None => Ok(Datum::Null),
        }
    }

    #[inline(never)]
    fn call_case(&self, function: Function, first: Datum) -> Result<Datum, Error> {
        match first {
            ref text if let Some(text) = text.text() => {
                let cased = self.cased(text, function == Function::ToUpper)?;
                self.limits.text(cased)
            }
            other => Err(invalid_value(function, &other)),
        }
    }

    #[inline(never)]
    fn call_trim(
        &self,
        function: Function,
        first: Datum,
        second: Option<Datum>,
    ) -> Result<Datum, Error> {
        let text = string_argument(function, first)?;
        let characters = match second {
            None => None,
            Some(Datum::Null) => return Ok(Datum::Null),
            Some(other) => match other.into_text() {
                Ok(characters) => Some(characters),
                Err(other) => return Err(invalid_value(function, &other)),
            },
        };
        let strip = |c: char| match &characters {
            Some(characters) => characters.contains(c),
            None => c.is_whitespace(),
        };
        let (start, end) = self.trimmed(
            &text,
            function != Function::RTrim,
            function != Function::LTrim,
            strip,
        )?;
        self.part(text, start, end)
    }

    #[inline(never)]
    fn call_substring(
        &self,
        function: Function,
        first: Datum,
        second: Option<Datum>,
        third: Option<Datum>,
    ) -> Result<Datum, Error> {
        let text = string_argument(function, first)?;
        let Some(start) = integer_argument(function, second)? else {
            return Ok(Datum::Null);
        };
        let length = match third {
            None => None,
            Some(length) => match integer_argument(function, Some(length))? {
                Some(length) => Some(length),
                None => return Ok(Datum::Null),
            },
        };
        let start = self.char_offset(&text, non_negative(start)?)?;
        let end = match length {
            Some(length) => start + self.char_offset(&text[start..], non_negative(length)?)?,
            None => text.len(),
        };
        self.part(text, start, end)
    }

    #[inline(never)]
    fn call_side(
        &self,
        function: Function,
        first: Datum,
        second: Option<Datum>,
    ) -> Result<Datum, Error> {
        let text = string_argument(function, first)?;
        let Some(count) = integer_argument(function, second)? else {
            return Ok(Datum::Null);
        };
        let count = non_negative(count)?;
        let (start, end) = if function == Function::Left {
            (0, self.char_offset(&text, count)?)
        } else {
            let skipped = self.char_count(&text)?.saturating_sub(count);
            (self.char_offset(&text, skipped)?, text.len())
        };
        self.part(text, start, end)
    }

    #[inline(never)]
    fn call_replace(
        &self,
        function: Function,
        first: Datum,
        second: Option<Datum>,
        third: Option<Datum>,
    ) -> Result<Datum, Error> {
        let text = string_argument(function, first)?;
        let (Some(Some(from)), Some(Some(to))) = (
            second.as_ref().map(Datum::text),
            third.as_ref().map(Datum::text),
        ) else {
            return match (second, third) {
                (Some(Datum::Null), _) | (_, Some(Datum::Null)) | (None, _) => Ok(Datum::Null),
                (Some(from), Some(other)) if from.text().is_some() => {
                    Err(invalid_value(function, &other))
                }
                (Some(other), _) => Err(invalid_value(function, &other)),
            };
        };
        if to.len() > from.len() {
            let matches = if from.is_empty() {
                self.char_count(&text)?.saturating_add(1)
            } else {
                self.occurrences(&text, from)?
            };
            self.limits.check_bytes(
                text.len()
                    .saturating_add(matches.saturating_mul(to.len() - from.len())),
            )?;
        }
        self.replaced(&text, from, to).map(Datum::string)
    }

    #[inline(never)]
    fn call_split(
        &self,
        function: Function,
        first: Datum,
        second: Option<Datum>,
    ) -> Result<Datum, Error> {
        let text = string_argument(function, first)?;
        self.limits.check_bytes(text.len())?;
        let most = self.limits.items.saturating_add(1);
        let mut parts = Vec::new();
        match second {
            Some(delimiter) if delimiter.text() == Some("") => self.pour(
                &mut parts,
                text.chars()
                    .map(|char| Datum::String(char.to_string()))
                    .take(most),
            )?,
            Some(ref delimiter) if let Some(delimiter) = delimiter.text() => self.pour(
                &mut parts,
                text.split(delimiter)
                    .map(|part| Datum::from(StringValue::from(part)))
                    .take(most),
            )?,
            Some(Datum::Null) | None => return Ok(Datum::Null),
            Some(other) => return Err(invalid_value(function, &other)),
        }
        self.limits.check_items(parts.len())?;
        Ok(Datum::list(parts))
    }
}

fn float_argument(function: Function, value: &Datum) -> Result<f64, Error> {
    match value {
        Datum::Integer(value) => Ok(*value as f64),
        Datum::Float(value) => Ok(*value),
        other => Err(invalid_value(function, other)),
    }
}

/// `text` in the Unicode normalization form `form`.
pub(crate) fn normalized(text: &str, form: NormalForm) -> String {
    match form {
        NormalForm::Nfc => text.nfc().collect(),
        NormalForm::Nfd => text.nfd().collect(),
        NormalForm::Nfkc => text.nfkc().collect(),
        NormalForm::Nfkd => text.nfkd().collect(),
    }
}

fn string_argument(function: Function, value: Datum) -> Result<StringValue, Error> {
    value
        .into_text()
        .map_err(|other| invalid_value(function, &other))
}

fn integer_argument(function: Function, value: Option<Datum>) -> Result<Option<i64>, Error> {
    match value {
        Some(Datum::Integer(value)) => Ok(Some(value)),
        Some(Datum::Null) | None => Ok(None),
        Some(other) => Err(invalid_value(function, &other)),
    }
}

fn non_negative(value: i64) -> Result<usize, Error> {
    usize::try_from(value).map_err(|_| {
        Error::new(
            ErrorKind::NumberOutOfRange,
            "a length or position cannot be negative",
        )
    })
}

fn round_half_up(value: f64) -> f64 {
    let rounded = value.round();
    if value < 0.0 && rounded - value == -0.5 {
        rounded + 1.0
    } else {
        rounded
    }
}

fn admit_arguments(function: Function, args: &[Datum]) -> Result<(), Error> {
    for (index, value) in args.iter().enumerate() {
        if let Some(shape) = Shape::of(value)
            && !admits(function.parameter(index), shape)
        {
            let error = invalid_value(function, value);
            return Err(match function.argument_error() {
                Some(kind) => error.with_kind(kind),
                None => error,
            });
        }
    }
    Ok(())
}

/// The integers `range()` gives for `args`, one at a time, or `None` when it gives null. It
/// fails exactly where `range()` does.
pub(crate) fn range_items(args: Vec<Datum>, limits: Limits) -> Result<Option<RangeItems>, Error> {
    admit_arguments(Function::Range, &args)?;
    let mut args = args.into_iter();
    let start = args.next().unwrap_or(Datum::Null);
    if start.is_null() {
        return Ok(None);
    }
    range_span(start, args.next(), args.next(), limits)
}

fn range_span(
    start: Datum,
    end: Option<Datum>,
    step: Option<Datum>,
    limits: Limits,
) -> Result<Option<RangeItems>, Error> {
    let integer = |value: Option<Datum>| match value {
        Some(Datum::Integer(value)) => Ok(Some(value)),
        Some(Datum::Null) => Ok(None),
        Some(other) => Err(invalid_value(Function::Range, &other)),
        None => Ok(Some(1)),
    };
    let start = match start {
        Datum::Integer(value) => value,
        other => return Err(invalid_value(Function::Range, &other)),
    };
    let (Some(end), Some(step)) = (integer(end)?, integer(step)?) else {
        return Ok(None);
    };
    if step == 0 {
        return Err(Error::new(
            ErrorKind::NumberOutOfRange,
            "range() needs a step other than zero",
        ));
    }
    let distance = if step > 0 {
        i128::from(end) - i128::from(start)
    } else {
        i128::from(start) - i128::from(end)
    };
    let length = if distance < 0 {
        0
    } else {
        distance / i128::from(step).abs() + 1
    };
    if length > i128::try_from(limits.items).unwrap_or(i128::MAX) {
        return Err(Error::new(
            ErrorKind::NumberOutOfRange,
            format!("range() would build more than {} elements", limits.items),
        ));
    }
    Ok(Some(RangeItems {
        next: i128::from(start),
        step: i128::from(step),
        left: length,
    }))
}

/// The integers of `range()`, from `next` on by `step`, `left` of them, ending early at the
/// first one past the integer range.
pub(crate) struct RangeItems {
    next: i128,
    step: i128,
    left: i128,
}

impl Iterator for RangeItems {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        if self.left <= 0 {
            return None;
        }
        self.left -= 1;
        let item = i64::try_from(self.next).ok();
        if item.is_none() {
            self.left = 0;
        }
        self.next += self.step;
        item
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, usize::try_from(self.left).ok())
    }
}

fn to_integer(value: Datum) -> Result<Datum, Error> {
    match value {
        Datum::Integer(value) => Ok(Datum::Integer(value)),
        Datum::Float(value) => Ok(float_to_integer(value)),
        Datum::Boolean(value) => Ok(Datum::Integer(i64::from(value))),
        ref text if let Some(text) = text.text() => Ok(match number_in(text) {
            Datum::Float(value) => whole_part(text).unwrap_or_else(|| float_to_integer(value)),
            other => other,
        }),
        other => Err(invalid_value(Function::ToInteger, &other)),
    }
}

fn whole_part(text: &str) -> Option<Datum> {
    let text = text.trim();
    if text.contains(['e', 'E']) {
        return None;
    }
    let whole = text.split_once('.').map_or(text, |(whole, _)| whole);
    if whole.trim_start_matches(['+', '-']).is_empty() {
        return Some(Datum::Integer(0));
    }
    Some(whole.parse::<i64>().map_or(Datum::Null, Datum::Integer))
}

fn float_to_integer(value: f64) -> Datum {
    let truncated = value.trunc();
    if truncated.is_finite()
        && (-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&truncated)
    {
        Datum::Integer(truncated as i64)
    } else {
        Datum::Null
    }
}

fn to_float(value: Datum) -> Result<Datum, Error> {
    match value {
        Datum::Integer(value) => Ok(Datum::Float(value as f64)),
        Datum::Float(value) => Ok(Datum::Float(value)),
        ref text if let Some(text) = text.text() => Ok(match number_in(text) {
            Datum::Integer(value) => Datum::Float(value as f64),
            other => other,
        }),
        other => Err(invalid_value(Function::ToFloat, &other)),
    }
}

fn number_in(text: &str) -> Datum {
    let text = text.trim();
    if !is_decimal_number(text.strip_prefix(['+', '-']).unwrap_or(text)) {
        return Datum::Null;
    }
    if let Ok(value) = text.parse::<i64>() {
        return Datum::Integer(value);
    }
    match text.parse::<f64>() {
        Ok(value) if value.is_finite() => Datum::Float(value),
        _ => Datum::Null,
    }
}

fn is_decimal_number(unsigned: &str) -> bool {
    let digits = |part: &str| part.bytes().all(|byte| byte.is_ascii_digit());
    let (mantissa, exponent) = match unsigned.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, Some(exponent)),
        None => (unsigned, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let fraction_is_digits = fraction.is_none_or(|part| !part.is_empty() && digits(part));
    let exponent_is_digits = exponent.is_none_or(|part| {
        let part = part.strip_prefix(['+', '-']).unwrap_or(part);
        !part.is_empty() && digits(part)
    });
    digits(whole)
        && fraction_is_digits
        && exponent_is_digits
        && (!whole.is_empty() || fraction.is_some())
}

fn to_string(value: Datum) -> Result<Datum, Error> {
    match value {
        text @ (Datum::String(_) | Datum::LongString(_)) => Ok(text),
        Datum::Integer(value) => Ok(Datum::String(value.to_string())),
        Datum::Float(value) => Ok(Datum::string(float_text(value))),
        Datum::Boolean(value) => Ok(Datum::String(value.to_string())),
        Datum::Temporal(value) => Ok(Datum::string(value.to_string())),
        Datum::Point(value) => Ok(Datum::string(value.to_string())),
        Datum::Uuid(value) => Ok(Datum::string(value.to_string())),
        other => Err(invalid_value(Function::ToString, &other)),
    }
}

fn to_boolean(value: Datum) -> Result<Datum, Error> {
    match value {
        Datum::Boolean(value) => Ok(Datum::Boolean(value)),
        Datum::Integer(value) => Ok(Datum::Boolean(value != 0)),
        ref text if let Some(text) = text.text() => {
            Ok(match text.trim().to_ascii_lowercase().as_str() {
                "true" => Datum::Boolean(true),
                "false" => Datum::Boolean(false),
                _ => Datum::Null,
            })
        }
        other => Err(invalid_value(Function::ToBoolean, &other)),
    }
}
