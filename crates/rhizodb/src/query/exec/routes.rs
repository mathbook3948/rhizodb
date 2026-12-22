use crate::error::Error;
use crate::query::aggregate::Groups;
use crate::query::eval::Env;
use crate::query::eval::Row;
use crate::query::lookup::IdLookup;
use crate::query::lookup::id_lookups;
use crate::query::matcher::EachMatch;
use crate::query::matcher::counted_nodes;
use crate::query::plan::Aggregate;
use crate::query::plan::Expr;
use crate::query::plan::Items;
use crate::query::plan::MatchClause;
use crate::query::plan::Projection;
use crate::query::plan::ReadClause;
use crate::query::plan::Slot;
use crate::query::relationship_scan::Partial;
use crate::query::relationship_scan::Prepared;
use crate::query::relationship_scan::RelationshipScan;
use crate::query::rows::Rows;
use crate::query::scan::GroupScan;
use crate::query::scan::HopGroupScan;
use crate::query::scan::PlainScan;
use crate::query::scan::ScanPlan;
use crate::storage::ReadTransaction;

/// The label whose nodes `found` counts, or none for every node, when the aggregates only count
/// the rows of a match that reads nothing but the count of those nodes.
pub(crate) fn counted_label<'q>(
    found: &'q MatchClause,
    keys: &[(Expr, Slot)],
    aggregates: &[(Aggregate, Slot)],
) -> Option<Option<&'q str>> {
    let (slot, label) = counted_nodes(found)?;
    (keys.is_empty()
        && aggregates
            .iter()
            .all(|(aggregate, _)| aggregate.counts_rows_binding(slot)))
    .then_some(label)
}

/// How [`Env::read_clauses_at`] applies the clauses at a point of a pipeline. Every way but
/// the last applies more than the first clause or reads it in a way of its own form.
pub(crate) enum ReadRoute<'q> {
    /// A match and the aggregating projection after it, which gathers its groups as
    /// [`Env::group_route`] says.
    Groups {
        found: &'q MatchClause,
        projection: &'q Projection,
        keys: &'q [(Expr, Slot)],
        aggregates: &'q [(Aggregate, Slot)],
        finals: &'q [(Expr, Slot)],
    },
    /// A node scan of a match fed straight into the plain projection after it.
    ScanProject(Box<PlainScan<'q>>),
    /// A node scan of a match that tests the columns its filter reads.
    ScanMatch(Box<ScanPlan<'q>>),
    /// The first this many clauses, which pass on rows one at a time.
    Stream(usize),
    /// `UNWIND` and the ID lookups after it, read for every item at once. When a value met is
    /// not of a form a lookup reads, `UNWIND` runs on its own.
    UnwindLookups {
        expr: &'q Expr,
        slot: Slot,
        lookups: Vec<IdLookup<'q>>,
    },
    /// The first clause on its own.
    Apply,
}

impl ReadRoute<'_> {
    /// The name `EXPLAIN` gives this way of applying clauses.
    pub(crate) fn operator(&self) -> &'static str {
        match self {
            Self::Groups { .. } => "Aggregate",
            Self::ScanProject(_) => "NodeScanProject",
            Self::ScanMatch(_) => "NodeScan",
            Self::Stream(_) => "Stream",
            Self::UnwindLookups { .. } => "UnwindLookup",
            Self::Apply => "Apply",
        }
    }
}

/// How the groups of an aggregating projection over a match are gathered, each way but the last
/// answering only matches of its own form.
pub(crate) enum GroupRoute<'p, 'q> {
    /// Counting the nodes with a label, or every node, from what commits keep.
    CountedNodes(Option<&'q str>),
    /// Folding relationship chunks in ID order, or matching from each start node when a value
    /// met could make the result depend on order.
    RelationshipChunks(RelationshipScan<'q>),
    /// Scanning the start nodes' columns.
    NodeScan(GroupScan<'p, 'q>),
    /// Scanning the start nodes' columns and reading the one hop from each.
    HopScan(HopGroupScan<'p, 'q>),
    /// Matching from each input row and adding each match.
    EachMatch,
}

impl GroupRoute<'_, '_> {
    /// The name `EXPLAIN` gives this way of gathering groups.
    pub(crate) fn operator(&self) -> &'static str {
        match self {
            Self::CountedNodes(_) => "NodeCount",
            Self::RelationshipChunks(_) => "RelationshipChunkAggregate",
            Self::NodeScan(_) => "NodeScanAggregate",
            Self::HopScan(_) => "HopScanAggregate",
            Self::EachMatch => "MatchAggregate",
        }
    }
}

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// How [`Env::read_clauses_at`] applies the first of `clauses` and the clauses after it
    /// that it feeds without collecting rows, given what [`Env::streamed`] gives for `clauses`.
    /// `clauses` holds at least one clause.
    #[inline(always)]
    pub(crate) fn read_route<'q>(
        &self,
        clauses: &[&'q ReadClause],
        streamed: Option<usize>,
    ) -> Result<ReadRoute<'q>, Error> {
        match clauses.first() {
            Some(ReadClause::Match(_) | ReadClause::Unwind { .. }) => {
                self.fused_route(clauses, streamed)
            }
            _ => Ok(match streamed.filter(|count| *count > 1) {
                Some(count) => ReadRoute::Stream(count),
                None => ReadRoute::Apply,
            }),
        }
    }

    /// [`Env::read_route`] when `clauses` begins with a match or an `UNWIND`, the only clauses
    /// that begin a way of their own.
    pub(crate) fn fused_route<'q>(
        &self,
        clauses: &[&'q ReadClause],
        streamed: Option<usize>,
    ) -> Result<ReadRoute<'q>, Error> {
        let (Some(&clause), next) = (clauses.first(), clauses.get(1).copied()) else {
            return Ok(ReadRoute::Apply);
        };
        if let (ReadClause::Match(found), Some(ReadClause::Project(projection))) = (clause, next)
            && !found.optional
            && let Items::Aggregate {
                keys,
                aggregates,
                finals,
            } = &projection.items
        {
            return Ok(ReadRoute::Groups {
                found,
                projection,
                keys,
                aggregates,
                finals,
            });
        }
        if let ReadClause::Match(found) = clause
            && let Some(scan) = self.node_scan(found)?
        {
            if let Some(ReadClause::Project(projection)) = next
                && streamed.is_none_or(|count| count <= 2)
                && let Some(plan) = self.plain_scan(scan, found, projection)?
            {
                return Ok(ReadRoute::ScanProject(Box::new(plan)));
            }
            if streamed.is_none()
                && let Some(plan) = self.scan_plan(scan, found)?
            {
                return Ok(ReadRoute::ScanMatch(Box::new(plan)));
            }
        }
        if let Some(count) = streamed.filter(|count| *count > 1) {
            return Ok(ReadRoute::Stream(count));
        }
        if let ReadClause::Unwind { expr, slot } = clause
            && self.streams()
        {
            let lookups = id_lookups(clauses[1..].iter().copied());
            if !lookups.is_empty() {
                return Ok(ReadRoute::UnwindLookups {
                    expr,
                    slot: *slot,
                    lookups,
                });
            }
        }
        Ok(ReadRoute::Apply)
    }

    /// What [`Env::read_clauses_at`] gives for a match and the aggregating projection after it
    /// when a scan of relationship chunks answers them, or `None` when it does not.
    /// `run` folds the relationship chunks, as [`Prepared::fold_all`] does.
    pub(crate) fn relationship_clauses(
        &self,
        clauses: &[&ReadClause],
        rows: &[Row],
        run: impl FnOnce(&Prepared) -> Result<Option<Partial>, Error>,
    ) -> Result<Option<(Rows, usize)>, Error> {
        let (Some(ReadClause::Match(found)), Some(ReadClause::Project(projection))) =
            (clauses.first(), clauses.get(1))
        else {
            return Ok(None);
        };
        let Items::Aggregate {
            keys,
            aggregates,
            finals,
        } = &projection.items
        else {
            return Ok(None);
        };
        let Some(scan) = self.relationship_scan(found, keys, aggregates, rows.len()) else {
            return Ok(None);
        };
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let Some(groups) = self.relationship_groups(scan, keys, aggregates, row, run)? else {
            return Ok(None);
        };
        let rows = groups.finish(self, finals)?;
        Ok(Some((self.arrange(projection, rows)?, 2)))
    }

    /// How [`Env::match_groups`] gathers the groups of the aggregating projection with `keys`
    /// and `aggregates` over the matches of `found` from `inputs` rows.
    pub(crate) fn group_route<'p, 'q>(
        &self,
        found: &'q MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        inputs: usize,
    ) -> Result<GroupRoute<'p, 'q>, Error>
    where
        'p: 'q,
    {
        if let Some(label) = counted_label(found, keys, aggregates) {
            return Ok(GroupRoute::CountedNodes(label));
        }
        if let Some(scan) = self.relationship_scan(found, keys, aggregates, inputs) {
            return Ok(GroupRoute::RelationshipChunks(scan));
        }
        self.scanned_group_route(found, keys, aggregates)
    }

    /// [`Env::group_route`] past the ways that answer the groups without matching: a scan of
    /// the start nodes, or of them and one hop, else each match. A fold of relationship chunks
    /// that meets a value it cannot fold in any order goes on this way.
    pub(crate) fn scanned_group_route<'p, 'q>(
        &self,
        found: &'q MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
    ) -> Result<GroupRoute<'p, 'q>, Error>
    where
        'p: 'q,
    {
        if let Some(scan) = self.node_scan(found)?
            && let Some(plan) = self.group_scan(scan, found, keys, aggregates)?
        {
            return Ok(GroupRoute::NodeScan(plan));
        }
        if let Some(plan) = self.hop_group_scan(found, keys, aggregates)? {
            return Ok(GroupRoute::HopScan(plan));
        }
        Ok(GroupRoute::EachMatch)
    }

    /// The groups of the aggregating projection with `keys` and `aggregates` over the matches of
    /// `found` from each of `rows`.
    pub(crate) fn match_groups<'p>(
        &self,
        found: &MatchClause,
        keys: &'p [(Expr, Slot)],
        aggregates: &'p [(Aggregate, Slot)],
        rows: &[Row],
    ) -> Result<Groups<'p>, Error> {
        let mut route = self.group_route(found, keys, aggregates, rows.len())?;
        #[cfg(test)]
        let chosen = route.operator();
        if let GroupRoute::RelationshipChunks(scan) = route {
            if let Some(row) = rows.first()
                && let Some(groups) =
                    self.relationship_groups(scan, keys, aggregates, row, |prepared| {
                        prepared.fold_all(self.tx, &self.now.stop)
                    })?
            {
                #[cfg(test)]
                crate::query::explain::taken(chosen);
                return Ok(groups);
            }
            route = self.scanned_group_route(found, keys, aggregates)?;
        }
        #[cfg(test)]
        crate::query::explain::taken(route.operator());
        match route {
            GroupRoute::CountedNodes(label) => {
                let mut groups = self.groups(keys, aggregates);
                let count = match label {
                    None => self.tx.count_nodes()?,
                    Some(label) => match self.label_token(label)? {
                        Some(label) => self.tx.count_nodes_with_label(label)?,
                        None => 0,
                    },
                };
                let count = usize::try_from(count).unwrap_or(usize::MAX);
                groups.count_rows(count.saturating_mul(rows.len()));
                return Ok(groups);
            }
            GroupRoute::NodeScan(plan) => return self.scan_groups(plan, rows),
            GroupRoute::HopScan(plan) => return self.hop_groups(plan, rows),
            GroupRoute::RelationshipChunks(_) | GroupRoute::EachMatch => {}
        }
        let mut groups = self.groups(keys, aggregates);
        let mut each = EachMatch::new(|matched: &Row| {
            let keep = match &found.filter {
                Some(filter) => self.predicate(filter, matched)?,
                None => true,
            };
            if keep {
                groups.add(self, matched)?;
            }
            Ok(())
        });
        for row in self.walk(rows) {
            self.match_patterns(&found.patterns, row?, &mut each)?;
        }
        Ok(groups)
    }
}
