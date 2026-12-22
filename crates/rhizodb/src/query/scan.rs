use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::mem::size_of;
use std::mem::size_of_val;

use memchr::memmem;

use crate::error::Error;
use crate::gql::ast::BinaryOp;
use crate::gql::ast::ComparisonOp;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::SortDirection;
use crate::graph::Cell;
use crate::graph::Label;
use crate::graph::NodeId;
use crate::graph::PropertyKey;
use crate::graph::Quick;
use crate::graph::ScanGroup;
use crate::graph::Target;
use crate::graph::Text;
use crate::graph::Token;
use crate::storage::ReadTransaction;

use super::aggregate::Groups;
use super::aggregate::Part;
use super::budget::Tally;
use super::budget::row_bytes;
use super::compare::equals;
use super::compare::sort_order;
use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::datum::heap_bytes;
use super::datum::owned;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::keys::KeySet;
use super::keys::Probe;
use super::matcher::HopRead;
use super::operators::and;
use super::operators::binary;
use super::operators::comparison;
use super::operators::or;
use super::packed::Packed;
use super::packed::sift_down;
use super::packed::sift_up;
use super::parallel::MorselNodes;
use super::plan::Aggregate;
use super::plan::Expr;
use super::plan::Items;
use super::plan::MatchClause;
use super::plan::PatternPart;
use super::plan::Projection;
use super::plan::SeekElement;
use super::plan::SeekKey;
use super::plan::Slot;
use super::plan::Step;
use super::rows::Rows;
use super::seek::fixed;
use super::stop::Stop;
use super::stream::Sure;

const SCAN_STEPS: usize = 256;

fn steps<N>(chunk: &[N]) -> u32 {
    u32::try_from(chunk.len()).unwrap_or(u32::MAX)
}

/// `MATCH (n)` or `MATCH (n:Label)` with no other pattern element: every live node, or every
/// live node with the label, in ascending ID order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NodeScan<'q> {
    slot: Slot,
    label: Option<&'q str>,
    part: &'q PatternPart,
}

impl<'q> NodeScan<'q> {
    pub(crate) fn of(found: &'q MatchClause) -> Option<Self> {
        Self::start(found).filter(|scan| scan.part.steps.is_empty())
    }

    fn start(found: &'q MatchClause) -> Option<Self> {
        if found.optional || row_at_a_time() {
            return None;
        }
        let [part] = found.patterns.as_slice() else {
            return None;
        };
        let start = &part.start;
        if part.path.is_some()
            || start.bound
            || !matches!(start.properties, None | Some(Expr::Map(_)))
        {
            return None;
        }
        let label = match &start.labels {
            None => None,
            Some(LabelExpr::Name(name)) => Some(name.0.as_str()),
            Some(_) => return None,
        };
        Some(Self {
            slot: start.slot,
            label,
            part,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct HopScan<'q> {
    scan: NodeScan<'q>,
    step: &'q Step,
}

impl<'q> HopScan<'q> {
    fn of(found: &'q MatchClause) -> Option<Self> {
        let scan = NodeScan::start(found)?;
        let [step] = scan.part.steps.as_slice() else {
            return None;
        };
        let relationship = &step.relationship;
        if relationship.bound
            || relationship.length.is_some()
            || relationship.properties.is_some()
            || step.node.bound
            || step.node.properties.is_some()
        {
            return None;
        }
        Some(Self { scan, step })
    }
}

enum HopValue<'q> {
    Scanned(Value),
    Row(&'q Expr),
}

#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_usize(&mut self, value: usize) {
        self.write_u64(value as u64);
    }
}

type ById<K, V> = HashMap<K, V, BuildHasherDefault<IdHasher>>;

#[cfg(not(test))]
pub(crate) fn row_at_a_time() -> bool {
    false
}

#[cfg(test)]
pub(crate) use tests::on_row_path;
#[cfg(test)]
pub(crate) use tests::row_at_a_time;

#[derive(Clone, Debug)]
enum Value {
    Column(usize),
    Node,
    Fixed(Datum),
    Row(Slot),
    /// An arithmetic or concatenating operator, evaluated on each node as the row path would.
    Operation(Box<Operation>),
    /// Arithmetic or concatenating operators of one precedence, applied from the left.
    Chain(Box<Chain>),
}

#[derive(Clone, Debug)]
struct Chain {
    first: Value,
    rest: Vec<(BinaryOp, Value)>,
    limits: Limits,
}

#[derive(Clone, Debug)]
struct Operation {
    op: BinaryOp,
    lhs: Value,
    rhs: Value,
    limits: Limits,
}

#[derive(Clone, Debug)]
enum Pred {
    Fixed(Option<bool>),
    Against {
        column: usize,
        op: ComparisonOp,
        fixed: Datum,
        mirrored: bool,
    },
    Compare(Value, Vec<(ComparisonOp, Value)>),
    IsNull(Value, bool),
    Text(BinaryOp, Value, Value),
    /// `CONTAINS` of a fixed string, with its searcher built once.
    Contains(Value, Box<memmem::Finder<'static>>),
    In(Value, Option<Vec<Datum>>),
    Not(Box<Pred>),
    Logic(BinaryOp, Box<Pred>, Box<Pred>),
    /// The second only where the first holds, as a pattern's property map is tested before the
    /// filter, which is not evaluated on a node the map rejects.
    Then(Box<Pred>, Box<Pred>),
}

struct Compiler<'e, 'a, T: ReadTransaction> {
    env: &'e Env<'a, T>,
    slot: Slot,
    tokens: Vec<Option<Token<PropertyKey>>>,
    names: Vec<String>,
    aliases: Vec<(Slot, Value)>,
    forbidden: Vec<Slot>,
    allows_operations: bool,
}

impl<'e, 'a, T: ReadTransaction> Compiler<'e, 'a, T> {
    fn new(env: &'e Env<'a, T>, slot: Slot) -> Self {
        Self {
            env,
            slot,
            tokens: Vec::new(),
            names: Vec::new(),
            aliases: Vec::new(),
            forbidden: Vec::new(),
            allows_operations: true,
        }
    }

    fn column(&mut self, key: &str) -> Result<usize, Error> {
        if let Some(index) = self.names.iter().position(|name| name == key) {
            return Ok(index);
        }
        self.tokens.push(self.env.property_key(key)?);
        self.names.push(key.to_owned());
        Ok(self.names.len() - 1)
    }

    fn value(&mut self, expr: &Expr) -> Result<Option<Value>, Error> {
        Ok(Some(match expr {
            Expr::Constant(value) => Value::Fixed(value.clone()),
            Expr::Parameter(index) => Value::Fixed(
                self.env
                    .parameters
                    .get(*index)
                    .cloned()
                    .unwrap_or(Datum::Null),
            ),
            Expr::Slot(slot) => {
                if let Some((_, value)) = self.aliases.iter().find(|(held, _)| held == slot) {
                    value.clone()
                } else if *slot == self.slot {
                    Value::Node
                } else if self.forbidden.contains(slot) {
                    return Ok(None);
                } else {
                    Value::Row(*slot)
                }
            }
            Expr::Property(base, key) => match base.as_ref() {
                Expr::Slot(slot) if *slot == self.slot && !self.aliased(*slot) => {
                    Value::Column(self.column(key)?)
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }))
    }

    fn operand(&mut self, expr: &Expr) -> Result<Option<Value>, Error> {
        if let Expr::Chain(first, rest) = expr {
            return self.chain(first, rest);
        }
        let Expr::Binary(
            op @ (BinaryOp::Add
            | BinaryOp::Subtract
            | BinaryOp::Multiply
            | BinaryOp::Divide
            | BinaryOp::Modulo
            | BinaryOp::Power
            | BinaryOp::Concat),
            lhs,
            rhs,
        ) = expr
        else {
            return self.value(expr);
        };
        if !self.allows_operations {
            return Ok(None);
        }
        let (Some(lhs), Some(rhs)) = (self.operand(lhs)?, self.operand(rhs)?) else {
            return Ok(None);
        };
        Ok(Some(Value::Operation(Box::new(Operation {
            op: *op,
            lhs,
            rhs,
            limits: self.env.limits,
        }))))
    }

    fn chain(&mut self, first: &Expr, rest: &[(BinaryOp, Expr)]) -> Result<Option<Value>, Error> {
        if !self.allows_operations {
            return Ok(None);
        }
        let Some(first) = self.operand(first)? else {
            return Ok(None);
        };
        let mut operands = Vec::with_capacity(rest.len());
        for (op, rhs) in rest {
            let Some(rhs) = self.operand(rhs)? else {
                return Ok(None);
            };
            operands.push((*op, rhs));
        }
        Ok(Some(Value::Chain(Box::new(Chain {
            first,
            rest: operands,
            limits: self.env.limits,
        }))))
    }

    fn hop_value<'q>(&mut self, expr: &'q Expr) -> Result<HopValue<'q>, Error> {
        Ok(match self.value(expr)? {
            Some(value) => HopValue::Scanned(value),
            None => HopValue::Row(expr),
        })
    }

    fn aliased(&self, slot: Slot) -> bool {
        self.aliases.iter().any(|(held, _)| *held == slot)
    }

    fn values<'x>(
        &mut self,
        exprs: impl IntoIterator<Item = &'x Expr>,
    ) -> Result<Option<Vec<Value>>, Error> {
        let mut values = Vec::new();
        for expr in exprs {
            let Some(value) = self.value(expr)? else {
                return Ok(None);
            };
            values.push(value);
        }
        Ok(Some(values))
    }

    #[inline(never)]
    fn comparison(
        &mut self,
        first: &Expr,
        rest: &[(ComparisonOp, Expr)],
    ) -> Result<Option<Pred>, Error> {
        let Some(first) = self.operand(first)? else {
            return Ok(None);
        };
        if let [(op, operand)] = rest {
            let Some(operand) = self.operand(operand)? else {
                return Ok(None);
            };
            return Ok(Some(match (first, operand) {
                (Value::Column(column), Value::Fixed(fixed)) => Pred::Against {
                    column,
                    op: *op,
                    fixed,
                    mirrored: false,
                },
                (Value::Fixed(fixed), Value::Column(column)) => Pred::Against {
                    column,
                    op: *op,
                    fixed,
                    mirrored: true,
                },
                (first, operand) => Pred::Compare(first, vec![(*op, operand)]),
            }));
        }
        let mut operands = Vec::with_capacity(rest.len());
        for (op, operand) in rest {
            let Some(operand) = self.operand(operand)? else {
                return Ok(None);
            };
            operands.push((*op, operand));
        }
        Ok(Some(Pred::Compare(first, operands)))
    }

    fn pred(&mut self, expr: &Expr) -> Result<Option<Pred>, Error> {
        match expr {
            Expr::Not(operand) => not(self.pred(operand)),
            Expr::Binary(op @ (BinaryOp::And | BinaryOp::Or | BinaryOp::Xor), lhs, rhs) => {
                match self.pred(lhs) {
                    Ok(lhs) => logic(*op, lhs, self.pred(rhs)),
                    Err(error) => Err(error),
                }
            }
            _ => self.leaf_pred(expr),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn leaf_pred(&mut self, expr: &Expr) -> Result<Option<Pred>, Error> {
        Ok(Some(match expr {
            Expr::Constant(Datum::Boolean(value)) => Pred::Fixed(Some(*value)),
            Expr::Constant(Datum::Null) => Pred::Fixed(None),
            Expr::Comparison(first, rest) => return self.comparison(first, rest),
            Expr::IsNull { operand, negated } => match self.operand(operand)? {
                Some(operand) => Pred::IsNull(operand, *negated),
                None => return Ok(None),
            },
            Expr::Binary(
                op @ (BinaryOp::StartsWith | BinaryOp::EndsWith | BinaryOp::Contains),
                lhs,
                rhs,
            ) => {
                let (Some(lhs), Some(rhs)) = (self.operand(lhs)?, self.operand(rhs)?) else {
                    return Ok(None);
                };
                match (op, rhs) {
                    (BinaryOp::Contains, Value::Fixed(ref part))
                        if let Some(part) = part.text() =>
                    {
                        Pred::Contains(
                            lhs,
                            Box::new(memmem::Finder::new(part.as_bytes()).into_owned()),
                        )
                    }
                    (op, rhs) => Pred::Text(*op, lhs, rhs),
                }
            }
            Expr::Binary(BinaryOp::In, needle, list) => {
                let Some(needle) = self.operand(needle)? else {
                    return Ok(None);
                };
                match self.operand(list)? {
                    Some(Value::Fixed(Datum::List(items))) => Pred::In(needle, Some(owned(items))),
                    Some(Value::Fixed(Datum::Null)) => Pred::In(needle, None),
                    _ => return Ok(None),
                }
            }
            _ => return Ok(None),
        }))
    }
}

#[cfg_attr(debug_assertions, inline(never))]
fn not(operand: Result<Option<Pred>, Error>) -> Result<Option<Pred>, Error> {
    Ok(operand?.map(|operand| Pred::Not(Box::new(operand))))
}

#[cfg_attr(debug_assertions, inline(never))]
fn logic(
    op: BinaryOp,
    lhs: Option<Pred>,
    rhs: Result<Option<Pred>, Error>,
) -> Result<Option<Pred>, Error> {
    let (Some(lhs), Some(rhs)) = (lhs, rhs?) else {
        return Ok(None);
    };
    Ok(Some(Pred::Logic(op, Box::new(lhs), Box::new(rhs))))
}

#[cfg_attr(debug_assertions, inline(never))]
fn combine(
    op: BinaryOp,
    lhs: Option<bool>,
    rhs: Result<Option<bool>, Error>,
) -> Result<Option<bool>, Error> {
    let rhs = rhs?;
    Ok(match op {
        BinaryOp::And => and(lhs, rhs),
        BinaryOp::Or => or(lhs, rhs),
        _ => lhs.zip(rhs).map(|(a, b)| a != b),
    })
}

#[derive(Debug)]
enum Arg<'c> {
    Cell(Cell<'c>),
    Datum(Cow<'c, Datum>),
}

impl<'c> Arg<'c> {
    fn datum(&self) -> Result<Cow<'_, Datum>, Error> {
        Ok(match self {
            Arg::Cell(cell) => Cow::Owned(cell_datum(*cell)?),
            Arg::Datum(datum) => Cow::Borrowed(datum.as_ref()),
        })
    }

    fn probe(self) -> Result<Probe<'c>, Error> {
        Ok(match self {
            Arg::Cell(cell) => Probe::of_cell(cell)?,
            Arg::Datum(datum) => Probe::Value(datum),
        })
    }

    fn text(&self) -> Option<&[u8]> {
        match self {
            Arg::Cell(Cell::Str(text)) => Some(text.bytes()),
            Arg::Datum(datum) => datum.text().map(str::as_bytes),
            Arg::Cell(_) => None,
        }
    }

    fn is_null(&self) -> bool {
        match self {
            Arg::Cell(_) => false,
            Arg::Datum(datum) => datum.is_null(),
        }
    }
}

fn cell_datum(cell: Cell<'_>) -> Result<Datum, Error> {
    Ok(Datum::of_cell(cell)?)
}

fn text_comparison(
    op: ComparisonOp,
    text: Text<'_>,
    other: &Datum,
    mirrored: bool,
) -> Option<bool> {
    match op {
        ComparisonOp::Equal | ComparisonOp::NotEqual => {
            let equal = match other {
                Datum::Null => return None,
                other => other
                    .text()
                    .is_some_and(|other| text.bytes() == other.as_bytes()),
            };
            Some(equal == (op == ComparisonOp::Equal))
        }
        _ => {
            let other = other.text()?;
            let ordering = if mirrored {
                other.as_bytes().cmp(text.bytes())
            } else {
                text.bytes().cmp(other.as_bytes())
            };
            Some(ordered(op, ordering))
        }
    }
}

fn ordered(op: ComparisonOp, ordering: Ordering) -> bool {
    match op {
        ComparisonOp::Equal => ordering.is_eq(),
        ComparisonOp::NotEqual => ordering.is_ne(),
        ComparisonOp::Less => ordering.is_lt(),
        ComparisonOp::LessEqual => ordering.is_le(),
        ComparisonOp::Greater => ordering.is_gt(),
        ComparisonOp::GreaterEqual => ordering.is_ge(),
    }
}

fn int_order(op: ComparisonOp, stored: i64, fixed: i64, mirrored: bool) -> bool {
    ordered(
        op,
        if mirrored {
            fixed.cmp(&stored)
        } else {
            stored.cmp(&fixed)
        },
    )
}

fn compare_args(op: ComparisonOp, left: &Arg<'_>, right: &Arg<'_>) -> Result<Option<bool>, Error> {
    if let (Arg::Cell(Cell::Int(left)), Arg::Datum(right)) = (left, right)
        && let Datum::Integer(right) = right.as_ref()
    {
        return Ok(Some(ordered(op, left.cmp(right))));
    }
    if let (Arg::Datum(left), Arg::Cell(Cell::Int(right))) = (left, right)
        && let Datum::Integer(left) = left.as_ref()
    {
        return Ok(Some(ordered(op, left.cmp(right))));
    }
    Ok(match (left, right) {
        (Arg::Cell(Cell::Str(text)), Arg::Datum(other)) => text_comparison(op, *text, other, false),
        (Arg::Datum(other), Arg::Cell(Cell::Str(text))) => text_comparison(op, *text, other, true),
        _ => comparison(op, &*left.datum()?, &*right.datum()?),
    })
}

fn member(needle: &Arg<'_>, items: Option<&[Datum]>) -> Result<Option<bool>, Error> {
    let Some(items) = items else {
        return Ok(None);
    };
    let needle_datum;
    let text = match needle {
        Arg::Cell(Cell::Str(text)) => Some(*text),
        _ => None,
    };
    let datum = match text {
        Some(_) => None,
        None => {
            needle_datum = needle.datum()?;
            Some(needle_datum.as_ref())
        }
    };
    let mut unknown = false;
    for item in items {
        let equal = match (text, datum) {
            (Some(text), _) => text_comparison(ComparisonOp::Equal, text, item, false),
            (None, Some(datum)) => equals(datum, item),
            (None, None) => None,
        };
        match equal {
            Some(true) => return Ok(Some(true)),
            None => unknown = true,
            Some(false) => {}
        }
    }
    Ok(if unknown { None } else { Some(false) })
}

struct At<'g, 'r> {
    group: &'g ScanGroup<'g>,
    node: NodeId,
    row: &'r Row,
}

impl At<'_, '_> {
    fn arg<'v>(&'v self, value: &'v Value) -> Result<Arg<'v>, Error> {
        Ok(match value {
            Value::Column(column) => match self.group.cell(self.node, *column)? {
                Some(cell) => Arg::Cell(cell),
                None => Arg::Datum(Cow::Owned(Datum::Null)),
            },
            Value::Node => Arg::Datum(Cow::Owned(Datum::Node(self.node))),
            Value::Fixed(value) => Arg::Datum(Cow::Borrowed(value)),
            Value::Row(slot) => match self.row.get(*slot) {
                Some(value) => Arg::Datum(Cow::Borrowed(value)),
                None => Arg::Datum(Cow::Owned(Datum::Null)),
            },
            Value::Operation(operation) => Arg::Datum(Cow::Owned(self.operate(operation)?)),
            Value::Chain(chain) => Arg::Datum(Cow::Owned(self.chained(chain)?)),
        })
    }

    fn datum(&self, value: &Value) -> Result<Datum, Error> {
        let column = match value {
            Value::Column(column) => *column,
            Value::Node => return Ok(Datum::Node(self.node)),
            Value::Fixed(value) => return Ok(value.clone()),
            Value::Row(slot) => return Ok(self.row.get(*slot).cloned().unwrap_or(Datum::Null)),
            Value::Operation(operation) => return self.operate(operation),
            Value::Chain(chain) => return self.chained(chain),
        };
        match self.group.quick(self.node, column) {
            Quick::Absent => Ok(Datum::Null),
            Quick::Int(value) => Ok(Datum::Integer(value)),
            Quick::Unknown => match self.group.cell(self.node, column)? {
                Some(cell) => cell_datum(cell),
                None => Ok(Datum::Null),
            },
        }
    }

    #[inline(never)]
    fn operate(&self, operation: &Operation) -> Result<Datum, Error> {
        let lhs = self.datum(&operation.lhs)?;
        let rhs = self.datum(&operation.rhs)?;
        binary(operation.limits, operation.op, lhs, rhs)
    }

    #[inline(never)]
    fn chained(&self, chain: &Chain) -> Result<Datum, Error> {
        let Some(((last_op, last), init)) = chain.rest.split_last() else {
            return self.datum(&chain.first);
        };
        let mut lhs = self.datum(&chain.first)?;
        for (op, rhs) in init {
            let rhs = self.datum(rhs)?;
            lhs = binary(chain.limits, *op, lhs, rhs)?;
        }
        let rhs = self.datum(last)?;
        binary(chain.limits, *last_op, lhs, rhs)
    }

    #[inline]
    fn holds(&self, pred: &Pred) -> Result<Option<bool>, Error> {
        match self.quick(pred) {
            Some(result) => Ok(result),
            None => self.evaluate(pred),
        }
    }

    #[inline]
    fn quick(&self, pred: &Pred) -> Option<Option<bool>> {
        match pred {
            Pred::Against {
                column,
                op,
                fixed,
                mirrored,
            } => match (self.group.quick(self.node, *column), fixed) {
                (Quick::Int(value), Datum::Integer(fixed)) => {
                    Some(Some(int_order(*op, value, *fixed, *mirrored)))
                }
                (Quick::Absent, fixed) if *mirrored => Some(comparison(*op, fixed, &Datum::Null)),
                (Quick::Absent, fixed) => Some(comparison(*op, &Datum::Null, fixed)),
                _ => None,
            },
            Pred::IsNull(Value::Column(column), negated) => {
                match self.group.quick(self.node, *column) {
                    Quick::Absent => Some(Some(!*negated)),
                    Quick::Int(_) => Some(Some(*negated)),
                    Quick::Unknown => None,
                }
            }
            _ => None,
        }
    }

    #[inline(never)]
    fn evaluate(&self, pred: &Pred) -> Result<Option<bool>, Error> {
        match pred {
            Pred::Not(operand) => Ok(self.holds(operand)?.map(|value| !value)),
            Pred::Logic(op, lhs, rhs) => match self.holds(lhs) {
                Ok(lhs) => combine(*op, lhs, self.holds(rhs)),
                Err(error) => Err(error),
            },
            Pred::Then(first, second) => match self.holds(first) {
                Ok(Some(true)) => self.holds(second),
                Ok(_) => Ok(Some(false)),
                Err(error) => Err(error),
            },
            leaf => self.leaf(leaf),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn leaf(&self, pred: &Pred) -> Result<Option<bool>, Error> {
        Ok(match pred {
            Pred::Fixed(value) => *value,
            Pred::Against {
                column,
                op,
                fixed,
                mirrored,
            } => self.against(*column, *op, fixed, *mirrored)?,
            Pred::Compare(first, rest) => {
                let mut left = self.arg(first)?;
                let mut result = Some(true);
                for (op, operand) in rest {
                    let right = self.arg(operand)?;
                    result = and(result, compare_args(*op, &left, &right)?);
                    left = right;
                }
                result
            }
            Pred::IsNull(Value::Column(column), negated) => {
                Some(self.group.cell(self.node, *column)?.is_none() != *negated)
            }
            Pred::IsNull(operand, negated) => Some(self.arg(operand)?.is_null() != *negated),
            Pred::Text(op, lhs, rhs) => {
                let (lhs, rhs) = (self.arg(lhs)?, self.arg(rhs)?);
                match (lhs.text(), rhs.text()) {
                    (Some(text), Some(part)) => Some(match op {
                        BinaryOp::StartsWith => text.starts_with(part),
                        BinaryOp::EndsWith => text.ends_with(part),
                        _ => memmem::find(text, part).is_some(),
                    }),
                    _ => None,
                }
            }
            Pred::Contains(text, finder) => self
                .arg(text)?
                .text()
                .map(|text| finder.find(text).is_some()),
            Pred::In(needle, items) => member(&self.arg(needle)?, items.as_deref())?,
            Pred::Not(_) | Pred::Logic(..) | Pred::Then(..) => self.evaluate(pred)?,
        })
    }

    #[inline(never)]
    fn against(
        &self,
        column: usize,
        op: ComparisonOp,
        fixed: &Datum,
        mirrored: bool,
    ) -> Result<Option<bool>, Error> {
        Ok(match (self.group.cell(self.node, column)?, fixed) {
            (Some(Cell::Int(value)), Datum::Integer(fixed)) => {
                Some(int_order(op, value, *fixed, mirrored))
            }
            (cell, fixed) => {
                let stored = match cell {
                    Some(cell) => Arg::Cell(cell),
                    None => Arg::Datum(Cow::Owned(Datum::Null)),
                };
                let fixed = Arg::Datum(Cow::Borrowed(fixed));
                if mirrored {
                    compare_args(op, &fixed, &stored)?
                } else {
                    compare_args(op, &stored, &fixed)?
                }
            }
        })
    }

    fn keeps(&self, filter: Option<&Pred>) -> Result<bool, Error> {
        match filter {
            Some(filter) => Ok(self.holds(filter)? == Some(true)),
            None => Ok(true),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Ranked {
    position: usize,
    node: NodeId,
    input: usize,
    row: usize,
}

fn rank_keys(a: (&[Datum], usize), b: (&[Datum], usize), directions: &[SortDirection]) -> Ordering {
    for ((x, y), direction) in a.0.iter().zip(b.0).zip(directions) {
        let ordering = sort_order(*direction, x, y);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    a.1.cmp(&b.1)
}

struct Chosen<'d> {
    directions: &'d [SortDirection],
    rows: Packed,
    items: bool,
    ranks: Vec<Ranked>,
    top: Option<usize>,
    floor: Option<Vec<Datum>>,
}

impl<'d> Chosen<'d> {
    fn new(
        kept: Option<usize>,
        directions: &'d [SortDirection],
        items: bool,
        floor: Option<Vec<Datum>>,
    ) -> Self {
        Self {
            directions,
            rows: Packed::default(),
            items,
            ranks: Vec::new(),
            top: kept.filter(|_| !directions.is_empty()),
            floor,
        }
    }

    fn offer(
        &mut self,
        keys: &mut Vec<Datum>,
        (position, node, input): (usize, NodeId, usize),
        items: Option<Vec<Datum>>,
    ) {
        let directions = self.directions;
        let width = directions.len();
        let rank = |rows: &Packed, a: Ranked, b: Ranked| {
            rank_keys(
                (&rows.row(a.row)[..width], a.position),
                (&rows.row(b.row)[..width], b.position),
                directions,
            )
        };
        match self.top {
            Some(top) if self.ranks.len() >= top => {
                if let Some(&worst) = self.ranks.first()
                    && rank_keys(
                        (keys, position),
                        (&self.rows.row(worst.row)[..width], worst.position),
                        directions,
                    ) == Ordering::Less
                {
                    self.rows
                        .replace(worst.row, keys.drain(..).chain(items.into_iter().flatten()));
                    self.ranks[0] = Ranked {
                        position,
                        node,
                        input,
                        row: worst.row,
                    };
                    let rows = &self.rows;
                    sift_down(&mut self.ranks, |a, b| rank(rows, a, b));
                }
            }
            top => {
                let row = self
                    .rows
                    .push(keys.drain(..).chain(items.into_iter().flatten()));
                self.ranks.push(Ranked {
                    position,
                    node,
                    input,
                    row,
                });
                if top.is_some() {
                    let rows = &self.rows;
                    sift_up(&mut self.ranks, |a, b| rank(rows, a, b));
                }
            }
        }
        keys.clear();
    }

    fn grows(&self) -> bool {
        self.top.is_none_or(|top| self.ranks.len() < top)
    }

    fn worst(&self) -> Option<&[Datum]> {
        let top = self.top?;
        if self.ranks.len() >= top {
            let worst = self.ranks.first()?;
            Some(&self.rows.row(worst.row)[..self.directions.len()])
        } else {
            self.floor.as_deref()
        }
    }

    fn len(&self) -> usize {
        self.ranks.len()
    }

    fn sorted(
        self,
        ordered: bool,
        stop: &Stop,
        left: &std::cell::Cell<u32>,
    ) -> Result<(Vec<Ranked>, Packed), Error> {
        let mut ranks = self.ranks;
        if ordered {
            let width = self.directions.len();
            let rows = &self.rows;
            stop.sort_by(
                left,
                &mut ranks,
                #[inline(always)]
                |a, b| {
                    rank_keys(
                        (&rows.row(a.row)[..width], a.position),
                        (&rows.row(b.row)[..width], b.position),
                        self.directions,
                    )
                },
            )?;
        }
        Ok((ranks, self.rows))
    }
}

impl<'a, T: ReadTransaction> Env<'a, T> {
    pub(crate) fn seek_possible(&self, part: &PatternPart) -> Result<bool, Error> {
        for seek in &part.seeks {
            let SeekKey::Property(key) = &seek.key else {
                return Ok(true);
            };
            if seek.element != SeekElement::Start {
                return Ok(true);
            }
            let Some(label) = self.start_label(&part.start, None) else {
                continue;
            };
            let Some(label) = self.label_token(&label)? else {
                continue;
            };
            let Some(property) = self.property_key(key)? else {
                continue;
            };
            if self
                .property_index(Target::Label(label), property)?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The node scan that answers `found`, unless the clause has another form or an index or ID
    /// lookup may serve its pattern.
    pub(crate) fn node_scan<'q>(
        &self,
        found: &'q MatchClause,
    ) -> Result<Option<NodeScan<'q>>, Error> {
        match NodeScan::of(found) {
            Some(scan) if !self.seek_possible(scan.part)? => Ok(Some(scan)),
            _ => Ok(None),
        }
    }

    fn scanned_ids(&self, scan: &NodeScan<'_>) -> Result<Vec<NodeId>, Error> {
        Ok(match scan.label {
            Some(label) => match self.label_token(label)? {
                Some(token) => self.tx.node_ids_with_label(token)?,
                None => Vec::new(),
            },
            None => self.tx.node_ids()?,
        })
    }

    fn scan(
        &self,
        scan: &NodeScan<'_>,
        rows: &[Row],
        tokens: &[Option<Token<PropertyKey>>],
        filter: Option<&Pred>,
        visit: &mut dyn FnMut(&At<'_, '_>, usize) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let mut scanned = self.scanned(scan, Input::Many(rows), Cow::Borrowed(tokens))?;
        while let Some(chunk) = scanned.advance(self)? {
            for node in chunk.nodes {
                let at = At {
                    group: chunk.group,
                    node: *node,
                    row: chunk.row,
                };
                if at.keeps(filter)? {
                    #[cfg(test)]
                    super::stream::produced();
                    if !visit(&at, chunk.input)? {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn scanned<'q>(
        &self,
        scan: &NodeScan<'q>,
        rows: Input<'q>,
        tokens: Cow<'q, [Option<Token<PropertyKey>>]>,
    ) -> Result<Scanned<'q, 'a>, Error> {
        #[cfg(test)]
        tests::scanned();
        let mut scanned = Scanned {
            tokens,
            rows,
            source: Source::Done,
            chunk: 0..0,
        };
        if scanned.rows.rows().is_empty() {
            return Ok(scanned);
        }
        let morsel = self.morsel_of(scan.part);
        scanned.source = match (scanned.rows.rows(), morsel) {
            ([row], None)
                if matches!(scanned.rows, Input::Many(_))
                    && let Some(lookup) = self.join(scan.part)?
                    && let Some(ids) = self.joined_nodes(scan.part, &lookup, row, usize::MAX) =>
            {
                Source::listed(Ids::Listed(ids), None)
            }
            ([_], None) => match scan.label {
                Some(label) => match self.label_token(label)? {
                    Some(token) => Source::groups(Some(token)),
                    None => Source::Done,
                },
                None => Source::groups(None),
            },
            (_, Some(ids)) => Source::listed(Ids::Morsel(ids), None),
            (_, None) => Source::listed(Ids::Listed(self.scanned_ids(scan)?), Some(scan.part)),
        };
        Ok(scanned)
    }

    fn scan_filter(
        &self,
        compiler: &mut Compiler<'_, '_, T>,
        scan: &NodeScan<'_>,
        found: &MatchClause,
    ) -> Result<Option<Option<Pred>>, Error> {
        let mut conjuncts = Vec::new();
        if let Some(Expr::Map(entries)) = &scan.part.start.properties {
            for (at, (key, value)) in entries.iter().enumerate() {
                let Some(value) = compiler.value(value)? else {
                    return Ok(None);
                };
                if entries[at + 1..].iter().any(|(other, _)| other == key) {
                    continue;
                }
                let column = Value::Column(compiler.column(key)?);
                conjuncts.push(Pred::Compare(column, vec![(ComparisonOp::Equal, value)]));
            }
        }
        let map = conjunction(conjuncts);
        let Some(filter) = &found.filter else {
            return Ok(Some(map));
        };
        let Some(filter) = compiler.pred(filter)? else {
            return Ok(None);
        };
        Ok(Some(Some(match map {
            Some(map) => Pred::Then(Box::new(map), Box::new(filter)),
            None => filter,
        })))
    }

    /// The rows of `MATCH` from each of `rows` that `plan` scans for, reading only the columns
    /// its filter tests. Each row counts toward what the query may hold as it is kept, by a
    /// [`Tally`]. The rows of one chunk copy one row and differ in the node alone, which holds
    /// nothing beyond its slot, so they count for the same bytes, and only the first of them is
    /// walked.
    pub(crate) fn scan_match(&self, plan: ScanPlan<'_>, rows: &[Row]) -> Result<Rows, Error> {
        let mut scanned = self.scan_rows(plan, Input::Many(rows))?;
        let mut out = Rows::new();
        let mut bytes = 0;
        let mut tally = Tally::default();
        while let Some(row) = scanned.next(self)? {
            if std::mem::take(&mut scanned.moved) {
                bytes = row_bytes(&row, Holder::Row);
            }
            tally.keep(self, bytes)?;
            out.push(row);
        }
        tally.count(self)?;
        Ok(out)
    }

    /// What a scan for the rows of [`Env::scan_match`] reads and tests. `None` when the filter
    /// has another form.
    pub(crate) fn scan_plan<'q>(
        &self,
        scan: NodeScan<'q>,
        found: &MatchClause,
    ) -> Result<Option<ScanPlan<'q>>, Error> {
        let mut compiler = Compiler::new(self, scan.slot);
        let Some(filter) = self.scan_filter(&mut compiler, &scan, found)? else {
            return Ok(None);
        };
        Ok(Some(ScanPlan {
            scan,
            tokens: compiler.tokens,
            filter,
        }))
    }

    /// The rows of [`Env::scan_match`] from `rows` that `plan` scans for, read one at a time.
    pub(crate) fn scan_rows<'q>(
        &self,
        plan: ScanPlan<'q>,
        rows: Input<'q>,
    ) -> Result<ScanRows<'q, 'a>, Error> {
        let ScanPlan {
            scan,
            tokens,
            filter,
        } = plan;
        let scanned = self.scanned(&scan, rows, Cow::Owned(tokens))?;
        Ok(ScanRows {
            slot: scan.slot,
            filter,
            scanned,
            at: 0,
            moved: true,
        })
    }

    /// How `MATCH` over `scan` feeds straight into the plain projection after it, reading only
    /// the columns it needs from each node and building a row only for each node it keeps.
    /// `None` when the filter or the projection has another form.
    pub(crate) fn plain_scan<'q>(
        &self,
        scan: NodeScan<'q>,
        found: &'q MatchClause,
        projection: &'q Projection,
    ) -> Result<Option<PlainScan<'q>>, Error> {
        let mut compiler = Compiler::new(self, scan.slot);
        let Some(filter) = self.scan_filter(&mut compiler, &scan, found)? else {
            return Ok(None);
        };
        let Items::Plain(items) = &projection.items else {
            return Ok(None);
        };
        compiler.forbidden = items.iter().map(|(_, slot)| *slot).collect();
        let Some(item_values) = compiler.values(items.iter().map(|(expr, _)| expr))? else {
            return Ok(None);
        };
        compiler.forbidden.clear();
        compiler.aliases = items
            .iter()
            .map(|(_, slot)| *slot)
            .zip(item_values.iter().cloned())
            .collect();
        let Some(sort_values) =
            compiler.values(projection.order_by.iter().map(|(expr, _)| expr))?
        else {
            return Ok(None);
        };
        let outputs = if projection.distinct {
            let slots: Vec<Expr> = projection
                .outputs
                .iter()
                .map(|slot| Expr::Slot(*slot))
                .collect();
            match compiler.values(&slots)? {
                Some(outputs) => Some(outputs),
                None => return Ok(None),
            }
        } else {
            None
        };
        Ok(Some(PlainScan {
            scan,
            found,
            projection,
            items,
            tokens: compiler.tokens,
            filter,
            item_values,
            sort_values,
            outputs,
        }))
    }

    /// How a node scan answers `found` and the aggregating projection with `keys` and
    /// `aggregates` after it, reading only the columns they test, or `None` when the filter or the
    /// projection has another form.
    pub(crate) fn group_scan<'p, 'q>(
        &self,
        scan: NodeScan<'q>,
        found: &MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
    ) -> Result<Option<GroupScan<'p, 'q>>, Error> {
        let mut compiler = Compiler::new(self, scan.slot);
        let Some(filter) = self.scan_filter(&mut compiler, &scan, found)? else {
            return Ok(None);
        };
        let Some(key_values) = compiler.values(keys.iter().map(|(expr, _)| expr))? else {
            return Ok(None);
        };
        let mut arguments = Vec::with_capacity(aggregates.len());
        let mut extras = Vec::with_capacity(aggregates.len());
        for (aggregate, _) in aggregates {
            let argument = match &aggregate.argument {
                Some(argument) => match compiler.value(argument)? {
                    Some(value) => Some(value),
                    None => return Ok(None),
                },
                None => None,
            };
            let extra = match &aggregate.extra {
                Some(extra) => match compiler.value(extra)? {
                    Some(value) => Some(value),
                    None => return Ok(None),
                },
                None => None,
            };
            arguments.push(argument);
            extras.push(extra);
        }
        let counts_only = keys.is_empty()
            && aggregates
                .iter()
                .all(|(aggregate, _)| aggregate.counts_rows_binding(scan.slot));
        Ok(Some(GroupScan {
            scan,
            keys,
            aggregates,
            tokens: compiler.tokens,
            filter,
            key_values,
            arguments,
            extras,
            counts_only,
        }))
    }

    /// The groups that `plan` gathers over the scan from each of `rows`.
    pub(crate) fn scan_groups<'p>(
        &self,
        plan: GroupScan<'p, '_>,
        rows: &[Row],
    ) -> Result<Groups<'p>, Error> {
        let GroupScan {
            scan,
            keys,
            aggregates,
            tokens,
            filter,
            key_values,
            arguments,
            extras,
            counts_only,
        } = plan;
        let mut groups = self.groups(keys, aggregates);
        if counts_only {
            let mut count = 0usize;
            self.scan(&scan, rows, &tokens, filter.as_ref(), &mut |_, _| {
                count += 1;
                Ok(true)
            })?;
            groups.count_rows(count);
        } else {
            self.scan(&scan, rows, &tokens, filter.as_ref(), &mut |at, _| {
                groups.add_with(|part, _| {
                    let value = match part {
                        Part::Key(index) => key_values.get(index),
                        Part::Argument(index) => arguments.get(index).and_then(Option::as_ref),
                        Part::Extra(index) => extras.get(index).and_then(Option::as_ref),
                    };
                    match value {
                        Some(value) => at.datum(value),
                        None => Ok(Datum::Null),
                    }
                })?;
                let kept = groups.take_retained();
                if kept > 0 {
                    self.charge(kept)?;
                }
                Ok(true)
            })?;
        }
        Ok(groups)
    }

    /// `MATCH (a)-[r]->(b)`, one hop of fixed length with no property map on `r` or `b`, fed
    /// straight into the aggregating projection after it. `a` is read as a node scan, which
    /// answers the filter and what the projection reads of `a`, and the rest is evaluated on each
    /// matched row. A node `b` is tested against its pattern once, and when the keys read only
    /// `b` and values fixed for the input row, each `b` finds its group once. `None` when the
    /// clause or the projection has another form, or an index or ID lookup may serve `a`.
    pub(crate) fn hop_group_scan<'p, 'q>(
        &self,
        found: &'q MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
    ) -> Result<Option<HopGroupScan<'p, 'q>>, Error> {
        let Some(hop) = HopScan::of(found) else {
            return Ok(None);
        };
        if self.check.is_some()
            || self.seek_possible(hop.scan.part)?
            || self.may_move(hop.scan.part)?
        {
            return Ok(None);
        }
        let start = hop.scan.slot;
        let relationship = &hop.step.relationship;
        let far = hop.step.node.slot;
        let mut compiler = Compiler::new(self, start);
        compiler.forbidden = vec![relationship.slot, far];
        compiler.allows_operations = false;
        let Some(filter) = self.scan_filter(&mut compiler, &hop.scan, found)? else {
            return Ok(None);
        };
        compiler.forbidden.clear();
        let mut key_values = Vec::with_capacity(keys.len());
        for (expr, _) in keys {
            key_values.push(compiler.hop_value(expr)?);
        }
        let mut arguments = Vec::with_capacity(aggregates.len());
        let mut extras = Vec::with_capacity(aggregates.len());
        for (aggregate, _) in aggregates {
            arguments.push(
                aggregate
                    .argument
                    .as_ref()
                    .map(|expr| compiler.hop_value(expr))
                    .transpose()?,
            );
            extras.push(
                aggregate
                    .extra
                    .as_ref()
                    .map(|expr| compiler.hop_value(expr))
                    .transpose()?,
            );
        }
        let by_far = key_values.iter().all(|value| match value {
            HopValue::Scanned(Value::Fixed(_)) => true,
            HopValue::Scanned(Value::Row(slot)) => *slot != relationship.slot,
            HopValue::Scanned(
                Value::Column(_) | Value::Node | Value::Operation(_) | Value::Chain(_),
            ) => false,
            HopValue::Row(Expr::Property(base, _)) => {
                matches!(base.as_ref(), Expr::Slot(slot) if *slot == far)
            }
            HopValue::Row(_) => false,
        });
        Ok(Some(HopGroupScan {
            hop,
            keys,
            aggregates,
            tokens: compiler.tokens,
            filter,
            key_values,
            arguments,
            extras,
            by_far,
        }))
    }

    /// The groups that `plan` gathers over the hops from the scan of each of `rows`.
    pub(crate) fn hop_groups<'p>(
        &self,
        plan: HopGroupScan<'p, '_>,
        rows: &[Row],
    ) -> Result<Groups<'p>, Error> {
        let HopGroupScan {
            hop,
            keys,
            aggregates,
            tokens,
            filter,
            key_values,
            arguments,
            extras,
            by_far,
        } = plan;
        let start = hop.scan.slot;
        let relationship = &hop.step.relationship;
        let far = hop.step.node.slot;
        let mut groups = self.groups(keys, aggregates);
        let mut positions: ById<(usize, NodeId), usize> = ById::default();
        let mut fits: ById<NodeId, bool> = ById::default();
        let fits_by_row = hop
            .step
            .node
            .labels
            .as_ref()
            .is_some_and(|labels| labels.exprs().into_iter().any(|label| !fixed(label)));
        let mut row = Vec::new();
        let mut row_of = None;
        let mut adjacent = Vec::new();
        let read = self.hop_read(relationship)?;
        if matches!(read, HopRead::Nothing) {
            return Ok(groups);
        }
        self.scan(
            &hop.scan,
            rows,
            &tokens,
            filter.as_ref(),
            &mut |at, input| {
                adjacent.clear();
                self.hop_into(at.node, relationship, read, at.row, &mut adjacent)?;
                if adjacent.is_empty() {
                    return Ok(true);
                }
                if row_of != Some(input) {
                    row.clone_from(at.row);
                    row_of = Some(input);
                    if fits_by_row {
                        fits.clear();
                    }
                }
                set(&mut row, start, Datum::Node(at.node));
                for adjacent in &adjacent {
                    if self.stops(1) {
                        return self.stopped();
                    }
                    let other = adjacent.other;
                    let fit = match fits.get(&other) {
                        Some(fit) => *fit,
                        None => {
                            let fit = self.node_fits(other, &hop.step.node, &row)?;
                            fits.insert(other, fit);
                            fit
                        }
                    };
                    if !fit {
                        continue;
                    }
                    set(
                        &mut row,
                        relationship.slot,
                        Datum::Relationship(adjacent.relationship),
                    );
                    set(&mut row, far, Datum::Node(other));
                    let here = At {
                        group: at.group,
                        node: at.node,
                        row: &row,
                    };
                    let value = |value: &HopValue<'_>| match value {
                        HopValue::Scanned(value) => here.datum(value),
                        HopValue::Row(expr) => self.eval(expr, &row),
                    };
                    let position = match by_far.then(|| positions.get(&(input, other))).flatten() {
                        Some(position) => *position,
                        None => {
                            let values = key_values
                                .iter()
                                .map(value)
                                .collect::<Result<Vec<_>, _>>()?;
                            let position = groups.group(values);
                            if by_far {
                                positions.insert((input, other), position);
                            }
                            position
                        }
                    };
                    groups.accumulate(position, |part, _| {
                        let read = match part {
                            Part::Argument(index) => arguments.get(index).and_then(Option::as_ref),
                            Part::Extra(index) => extras.get(index).and_then(Option::as_ref),
                            Part::Key(index) => key_values.get(index),
                        };
                        match read {
                            Some(read) => value(read),
                            None => Ok(Datum::Null),
                        }
                    })?;
                    let kept = groups.take_retained();
                    if kept > 0 {
                        self.charge(kept)?;
                    }
                }
                Ok(true)
            },
        )?;
        Ok(groups)
    }

    /// The rows that `plan` projects from the matches of each of `rows`. What it keeps counts
    /// toward what the query may hold as it is kept, by a [`Tally`]: the outputs `DISTINCT` has
    /// seen, the keys and items of each match chosen, and then each row given, which counts
    /// for what the row it copies holds, walked once for each run of rows that copy the same
    /// one, and for the items evaluated into it. Items moved into a row were counted when their
    /// match was chosen.
    pub(crate) fn scan_plain(&self, plan: PlainScan<'_>, rows: &[Row]) -> Result<Rows, Error> {
        let PlainScan {
            scan,
            found,
            projection,
            items,
            tokens,
            filter,
            item_values,
            sort_values,
            outputs,
        } = plan;
        let directions: Vec<SortDirection> = projection
            .order_by
            .iter()
            .map(|(_, direction)| *direction)
            .collect();
        let empty = vec![Datum::Null; self.slots];
        let window = || -> Result<_, Error> {
            let skip = match &projection.skip {
                Some(skip) => self.count(skip, &empty, "SKIP")?,
                None => 0,
            };
            let limit = match &projection.limit {
                Some(limit) => Some(self.count(limit, &empty, "LIMIT")?),
                None => None,
            };
            Ok((skip, limit))
        };
        let (skip, limit) = match window() {
            Ok(window) => window,
            Err(error) => {
                self.scan(&scan, rows, &tokens, filter.as_ref(), &mut |_, _| Ok(true))?;
                return Err(error);
            }
        };
        let kept = limit.map(|limit| skip.saturating_add(limit));
        let ordered = !directions.is_empty();
        let early = kept.is_some();
        let tokens: Vec<Option<Token<PropertyKey>>> = tokens
            .iter()
            .enumerate()
            .map(|(index, token)| {
                if !early || is_read(filter.as_ref(), &sort_values, outputs.as_deref(), index) {
                    *token
                } else {
                    None
                }
            })
            .collect();
        let outputs_are_items = projection
            .outputs
            .iter()
            .eq(items.iter().map(|(_, slot)| slot));
        let stops = early && !ordered && Sure::new(self).matching(found);
        if stops {
            self.stopping_at_limit();
        }
        let floor = if ordered && kept.is_some() && outputs.is_none() {
            self.morsel_bar(scan.part)
        } else {
            None
        };
        let mut seen = KeySet::default();
        let mut tally = Tally::default();
        let mut chosen = Chosen::new(kept, &directions, !early, floor);
        let mut keys = Vec::with_capacity(sort_values.len());
        let mut position = 0usize;
        self.scan(&scan, rows, &tokens, filter.as_ref(), &mut |at, input| {
            if !ordered && kept.is_some_and(|kept| chosen.len() >= kept) {
                return Ok(true);
            }
            let mut values = None;
            if let Some(outputs) = &outputs {
                let one;
                let many;
                let output = match outputs.as_slice() {
                    [value] => {
                        one = at.arg(value)?.probe()?;
                        std::slice::from_ref(&one)
                    }
                    _ => {
                        many = outputs
                            .iter()
                            .map(|value| at.arg(value)?.probe())
                            .collect::<Result<Vec<_>, _>>()?;
                        many.as_slice()
                    }
                };
                if !seen.insert_probe(output)? {
                    return Ok(true);
                }
                tally.keep(self, probed_bytes(output))?;
                if outputs_are_items && !early {
                    values = Some(output.iter().map(Probe::owned).collect::<Result<_, _>>()?);
                }
            }
            if values.is_none() && !early {
                values = Some(
                    item_values
                        .iter()
                        .map(|value| at.datum(value))
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            if let Some(worst) = chosen.worst() {
                let mut ahead = false;
                for ((value, held), direction) in sort_values.iter().zip(worst).zip(&directions) {
                    let key = at.datum(value)?;
                    let ordering = sort_order(*direction, &key, held);
                    keys.push(key);
                    if ordering != Ordering::Equal {
                        ahead = ordering == Ordering::Less;
                        break;
                    }
                }
                if !ahead {
                    keys.clear();
                    position += 1;
                    return Ok(true);
                }
            }
            for value in &sort_values[keys.len()..] {
                keys.push(at.datum(value)?);
            }
            if chosen.grows() {
                let items = values.as_deref().unwrap_or_default();
                tally.keep(self, kept_bytes(&keys).saturating_add(kept_bytes(items)))?;
            }
            chosen.offer(&mut keys, (position, at.node, input), values);
            position += 1;
            Ok(!stops || chosen.len() < kept.unwrap_or(usize::MAX))
        })?;
        if outputs.is_none()
            && let Some(worst) = chosen.worst()
        {
            self.raise_morsel_bar(scan.part, worst);
        }
        tally.count(self)?;
        let mut out = Rows::new();
        let mut copied = None;
        let mut bytes = 0usize;
        let holds_items = chosen.items;
        let (ranks, mut held) = chosen.sorted(ordered, &self.now.stop, self.ticks())?;
        for ranked in self.walk(
            ranks
                .into_iter()
                .skip(skip)
                .take(limit.unwrap_or(usize::MAX)),
        ) {
            let ranked = ranked?;
            let Some(input) = rows.get(ranked.input) else {
                continue;
            };
            let mut row = input.clone();
            set(&mut row, scan.slot, Datum::Node(ranked.node));
            if copied != Some(ranked.input) {
                copied = Some(ranked.input);
                bytes = row_bytes(&row, Holder::Row);
            }
            let mut added = 0usize;
            if holds_items {
                let values = held.take_past(ranked.row, directions.len());
                for ((_, slot), value) in items.iter().zip(values) {
                    set(&mut row, *slot, value);
                }
            } else {
                for (expr, slot) in items {
                    let value = self.eval(expr, &row)?;
                    added = added.saturating_add(heap_bytes(&value, Holder::Row));
                    set(&mut row, *slot, value);
                }
            }
            tally.keep(self, bytes.saturating_add(added))?;
            out.push(row);
        }
        tally.count(self)?;
        if let Some(filter) = &projection.filter {
            let mut kept = Rows::new();
            for row in self.walk(out) {
                let row = row?;
                if self.predicate(filter, &row)? {
                    kept.push(row);
                }
            }
            out = kept;
        }
        Ok(out)
    }
}

#[inline(always)]
fn kept_bytes(values: &[Datum]) -> usize {
    let mut bytes = size_of_val(values);
    for value in values {
        bytes = bytes.saturating_add(heap_bytes(value, Holder::Row));
    }
    bytes
}

fn probed_bytes(probe: &[Probe<'_>]) -> usize {
    probe.iter().fold(
        size_of::<Row>().saturating_add(probe.len().saturating_mul(size_of::<Datum>())),
        |bytes, value| {
            bytes.saturating_add(match value {
                Probe::Text(text) => text.bytes().len(),
                Probe::Value(value) => heap_bytes(value, Holder::Row),
            })
        },
    )
}

fn is_read(
    filter: Option<&Pred>,
    sorts: &[Value],
    outputs: Option<&[Value]>,
    column: usize,
) -> bool {
    filter.is_some_and(|filter| pred_reads(filter, column))
        || sorts.iter().any(|value| reads(value, column))
        || outputs.is_some_and(|outputs| outputs.iter().any(|value| reads(value, column)))
}

fn reads(value: &Value, column: usize) -> bool {
    match value {
        Value::Column(held) => *held == column,
        Value::Operation(operation) => {
            reads(&operation.lhs, column) || reads(&operation.rhs, column)
        }
        Value::Chain(chain) => {
            reads(&chain.first, column) || chain.rest.iter().any(|(_, value)| reads(value, column))
        }
        Value::Node | Value::Fixed(_) | Value::Row(_) => false,
    }
}

fn conjunction(mut conjuncts: Vec<Pred>) -> Option<Pred> {
    if conjuncts.len() <= 1 {
        return conjuncts.pop();
    }
    let right = conjuncts.split_off(conjuncts.len().div_ceil(2));
    let left = conjunction(conjuncts)?;
    let right = conjunction(right)?;
    Some(Pred::Logic(BinaryOp::And, Box::new(left), Box::new(right)))
}

fn pred_reads(pred: &Pred, column: usize) -> bool {
    let reads = |value: &Value| reads(value, column);
    match pred {
        Pred::Fixed(_) => false,
        Pred::Against { column: held, .. } => *held == column,
        Pred::Compare(first, rest) => reads(first) || rest.iter().any(|(_, value)| reads(value)),
        Pred::IsNull(value, _) | Pred::In(value, _) | Pred::Contains(value, _) => reads(value),
        Pred::Text(_, lhs, rhs) => reads(lhs) || reads(rhs),
        Pred::Not(operand) => pred_reads(operand, column),
        Pred::Logic(_, lhs, rhs) | Pred::Then(lhs, rhs) => {
            pred_reads(lhs, column) || pred_reads(rhs, column)
        }
    }
}

/// The rows a node scan reads from: those of a clause, or the one row a streamed match reads.
pub(crate) enum Input<'r> {
    Many(&'r [Row]),
    One(Row),
}

impl Input<'_> {
    fn rows(&self) -> &[Row] {
        match self {
            Self::Many(rows) => rows,
            Self::One(row) => std::slice::from_ref(row),
        }
    }
}

/// The nodes of a node scan for each of its rows in turn, which [`Scanned::advance`] reads a
/// chunk at a time.
pub(crate) struct Scanned<'q, 'a> {
    tokens: Cow<'q, [Option<Token<PropertyKey>>]>,
    rows: Input<'q>,
    source: Source<'q, 'a>,
    /// The chunk the scan stands at, as positions in the nodes of the source's row group.
    pub(crate) chunk: std::ops::Range<usize>,
}

/// Where a node scan finds its nodes, and which row group it reads.
pub(crate) enum Source<'q, 'a> {
    Done,
    /// The row groups of a label, or of every node, for a single row, read one at a time from
    /// the group `next` on. `ids` are the nodes of `group`.
    Groups {
        label: Option<Token<Label>>,
        next: Option<u64>,
        ids: Vec<NodeId>,
        group: Option<ScanGroup<'a>>,
    },
    /// The nodes `ids` for each row from `input` on. The row's scan stands at `start` in `ids`,
    /// at the start of the `held`th row group it reads, which ends at `end` once the scan began
    /// it. A scan for more than one row keeps the row groups it read in `groups` for the rows
    /// after. A row after the first reads only the nodes in `joined`, in place of `ids`, when
    /// a lookup of `part` finds them, and every row group is in `groups` by then.
    Listed {
        ids: Ids<'a>,
        part: Option<&'q PatternPart>,
        joined: Option<Vec<NodeId>>,
        input: usize,
        start: usize,
        held: usize,
        end: Option<usize>,
        groups: Vec<(ScanGroup<'a>, usize)>,
    },
}

impl<'q, 'a> Source<'q, 'a> {
    fn listed(ids: Ids<'a>, part: Option<&'q PatternPart>) -> Self {
        Self::Listed {
            ids,
            part: part.filter(|part| part.join.is_some()),
            joined: None,
            input: 0,
            start: 0,
            held: 0,
            end: None,
            groups: Vec::new(),
        }
    }

    fn groups(label: Option<Token<Label>>) -> Self {
        Self::Groups {
            label,
            next: Some(0),
            ids: Vec::new(),
            group: None,
        }
    }
}

/// The nodes of a scan for more than one row: a morsel's, or those listed for the scan.
pub(crate) enum Ids<'a> {
    Morsel(MorselNodes<'a>),
    Listed(Vec<NodeId>),
}

impl std::ops::Deref for Ids<'_> {
    type Target = [NodeId];

    fn deref(&self) -> &[NodeId] {
        match self {
            Self::Morsel(ids) => ids,
            Self::Listed(ids) => ids,
        }
    }
}

/// At most [`SCAN_STEPS`] nodes of one row group that a scan reads for one row.
pub(crate) struct Chunk<'s, 'g> {
    group: &'s ScanGroup<'g>,
    nodes: &'s [NodeId],
    row: &'s Row,
    /// The position of the row among the rows of the scan.
    pub(crate) input: usize,
}

impl<'a> Scanned<'_, 'a> {
    /// Moves to the next chunk, reading its row group when it begins one, and counts its steps.
    pub(crate) fn advance<T: ReadTransaction>(
        &mut self,
        env: &Env<'a, T>,
    ) -> Result<Option<Chunk<'_, 'a>>, Error> {
        if !self.step(env)? {
            return Ok(None);
        }
        Ok(self.current())
    }

    /// The chunk the scan stands at, or `None` before the first.
    pub(crate) fn current(&self) -> Option<Chunk<'_, 'a>> {
        let rows = self.rows.rows();
        match &self.source {
            Source::Done => None,
            Source::Groups { ids, group, .. } => group.as_ref().map(|group| Chunk {
                group,
                nodes: &ids[self.chunk.clone()],
                row: &rows[0],
                input: 0,
            }),
            Source::Listed {
                ids,
                joined,
                input,
                held,
                end,
                groups,
                ..
            } => end.map(|_| Chunk {
                group: &groups[*held].0,
                nodes: &joined.as_deref().unwrap_or(ids)[self.chunk.clone()],
                row: &rows[*input],
                input: *input,
            }),
        }
    }

    /// Moves to the next chunk, and says whether there was one.
    pub(crate) fn step<T: ReadTransaction>(&mut self, env: &Env<'a, T>) -> Result<bool, Error> {
        let rows = self.rows.rows();
        let chunk = &mut self.chunk;
        let ids: &[NodeId] = match &mut self.source {
            Source::Done => return Ok(false),
            Source::Groups {
                label,
                next,
                ids,
                group,
            } => loop {
                if chunk.end < ids.len() {
                    break ids;
                }
                let Some(from) = *next else {
                    return Ok(false);
                };
                let Some((found, listed)) = env.tx.node_group(from, *label)? else {
                    *next = None;
                    return Ok(false);
                };
                *next = found.checked_add(1);
                let Some(first) = listed.first() else {
                    continue;
                };
                *group = Some(env.tx.scan_group(*first, &self.tokens)?);
                *ids = listed;
                *chunk = 0..0;
            },
            Source::Listed {
                ids,
                part,
                joined,
                input,
                start,
                held,
                end,
                groups,
            } => loop {
                if let Some(at) = *end {
                    if chunk.end < at {
                        break &joined.as_deref().unwrap_or(ids)[..at];
                    }
                    *start = at;
                    *held += 1;
                    *end = None;
                    continue;
                }
                if *input == rows.len() {
                    return Ok(false);
                }
                if *start == 0
                    && let Some(part) = part
                {
                    *joined = match env.join(part)? {
                        Some(lookup) if *input > 0 => {
                            if env.stops(1) {
                                return env.stopped();
                            }
                            env.joined_nodes(part, &lookup, &rows[*input], usize::MAX)
                        }
                        _ => None,
                    };
                }
                let listed: &[NodeId] = joined.as_deref().unwrap_or(ids);
                let Some(first) = listed.get(*start) else {
                    *input += 1;
                    *start = 0;
                    *held = 0;
                    continue;
                };
                if joined.is_some() {
                    let in_group = crate::graph::row_group(*first);
                    let same = |node: &NodeId| crate::graph::row_group(*node) == in_group;
                    *held = groups.partition_point(|(_, end)| {
                        crate::graph::row_group(ids[end - 1]) < in_group
                    });
                    *end = Some(*start + listed[*start..].partition_point(same));
                    *chunk = *start..*start;
                    continue;
                }
                if groups.len() == *held {
                    if rows.len() == 1 {
                        groups.clear();
                        *held = 0;
                    }
                    let in_group = crate::graph::row_group(*first);
                    let at = *start
                        + ids[*start..]
                            .partition_point(|node| crate::graph::row_group(*node) == in_group);
                    let group = env.tx.scan_nodes(*first, ids[at - 1], &self.tokens)?;
                    groups.push((group, at));
                }
                *end = Some(groups[*held].1);
                *chunk = *start..*start;
            },
        };
        let from = chunk.end;
        *chunk = from..ids.len().min(from + SCAN_STEPS);
        env.joins.scanned(chunk.len());
        if env.stops(steps(&ids[chunk.clone()])) {
            return env.stopped();
        }
        Ok(true)
    }
}

/// The hops from a node scan that answer a one-hop match and the aggregating projection after
/// it, with the columns the scan reads and the values it compiled.
pub(crate) struct HopGroupScan<'p, 'q> {
    hop: HopScan<'q>,
    keys: &'p [(Expr, Slot)],
    aggregates: &'p [(Aggregate, Slot)],
    tokens: Vec<Option<Token<PropertyKey>>>,
    filter: Option<Pred>,
    key_values: Vec<HopValue<'p>>,
    arguments: Vec<Option<HopValue<'p>>>,
    extras: Vec<Option<HopValue<'p>>>,
    by_far: bool,
}

/// A node scan that answers a match and the aggregating projection after it, with the columns
/// it reads and the values it compiled for the filter, keys, and aggregates.
pub(crate) struct GroupScan<'p, 'q> {
    scan: NodeScan<'q>,
    keys: &'p [(Expr, Slot)],
    aggregates: &'p [(Aggregate, Slot)],
    tokens: Vec<Option<Token<PropertyKey>>>,
    filter: Option<Pred>,
    key_values: Vec<Value>,
    arguments: Vec<Option<Value>>,
    extras: Vec<Option<Value>>,
    counts_only: bool,
}

/// The node scan of a match fed into the plain projection after it, whose filter, items, sort
/// keys, and distinct outputs compile to values read from columns.
pub(crate) struct PlainScan<'q> {
    scan: NodeScan<'q>,
    found: &'q MatchClause,
    projection: &'q Projection,
    items: &'q [(Expr, Slot)],
    tokens: Vec<Option<Token<PropertyKey>>>,
    filter: Option<Pred>,
    item_values: Vec<Value>,
    sort_values: Vec<Value>,
    outputs: Option<Vec<Value>>,
}

/// The node scan of a match whose filter compiles to tests on columns, with the columns it reads.
pub(crate) struct ScanPlan<'q> {
    scan: NodeScan<'q>,
    tokens: Vec<Option<Token<PropertyKey>>>,
    filter: Option<Pred>,
}

/// The rows of a match that a node scan answers, which [`ScanRows::next`] reads one at a time.
pub(crate) struct ScanRows<'q, 'a> {
    slot: Slot,
    filter: Option<Pred>,
    scanned: Scanned<'q, 'a>,
    /// The position in the current chunk of the next node to test.
    pub(crate) at: usize,
    /// Set when the scan moves to a chunk, which may copy another row, until a reader of the
    /// rows clears it.
    pub(crate) moved: bool,
}

impl<'a> ScanRows<'_, 'a> {
    /// The next row of the match, or `None` once there are no more.
    pub(crate) fn next<T: ReadTransaction>(
        &mut self,
        env: &Env<'a, T>,
    ) -> Result<Option<Row>, Error> {
        loop {
            if let Some(chunk) = self.scanned.current() {
                let filter = self.filter.as_ref();
                while let Some(node) = chunk.nodes.get(self.at) {
                    self.at += 1;
                    let at = At {
                        group: chunk.group,
                        node: *node,
                        row: chunk.row,
                    };
                    if at.keeps(filter)? {
                        #[cfg(test)]
                        super::stream::produced();
                        let mut row = chunk.row.clone();
                        set(&mut row, self.slot, Datum::Node(*node));
                        return Ok(Some(row));
                    }
                }
            }
            if !self.scanned.step(env)? {
                return Ok(None);
            }
            self.at = 0;
            self.moved = true;
        }
    }
}

#[cfg(test)]
#[path = "scan.test.rs"]
mod tests;
