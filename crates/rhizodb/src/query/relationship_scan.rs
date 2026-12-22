use crate::error::Error;
use crate::gql::ast::ComparisonOp;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::NodeId;
use crate::graph::PropertyKey;
use crate::graph::RELATIONSHIP_CHUNK_SLOTS as CHUNK_SLOTS;
use crate::graph::RelationshipBatch;
use crate::graph::RelationshipType;
use crate::graph::SCANNED_RELATIONSHIP_KEYS;
use crate::graph::Token;
use crate::graph::relationship_slots as slots;
use crate::storage::ReadTransaction;
use crate::storage::StorageError;

use super::aggregate::Folded;
use super::aggregate::Groups;
use super::datum::Datum;
use super::eval::Env;
use super::eval::Row;
use super::plan::Aggregate;
use super::plan::AggregateFunction;
use super::plan::Expr;
use super::plan::MatchClause;
use super::plan::NodePattern;
use super::plan::Slot;
use super::scan::row_at_a_time;
use super::seek::conjuncts;
use super::seek::fixed;
use super::seek::mirror;
use super::stop::Stop;
use super::stop::first_steps;

const MAGNITUDE_NO_SUM_ORDER_OVERFLOWS: u128 = i64::MAX as u128;
const MAGNITUDE_EVERY_FLOAT_SUM_IS_EXACT: u128 = 1 << f64::MANTISSA_DIGITS;

/// `MATCH (a)-[r:T]->(b)`, one directed hop of fixed length whose ends have at most one label
/// and no property map, fed into an aggregating projection without keys whose aggregates count
/// rows or read properties of `r`. A `WHERE` or a property map of `r` may only compare
/// properties of `r` with values that no row changes, or test them for null. The relationships
/// are read chunk by chunk in ID order rather than from each start node.
pub(crate) struct RelationshipScan<'q> {
    rel_type: Option<&'q str>,
    source: Option<&'q str>,
    target: Option<&'q str>,
    keys: Vec<&'q str>,
    folds: Vec<Fold>,
    tests: Vec<(usize, Test<&'q Expr>)>,
}

#[derive(Clone, Copy)]
enum Test<V> {
    Null(bool),
    Compares(ComparisonOp, V),
}

#[derive(Clone, Copy)]
enum Fold {
    Rows,
    Count(usize),
    Sum(usize, u128),
    Min(usize),
    Max(usize),
}

pub(crate) enum Halt {
    /// A value whose fold could depend on the order rows arrive in.
    Unordered,
    Failed(Error),
}

impl From<GraphError> for Halt {
    fn from(error: GraphError) -> Self {
        Self::Failed(error.into())
    }
}

impl From<StorageError> for Halt {
    fn from(error: StorageError) -> Self {
        Self::Failed(error.into())
    }
}

fn single_label(pattern: &NodePattern) -> Option<Option<&str>> {
    if pattern.bound || pattern.properties.is_some() {
        return None;
    }
    match &pattern.labels {
        None => Some(None),
        Some(LabelExpr::Name(name)) => Some(Some(name.0.as_str())),
        Some(_) => None,
    }
}

impl<'q> RelationshipScan<'q> {
    pub(crate) fn of(
        found: &'q MatchClause,
        keys: &[(Expr, Slot)],
        aggregates: &'q [(Aggregate, Slot)],
    ) -> Option<Self> {
        if found.optional || found.by_id.is_some() || !keys.is_empty() || row_at_a_time() {
            return None;
        }
        let [part] = found.patterns.as_slice() else {
            return None;
        };
        let [step] = part.steps.as_slice() else {
            return None;
        };
        let relationship = &step.relationship;
        if part.path.is_some()
            || relationship.bound
            || relationship.length.is_some()
            || part.start.slot == step.node.slot
        {
            return None;
        }
        let rel_type = match &relationship.labels {
            None => None,
            Some(LabelExpr::Name(name)) => Some(name.0.as_str()),
            Some(_) => return None,
        };
        let (start, far) = (single_label(&part.start)?, single_label(&step.node)?);
        let (source, target) = match relationship.direction {
            Direction::Outgoing | Direction::UndirectedOrOutgoing => (start, far),
            Direction::Incoming | Direction::IncomingOrUndirected => (far, start),
            _ => return None,
        };
        let bound = [part.start.slot, relationship.slot, step.node.slot];
        let mut keys: Vec<&str> = Vec::new();
        let mut column = |key: &'q str| match keys.iter().position(|held| *held == key) {
            Some(at) => Some(at),
            None if keys.len() < SCANNED_RELATIONSHIP_KEYS => {
                keys.push(key);
                Some(keys.len() - 1)
            }
            None => None,
        };
        let own = |expr: &'q Expr| match expr {
            Expr::Property(base, key) if matches!(base.as_ref(), Expr::Slot(slot) if *slot == relationship.slot) => {
                Some(key.as_str())
            }
            _ => None,
        };
        let mut tests = Vec::new();
        match &relationship.properties {
            None => {}
            Some(Expr::Map(entries)) => {
                for (key, value) in entries {
                    if !fixed(value) {
                        return None;
                    }
                    tests.push((column(key)?, Test::Compares(ComparisonOp::Equal, value)));
                }
            }
            Some(_) => return None,
        }
        if let Some(filter) = &found.filter {
            for conjunct in conjuncts(filter) {
                tests.push(match conjunct {
                    Expr::IsNull { operand, negated } => {
                        (column(own(operand)?)?, Test::Null(!negated))
                    }
                    Expr::Comparison(left, rest) => {
                        let [(op, right)] = rest.as_slice() else {
                            return None;
                        };
                        match (own(left), own(right)) {
                            (Some(key), None) if fixed(right) => {
                                (column(key)?, Test::Compares(*op, right))
                            }
                            (None, Some(key)) if fixed(left) => {
                                (column(key)?, Test::Compares(mirror(*op), left.as_ref()))
                            }
                            _ => return None,
                        }
                    }
                    _ => return None,
                });
            }
        }
        let mut folds = Vec::with_capacity(aggregates.len());
        for (aggregate, _) in aggregates {
            if bound
                .iter()
                .any(|slot| aggregate.counts_rows_binding(*slot))
            {
                folds.push(Fold::Rows);
                continue;
            }
            if aggregate.extra.is_some() {
                return None;
            }
            let at = column(own(aggregate.argument.as_ref()?)?)?;
            folds.push(match (aggregate.function, aggregate.distinct) {
                (AggregateFunction::Count, false) => Fold::Count(at),
                (AggregateFunction::Sum, false) => Fold::Sum(at, MAGNITUDE_NO_SUM_ORDER_OVERFLOWS),
                (AggregateFunction::Avg, false) => {
                    Fold::Sum(at, MAGNITUDE_EVERY_FLOAT_SUM_IS_EXACT)
                }
                (AggregateFunction::Min, _) => Fold::Min(at),
                (AggregateFunction::Max, _) => Fold::Max(at),
                _ => return None,
            });
        }
        Some(Self {
            rel_type,
            source,
            target,
            keys,
            folds,
            tests,
        })
    }
}

pub(crate) struct Labeled(Vec<u64>);

impl Labeled {
    fn holds(&self, node: NodeId) -> bool {
        usize::try_from(node.0 / 64)
            .ok()
            .and_then(|word| self.0.get(word))
            .is_some_and(|word| word & (1 << (node.0 % 64)) != 0)
    }
}

/// A [`RelationshipScan`] with its tokens and label sets looked up, ready to fold any run of
/// relationship chunks.
pub(crate) struct Prepared {
    folds: Vec<Fold>,
    rel_type: Option<Token<RelationshipType>>,
    source: Option<Labeled>,
    target: Option<Labeled>,
    same: bool,
    tokens: Vec<Option<Token<PropertyKey>>>,
    tests: Vec<(usize, Test<i64>)>,
}

/// What [`Prepared::fold`] found in one run of chunks: the rows it kept, and for each fold its
/// partial value and the sum of the magnitudes it added.
pub(crate) struct Partial {
    rows: usize,
    folded: Vec<Folded>,
    magnitudes: Vec<u128>,
}

impl Prepared {
    /// Folds the chunks from `chunks.0` to `chunks.1`, or every chunk with the transaction's own
    /// edits when `chunks` is `None`. [`Halt::Unordered`] means only the row path fixes the
    /// result.
    pub(crate) fn fold<T: ReadTransaction>(
        &self,
        tx: &GraphTx<T>,
        stop: &Stop,
        chunks: Option<(Option<u64>, Option<u64>)>,
    ) -> Result<Partial, Halt> {
        let ticks = first_steps();
        let target = match self.same {
            true => &self.source,
            false => &self.target,
        };
        let ends = self.source.is_some() || target.is_some();
        let mut partial = Partial {
            rows: 0,
            folded: vec![Folded::default(); self.folds.len()],
            magnitudes: vec![0; self.folds.len()],
        };
        let visit = |batch: &RelationshipBatch| {
            let present = batch.present;
            stop.tick(&ticks, present.count_ones())
                .map_err(Halt::Failed)?;
            let kept = match (&self.source, target) {
                (Some(source), Some(target)) => fitting(present, |slot| {
                    source.holds(NodeId(batch.sources[slot]))
                        && target.holds(NodeId(batch.targets[slot]))
                }),
                (Some(source), None) => {
                    fitting(present, |slot| source.holds(NodeId(batch.sources[slot])))
                }
                (None, Some(target)) => {
                    fitting(present, |slot| target.holds(NodeId(batch.targets[slot])))
                }
                (None, None) => present,
            };
            let kept = self.tests.iter().try_fold(kept, |kept, (at, test)| {
                let column = &batch.columns[*at];
                match *test {
                    Test::Null(true) => Ok(kept & !column.held),
                    Test::Null(false) => Ok(kept & column.held),
                    Test::Compares(op, value) => {
                        let held = kept & column.held;
                        if held & !column.integers != 0 {
                            return Err(Halt::Unordered);
                        }
                        Ok(fitting(held, |slot| {
                            let found = column.values[slot];
                            match op {
                                ComparisonOp::Equal => found == value,
                                ComparisonOp::NotEqual => found != value,
                                ComparisonOp::Less => found < value,
                                ComparisonOp::LessEqual => found <= value,
                                ComparisonOp::Greater => found > value,
                                ComparisonOp::GreaterEqual => found >= value,
                            }
                        }))
                    }
                }
            })?;
            partial.rows += kept.count_ones() as usize;
            for ((fold, folded), magnitude) in self
                .folds
                .iter()
                .zip(&mut partial.folded)
                .zip(&mut partial.magnitudes)
            {
                add(*fold, batch, kept, folded, magnitude)?;
            }
            Ok::<(), Halt>(())
        };
        match chunks {
            None => tx.scan_relationships(self.rel_type, ends, &self.tokens, visit)?,
            Some(chunks) => {
                tx.scan_stored_relationships(chunks, self.rel_type, ends, &self.tokens, visit)?;
            }
        }
        Ok(partial)
    }

    /// [`Prepared::fold`] over every chunk, with `None` for a result only the row path fixes.
    pub(crate) fn fold_all<T: ReadTransaction>(
        &self,
        tx: &GraphTx<T>,
        stop: &Stop,
    ) -> Result<Option<Partial>, Error> {
        match self.fold(tx, stop, None) {
            Ok(partial) => Ok(Some(partial)),
            Err(Halt::Unordered) => Ok(None),
            Err(Halt::Failed(error)) => Err(error),
        }
    }

    /// The fold of consecutive runs of chunks from their partial folds in chunk order, or `None`
    /// when the sum of some fold's magnitudes passes its bound, where only the order of the
    /// rows would fix the result.
    pub(crate) fn merge(&self, parts: Vec<Partial>) -> Option<Partial> {
        let mut merged = Partial {
            rows: 0,
            folded: vec![Folded::default(); self.folds.len()],
            magnitudes: vec![0; self.folds.len()],
        };
        for part in parts {
            merged.rows += part.rows;
            for (at, fold) in self.folds.iter().enumerate() {
                let (folded, from) = (&mut merged.folded[at], &part.folded[at]);
                merged.magnitudes[at] += part.magnitudes[at];
                if let Fold::Sum(_, bound) = fold
                    && merged.magnitudes[at] > *bound
                {
                    return None;
                }
                folded.counted += from.counted;
                folded.total += from.total;
                folded.best = match (fold, folded.best, from.best) {
                    (Fold::Min(_), Some(held), Some(found)) => Some(held.min(found)),
                    (Fold::Max(_), Some(held), Some(found)) => Some(held.max(found)),
                    (_, held, found) => held.or(found),
                };
            }
        }
        Some(merged)
    }
}

impl<T: ReadTransaction> Env<'_, T> {
    /// The [`RelationshipScan`] that answers `found` and the aggregating projection with `keys`
    /// and `aggregates` after it, fed by `inputs` rows, or `None` when the clause has another form.
    pub(crate) fn relationship_scan<'q>(
        &self,
        found: &'q MatchClause,
        keys: &[(Expr, Slot)],
        aggregates: &'q [(Aggregate, Slot)],
        inputs: usize,
    ) -> Option<RelationshipScan<'q>> {
        if inputs != 1 || self.check.is_some() || self.morsel.is_some() {
            return None;
        }
        RelationshipScan::of(found, keys, aggregates)
    }

    /// The groups of an aggregating projection over `scan`, or `None` when a value it meets could
    /// make the result depend on the order of the rows, which only the path that matches from
    /// each start node fixes. `run` folds the chunks, as [`Prepared::fold_all`] does.
    pub(crate) fn relationship_groups<'p>(
        &self,
        scan: RelationshipScan<'_>,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        row: &Row,
        run: impl FnOnce(&Prepared) -> Result<Option<Partial>, Error>,
    ) -> Result<Option<Groups<'p>>, Error> {
        let mut groups = self.groups(keys, aggregates);
        let empty = vec![Folded::default(); scan.folds.len()];
        let rel_type = match scan.rel_type {
            Some(name) => match self.rel_type_token(name)? {
                Some(token) => Some(token),
                None => {
                    groups.fold(empty);
                    return Ok(Some(groups));
                }
            },
            None => None,
        };
        if scan.source.is_none()
            && scan.target.is_none()
            && scan.tests.is_empty()
            && scan.folds.iter().all(|fold| matches!(fold, Fold::Rows))
        {
            let count = self.tx.count_relationships(rel_type)?;
            let counted = usize::try_from(count).unwrap_or(usize::MAX);
            let mut folded = empty;
            for fold in &mut folded {
                fold.rows = counted;
                fold.counted = counted;
            }
            groups.fold(folded);
            return Ok(Some(groups));
        }
        let mut tests = Vec::with_capacity(scan.tests.len());
        for (at, test) in scan.tests {
            tests.push((
                at,
                match test {
                    Test::Null(null) => Test::Null(null),
                    Test::Compares(op, value) => match self.eval(value, row) {
                        Ok(Datum::Integer(value)) => Test::Compares(op, value),
                        _ => return Ok(None),
                    },
                },
            ));
        }
        let Some(source) = self.labeled(scan.source)? else {
            groups.fold(empty);
            return Ok(Some(groups));
        };
        let same = scan.target == scan.source;
        let target = match same {
            true => None,
            false => match self.labeled(scan.target)? {
                Some(target) => target,
                None => {
                    groups.fold(empty);
                    return Ok(Some(groups));
                }
            },
        };
        let tokens = scan
            .keys
            .iter()
            .map(|key| self.property_key(key))
            .collect::<Result<Vec<_>, _>>()?;
        let prepared = Prepared {
            folds: scan.folds,
            rel_type,
            source,
            target,
            same,
            tokens,
            tests,
        };
        let Some(partial) = run(&prepared)? else {
            return Ok(None);
        };
        let mut folded = partial.folded;
        for (fold, folded) in prepared.folds.iter().zip(&mut folded) {
            folded.rows = partial.rows;
            if let Fold::Rows = fold {
                folded.counted = partial.rows;
            }
        }
        #[cfg(test)]
        tests::folded();
        groups.fold(folded);
        Ok(Some(groups))
    }

    fn labeled(&self, label: Option<&str>) -> Result<Option<Option<Labeled>>, Error> {
        let Some(label) = label else {
            return Ok(Some(None));
        };
        let Some(token) = self.label_token(label)? else {
            return Ok(None);
        };
        let mut words = Vec::new();
        for node in self.tx.node_ids_with_label(token)? {
            let word = usize::try_from(node.0 / 64).unwrap_or(usize::MAX);
            if words.len() <= word {
                words.resize(word + 1, 0);
            }
            words[word] |= 1 << (node.0 % 64);
        }
        Ok(Some(Some(Labeled(words))))
    }
}

fn fitting(mask: u32, fits: impl Fn(usize) -> bool) -> u32 {
    let mut kept = 0;
    if mask == u32::MAX {
        for slot in 0..CHUNK_SLOTS {
            kept |= u32::from(fits(slot)) << slot;
        }
    } else {
        for slot in slots(mask) {
            kept |= u32::from(fits(slot)) << slot;
        }
    }
    kept
}

fn sum_of(values: impl Iterator<Item = i64>) -> (i128, u128) {
    values.fold((0i128, 0u128), |(total, size), value| {
        (
            total + i128::from(value),
            size + u128::from(value.unsigned_abs()),
        )
    })
}

fn add(
    fold: Fold,
    batch: &RelationshipBatch,
    kept: u32,
    folded: &mut Folded,
    magnitude: &mut u128,
) -> Result<(), Halt> {
    let at = match fold {
        Fold::Rows => return Ok(()),
        Fold::Count(at) => {
            folded.counted += (batch.columns[at].held & kept).count_ones() as usize;
            return Ok(());
        }
        Fold::Sum(at, _) | Fold::Min(at) | Fold::Max(at) => at,
    };
    let column = &batch.columns[at];
    let held = column.held & kept;
    if held & !column.integers != 0 {
        return Err(Halt::Unordered);
    }
    folded.counted += held.count_ones() as usize;
    let values = slots(held).map(|slot| column.values[slot]);
    match fold {
        Fold::Sum(_, bound) => {
            let (total, size) = match held {
                u32::MAX => sum_of(column.values.iter().copied()),
                _ => sum_of(values),
            };
            *magnitude += size;
            if *magnitude > bound {
                return Err(Halt::Unordered);
            }
            folded.total += total as i64;
        }
        Fold::Min(_) => folded.best = values.chain(folded.best).min(),
        Fold::Max(_) => folded.best = values.chain(folded.best).max(),
        Fold::Rows | Fold::Count(_) => {}
    }
    Ok(())
}

#[cfg(test)]
#[path = "relationship_scan.test.rs"]
mod tests;
