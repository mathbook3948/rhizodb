use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::hash::BuildHasherDefault;
use std::mem::size_of;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::graph::KeyHasher;
use crate::graph::NodeId;
use crate::graph::RelationshipId;
use crate::storage::ReadTransaction;

use super::budget::row_bytes;
use super::compare::order;
use super::datum::Datum;
use super::datum::Holder;
use super::datum::Limits;
use super::datum::ListBuilder;
use super::datum::heap_bytes;
use super::eval::Env;
use super::eval::Row;
use super::eval::set;
use super::eval::type_error;
use super::keys::KeyIndex;
use super::keys::KeySet;
use super::magnitude::Scale;
use super::plan::Aggregate;
use super::plan::AggregateFunction;
use super::plan::Expr;
use super::plan::Slot;
use super::rows::Rows;
use super::shape::NUMBER;
use super::shape::Shape;
use super::shape::admits;
use super::sort::Selected;
use super::stop::Stop;

#[derive(Default)]
struct Seen {
    nodes: HashSet<NodeId, BuildHasherDefault<KeyHasher>>,
    relationships: HashSet<RelationshipId, BuildHasherDefault<KeyHasher>>,
    others: KeySet,
}

impl Seen {
    fn insert(&mut self, value: &Datum) -> bool {
        match value {
            Datum::Node(id) => self.nodes.insert(*id),
            Datum::Relationship(id) => self.relationships.insert(*id),
            other => self.others.insert(std::slice::from_ref(other)),
        }
    }
}

/// Which value of a row an aggregating projection asks for: a key, or the argument or the extra
/// argument of an aggregate, each by its index.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Part {
    Key(usize),
    Argument(usize),
    Extra(usize),
}

/// The groups an aggregating projection has seen so far, each with the state of every
/// aggregate. Rows are added one at a time, so a match can feed them without collecting rows.
/// The keys of every group lie in `index`, a group without keys holding an empty row, and the
/// states in `accumulators`, each in the order the groups were found, so a group costs no
/// allocation of its own.
pub(crate) struct Groups<'p> {
    keys: &'p [(Expr, Slot)],
    aggregates: &'p [(Aggregate, Slot)],
    index: KeyIndex,
    accumulators: Vec<Accumulator>,
    partial: bool,
    limits: Limits,
    retained: usize,
}

/// The state of one aggregate that a scan folded from integers alone, bounded so that no order
/// of its rows would give another result: the rows, the non-null values, their total, and the
/// least or greatest of them.
#[derive(Clone, Debug, Default)]
pub(crate) struct Folded {
    pub(crate) rows: usize,
    pub(crate) counted: usize,
    pub(crate) total: i64,
    pub(crate) best: Option<i64>,
}

struct Accumulator {
    rows: usize,
    counted: usize,
    best: Option<Datum>,
    total: Total,
    kept: Option<Box<Kept>>,
}

struct Kept {
    values: Vec<Datum>,
    list: ListBuilder,
    seen: Seen,
    percentile: Option<Datum>,
}

struct Total {
    count: usize,
    integer: Option<i64>,
    floats: bool,
    float: f64,
    lowered: Option<f64>,
}

const LOWERED_SUM_SCALE: f64 = 1.0 / 18_446_744_073_709_551_616.0;

impl Default for Total {
    fn default() -> Self {
        Self {
            count: 0,
            integer: Some(0),
            floats: false,
            float: -0.0,
            lowered: None,
        }
    }
}

impl Total {
    #[inline(always)]
    fn add(&mut self, value: &Datum) -> Result<(), Error> {
        let number = match value {
            Datum::Integer(value) => {
                self.integer = self.integer.and_then(|total| total.checked_add(*value));
                *value as f64
            }
            Datum::Float(value) => {
                self.floats = true;
                *value
            }
            other => {
                return Err(type_error(format!(
                    "expected a number, got {}",
                    other.type_phrase()
                )));
            }
        };
        let total = self.float + number;
        if !total.is_finite() {
            self.add_lowered(number);
        }
        self.float = total;
        self.count += 1;
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn add_lowered(&mut self, number: f64) {
        self.lowered = match self.lowered {
            Some(lowered) => Some(lowered + number * LOWERED_SUM_SCALE),
            None if self.float.is_finite() && number.is_finite() => {
                Some(self.float * LOWERED_SUM_SCALE + number * LOWERED_SUM_SCALE)
            }
            None => None,
        };
    }

    fn sum(&self) -> Result<Datum, Error> {
        if self.floats {
            return Ok(Datum::Float(self.float));
        }
        self.integer
            .map(Datum::Integer)
            .ok_or_else(|| Error::new(ErrorKind::IntegerOverflow, "sum overflowed"))
    }

    fn average(&self) -> Datum {
        match (self.count, self.lowered) {
            (0, _) => Datum::Null,
            (count, None) => Datum::Float(self.float / count as f64),
            (count, Some(lowered)) if lowered.is_finite() => {
                let mean = lowered / count as f64 / LOWERED_SUM_SCALE;
                Datum::Float(mean.clamp(f64::MIN, f64::MAX))
            }
            (_, Some(lowered)) => Datum::Float(lowered),
        }
    }
}

impl<'p> Groups<'p> {
    pub(crate) fn new(
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        limits: Limits,
    ) -> Self {
        Self {
            keys,
            aggregates,
            index: KeyIndex::default(),
            accumulators: Vec::new(),
            partial: false,
            limits,
            retained: 0,
        }
    }

    /// Adds the groups and states of `other`, found by a worker of a parallel read, as if its
    /// rows came after every row added so far.
    pub(crate) fn merge<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        other: Groups<'_>,
    ) -> Result<(), Error> {
        let (aggregates, limits) = (self.aggregates, self.limits);
        let width = other.keys.len();
        let groups = other.index.len();
        let mut values = other.index.into_values();
        let mut theirs = other.accumulators.into_iter();
        for group in env.walk(0..groups) {
            group?;
            let position = self.group(values.by_ref().take(width).collect());
            for ((aggregate, _), (mine, theirs)) in aggregates
                .iter()
                .zip(self.states(position).iter_mut().zip(theirs.by_ref()))
            {
                mine.merge(env, aggregate, theirs, limits)?;
            }
        }
        Ok(())
    }

    fn states(&mut self, position: usize) -> &mut [Accumulator] {
        let width = self.aggregates.len();
        let start = position * width;
        self.accumulators
            .get_mut(start..start + width)
            .unwrap_or_default()
    }

    pub(crate) fn add<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        row: &Row,
    ) -> Result<(), Error> {
        let groups = self.index.len();
        let mut added = self.add_with(|_, expr| env.eval(expr, row));
        self.charge_added(env, groups, &mut added);
        added
    }

    /// Counts what the row just added kept toward what the query may hold: a new group after the
    /// first `groups`, and the values its aggregates kept, turning `added` into an error when they
    /// pass it. Kept out of [`Groups::add`], whose frame stays on the stack while the row's keys
    /// and arguments are evaluated.
    #[inline(never)]
    pub(crate) fn charge_added<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        groups: usize,
        added: &mut Result<(), Error>,
    ) {
        if added.is_err() {
            return;
        }
        let group = if self.index.len() > groups {
            row_bytes(self.index.row(groups), Holder::Row).saturating_add(
                self.aggregates
                    .len()
                    .saturating_mul(size_of::<Accumulator>()),
            )
        } else {
            0
        };
        if let Err(error) = env.charge(group.saturating_add(self.take_retained())) {
            *added = Err(error);
        }
    }

    /// The bytes of argument values the aggregates kept since the last call, such as the items
    /// of `collect`, the sets of `DISTINCT`, and the values of a percentile, so that what the
    /// groups hold counts toward what the query may hold.
    pub(crate) fn take_retained(&mut self) -> usize {
        std::mem::take(&mut self.retained)
    }

    /// Adds one row whose values `eval` gives, asked in the order a row is evaluated.
    pub(crate) fn add_with(
        &mut self,
        mut eval: impl FnMut(Part, &Expr) -> Result<Datum, Error>,
    ) -> Result<(), Error> {
        let mut values = Vec::with_capacity(self.keys.len());
        for (index, (expr, _)) in self.keys.iter().enumerate() {
            values.push(eval(Part::Key(index), expr)?);
        }
        let position = self.group(values);
        self.accumulate(position, eval)
    }

    /// The position of the group whose keys are `values`, added when there is none yet.
    pub(crate) fn group(&mut self, values: Vec<Datum>) -> usize {
        let found = if self.keys.is_empty() {
            (self.index.len() > 0).then_some(0)
        } else {
            self.index.get(&values)
        };
        found.unwrap_or_else(|| self.add_group(values))
    }

    fn add_group(&mut self, values: Vec<Datum>) -> usize {
        self.accumulators
            .extend(self.aggregates.iter().map(|_| Accumulator::new()));
        self.index.insert(values)
    }

    /// Adds one row to the group at `position`, which [`Groups::group`] gave, with the argument
    /// values `eval` gives.
    pub(crate) fn accumulate(
        &mut self,
        position: usize,
        mut eval: impl FnMut(Part, &Expr) -> Result<Datum, Error>,
    ) -> Result<(), Error> {
        let (partial, limits, aggregates) = (self.partial, self.limits, self.aggregates);
        let mut retained = 0usize;
        for (index, ((aggregate, _), accumulator)) in
            aggregates.iter().zip(self.states(position)).enumerate()
        {
            let kept = accumulator.add(aggregate, index, (partial, limits), &mut eval)?;
            retained = retained.saturating_add(kept);
        }
        self.retained = self.retained.saturating_add(retained);
        Ok(())
    }

    /// Adds `rows` rows to the one group of a projection without keys whose aggregates all
    /// [count rows](Aggregate::counts_rows_binding) whose counted slot is never null, so they
    /// need not be read.
    pub(crate) fn count_rows(&mut self, rows: usize) {
        if self.index.len() == 0 {
            self.add_group(Vec::new());
        }
        for accumulator in &mut self.accumulators {
            accumulator.rows += rows;
            accumulator.counted += rows;
        }
    }

    /// Sets the one group of a projection without keys to the state each aggregate folded.
    pub(crate) fn fold(&mut self, folded: Vec<Folded>) {
        let accumulators = folded
            .into_iter()
            .map(|folded| Accumulator {
                rows: folded.rows,
                counted: folded.counted,
                best: folded.best.map(Datum::Integer),
                total: Total {
                    count: folded.counted,
                    integer: Some(folded.total),
                    floats: false,
                    float: match folded.counted {
                        0 => -0.0,
                        _ => folded.total as f64,
                    },
                    lowered: None,
                },
                ..Accumulator::new()
            })
            .collect();
        self.index = KeyIndex::default();
        self.index.insert(Vec::new());
        self.accumulators = accumulators;
    }

    /// One row per group with keys, aggregates, and final expressions filled in. Without keys,
    /// even no rows make one group.
    pub(crate) fn finish<T: ReadTransaction>(
        mut self,
        env: &Env<'_, T>,
        finals: &[(Expr, Slot)],
    ) -> Result<Rows, Error> {
        if self.keys.is_empty() && self.index.len() == 0 {
            self.add_group(Vec::new());
        }
        let groups = self.index.len();
        let mut values = self.index.into_values();
        let mut accumulators = self.accumulators.into_iter();
        let mut out = Rows::with_capacity(groups);
        for group in env.walk(0..groups) {
            group?;
            let mut row = vec![Datum::Null; env.slots];
            for ((_, slot), value) in self.keys.iter().zip(values.by_ref()) {
                set(&mut row, *slot, value);
            }
            for ((aggregate, slot), accumulator) in
                self.aggregates.iter().zip(accumulators.by_ref())
            {
                set(
                    &mut row,
                    *slot,
                    accumulator.finish(&env.now.stop, env.ticks(), aggregate)?,
                );
            }
            for (expr, slot) in finals {
                let value = env.eval(expr, &row)?;
                set(&mut row, *slot, value);
            }
            out.push(row);
        }
        Ok(out)
    }
}

impl<T: ReadTransaction> Env<'_, T> {
    /// No groups yet, for the aggregating projection with `keys` and `aggregates`, partial on a
    /// worker of a parallel read.
    pub(crate) fn groups<'p>(
        &self,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
    ) -> Groups<'p> {
        Groups {
            partial: self.morsel.is_some(),
            ..Groups::new(keys, aggregates, self.limits)
        }
    }

    /// Groups `rows` by the key values and yields one row per group with keys, aggregates, and
    /// final expressions filled in. Without keys, even no rows make one group.
    pub(crate) fn aggregate(
        &self,
        rows: Rows,
        keys: &[(Expr, Slot)],
        aggregates: &[(Aggregate, Slot)],
        finals: &[(Expr, Slot)],
    ) -> Result<Rows, Error> {
        let mut groups = Groups::new(keys, aggregates, self.limits);
        for row in self.walk(&rows) {
            groups.add(self, row?)?;
        }
        groups.finish(self, finals)
    }
}

impl Accumulator {
    fn new() -> Self {
        Self {
            rows: 0,
            counted: 0,
            best: None,
            total: Total::default(),
            kept: None,
        }
    }

    fn kept_mut(&mut self, limits: Limits, charged: &mut usize) -> &mut Kept {
        self.kept.get_or_insert_with(|| {
            *charged = charged.saturating_add(size_of::<Kept>());
            Kept::new(limits)
        })
    }

    fn add(
        &mut self,
        aggregate: &Aggregate,
        index: usize,
        (partial, limits): (bool, Limits),
        eval: &mut impl FnMut(Part, &Expr) -> Result<Datum, Error>,
    ) -> Result<usize, Error> {
        self.rows += 1;
        let Some(argument) = &aggregate.argument else {
            return Ok(0);
        };
        let function = aggregate.function;
        let value = eval(Part::Argument(index), argument)?;
        let mut kept: usize = 0;
        if !value.is_null() {
            function.admit(&value)?;
            match function {
                AggregateFunction::Min | AggregateFunction::Max => {
                    self.offer(aggregate, value);
                }
                AggregateFunction::Count if !aggregate.distinct => self.counted += 1,
                AggregateFunction::Sum | AggregateFunction::Avg
                    if !aggregate.distinct && !partial =>
                {
                    self.total.add(&value)?;
                }
                _ if aggregate.distinct
                    && !self.kept_mut(limits, &mut kept).seen.insert(&value) => {}
                _ => {
                    let held = match function {
                        AggregateFunction::Count => partial && aggregate.distinct,
                        AggregateFunction::Sum | AggregateFunction::Avg => partial,
                        _ => true,
                    };
                    let copies = usize::from(aggregate.distinct) + usize::from(held);
                    if copies > 0 {
                        kept = kept.saturating_add(
                            size_of::<Datum>()
                                .saturating_add(heap_bytes(&value, Holder::Kept))
                                .saturating_mul(copies),
                        );
                    }
                    match function {
                        AggregateFunction::Count if !held => self.counted += 1,
                        AggregateFunction::Sum | AggregateFunction::Avg if !held => {
                            self.total.add(&value)?;
                        }
                        AggregateFunction::Collect => {
                            self.kept_mut(limits, &mut kept).list.push(value)?;
                        }
                        _ => self.kept_mut(limits, &mut kept).values.push(value),
                    }
                }
            }
        }
        if let Some(extra) = &aggregate.extra
            && matches!(
                function,
                AggregateFunction::PercentileCont | AggregateFunction::PercentileDisc
            )
        {
            let value = eval(Part::Extra(index), extra)?;
            function.admit(&value)?;
            self.kept_mut(limits, &mut kept).same_percentile(value)?;
        }
        Ok(kept)
    }

    fn offer(&mut self, aggregate: &Aggregate, value: Datum) {
        let beats = |best: &Datum| match (aggregate.function, order(best, &value)) {
            (AggregateFunction::Min, Ordering::Greater) => true,
            (AggregateFunction::Max, Ordering::Less) => true,
            (AggregateFunction::Max, Ordering::Equal) => !aggregate.distinct,
            _ => false,
        };
        if self.best.as_ref().is_none_or(beats) {
            self.best = Some(value);
        }
    }

    fn merge<T: ReadTransaction>(
        &mut self,
        env: &Env<'_, T>,
        aggregate: &Aggregate,
        other: Accumulator,
        limits: Limits,
    ) -> Result<(), Error> {
        self.rows += other.rows;
        self.counted += other.counted;
        if let Some(best) = other.best {
            self.offer(aggregate, best);
        }
        let Some(other) = other.kept else {
            return Ok(());
        };
        let mine = self.kept.get_or_insert_with(|| Kept::new(limits));
        if let Some(percentile) = other.percentile {
            mine.same_percentile(percentile)?;
        }
        if aggregate.distinct {
            for value in env.walk(other.list.into_items()) {
                let value = value?;
                if mine.seen.insert(&value) {
                    mine.list.push(value)?;
                }
            }
        } else {
            mine.list.append(other.list)?;
        }
        for value in env.walk(other.values) {
            let value = value?;
            if !aggregate.distinct || mine.seen.insert(&value) {
                match aggregate.function {
                    AggregateFunction::Count => self.counted += 1,
                    AggregateFunction::Sum | AggregateFunction::Avg => self.total.add(&value)?,
                    _ => mine.values.push(value),
                }
            }
        }
        Ok(())
    }

    fn finish(self, stop: &Stop, left: &Cell<u32>, aggregate: &Aggregate) -> Result<Datum, Error> {
        let (values, list, percentile) = match self.kept {
            Some(kept) => (kept.values, Some(kept.list), kept.percentile),
            None => (Vec::new(), None, None),
        };
        match aggregate.function {
            AggregateFunction::Count => {
                let count = match aggregate.argument {
                    Some(_) => self.counted,
                    None => self.rows,
                };
                Ok(Datum::Integer(i64::try_from(count).unwrap_or(i64::MAX)))
            }
            AggregateFunction::Collect => Ok(list
                .unwrap_or_else(|| ListBuilder::new(Limits::default()))
                .finish()),
            AggregateFunction::Min | AggregateFunction::Max => Ok(self.best.unwrap_or(Datum::Null)),
            AggregateFunction::Sum => self.total.sum(),
            AggregateFunction::Avg => Ok(self.total.average()),
            AggregateFunction::StDev | AggregateFunction::StDevP => {
                let numbers = floats(&values)?;
                let sample = aggregate.function == AggregateFunction::StDev;
                let count = numbers.len() as f64;
                let divisor = if sample { count - 1.0 } else { count };
                if divisor <= 0.0 {
                    return Ok(Datum::Float(0.0));
                }
                let scale = Scale::spanning(&numbers);
                let lowered = || numbers.iter().map(|value| scale.lowered(*value));
                let mean = lowered().sum::<f64>() / count;
                let squares: f64 = lowered().map(|value| (value - mean).powi(2)).sum();
                Ok(Datum::Float(scale.raised((squares / divisor).sqrt())))
            }
            AggregateFunction::PercentileCont | AggregateFunction::PercentileDisc => {
                let percentile = match &aggregate.extra {
                    Some(_) => percentile,
                    None => Some(Datum::Null),
                };
                match percentile {
                    Some(percentile) => {
                        percentile_of(stop, left, aggregate.function, values, &percentile)
                    }
                    None => Ok(Datum::Null),
                }
            }
        }
    }
}

impl Kept {
    fn new(limits: Limits) -> Box<Self> {
        Box::new(Self {
            values: Vec::new(),
            list: ListBuilder::new(limits),
            seen: Seen::default(),
            percentile: None,
        })
    }

    fn same_percentile(&mut self, value: Datum) -> Result<(), Error> {
        match &self.percentile {
            Some(first) if order(first, &value) != Ordering::Equal => Err(Error::new(
                ErrorKind::InvalidArgumentValue,
                "the percentile must be the same for every row of a group",
            )),
            Some(_) => Ok(()),
            None => {
                self.percentile = Some(value);
                Ok(())
            }
        }
    }
}

impl AggregateFunction {
    /// The shapes every argument accepts, where none means any. The binder checks the arguments
    /// whose shape the query text decides against them, and the computation checks the values it
    /// gets against them, so an aggregate takes the same types whichever way they arrive.
    pub(crate) fn accepted(self) -> &'static [Shape] {
        match self {
            AggregateFunction::Sum
            | AggregateFunction::Avg
            | AggregateFunction::StDev
            | AggregateFunction::StDevP
            | AggregateFunction::PercentileCont
            | AggregateFunction::PercentileDisc => NUMBER,
            AggregateFunction::Count
            | AggregateFunction::Min
            | AggregateFunction::Max
            | AggregateFunction::Collect => &[],
        }
    }

    pub(crate) fn admit(self, value: &Datum) -> Result<(), Error> {
        match Shape::of(value) {
            Some(shape) if !admits(self.accepted(), shape) => Err(type_error(format!(
                "{self:?} cannot take {}",
                value.type_phrase()
            ))),
            _ => Ok(()),
        }
    }
}

fn floats(values: &[Datum]) -> Result<Vec<f64>, Error> {
    values
        .iter()
        .map(|value| match value {
            Datum::Integer(value) => Ok(*value as f64),
            Datum::Float(value) => Ok(*value),
            other => Err(type_error(format!(
                "expected a number, got {}",
                other.type_phrase()
            ))),
        })
        .collect()
}

fn percentile_of(
    stop: &Stop,
    left: &Cell<u32>,
    function: AggregateFunction,
    values: Vec<Datum>,
    percentile: &Datum,
) -> Result<Datum, Error> {
    let percentile = match percentile {
        Datum::Integer(value) => *value as f64,
        Datum::Float(value) => *value,
        Datum::Null => return Ok(Datum::Null),
        other => {
            return Err(type_error(format!(
                "a percentile must be a number, not {}",
                other.type_phrase()
            )));
        }
    };
    if !(0.0..=1.0).contains(&percentile) {
        return Err(Error::new(
            ErrorKind::NumberOutOfRange,
            "a percentile must be between 0.0 and 1.0",
        ));
    }
    let mut numbers = floats(&values)?;
    if numbers.is_empty() {
        return Ok(Datum::Null);
    }
    let last = numbers.len() - 1;
    if function == AggregateFunction::PercentileDisc {
        let position = (percentile * numbers.len() as f64).ceil() as usize;
        let index = position.saturating_sub(1).min(last);
        let mut ranks: Vec<usize> = (0..values.len()).collect();
        stop.select_by(left, &mut ranks, index, |a, b| {
            order(&values[*a], &values[*b]).then(a.cmp(b))
        })?;
        let mut values = values;
        return Ok(values.swap_remove(ranks[index]));
    }
    let exact = percentile * last as f64;
    let lower = exact.floor() as usize;
    let upper = (exact.ceil() as usize).min(last);
    let fraction = exact - lower as f64;
    let selected = stop.select_by(left, &mut numbers, lower, f64::total_cmp)?;
    let mut above = numbers[upper];
    if upper > lower && selected == Selected::Through {
        for number in stop.walk(left, &numbers[upper + 1..]) {
            let number = *number?;
            if number.total_cmp(&above).is_lt() {
                above = number;
            }
        }
    }
    let below = numbers[lower];
    let rise = above - below;
    Ok(Datum::Float(if upper == lower {
        below
    } else if rise.is_finite() {
        below + rise * fraction
    } else {
        below * (1.0 - fraction) + above * fraction
    }))
}

#[cfg(test)]
#[path = "aggregate.test.rs"]
mod tests;
