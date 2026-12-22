use std::sync::Arc;
use std::sync::OnceLock;

use crate::gql::ast::BinaryOp;
use crate::gql::ast::ComparisonOp;
use crate::gql::ast::Direction;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::NormalForm;
use crate::gql::ast::OnError;
use crate::gql::ast::PropertyName;
use crate::gql::ast::Quantifier;
use crate::gql::ast::SchemaIndex;
use crate::gql::ast::Selector;
use crate::gql::ast::SortDirection;
use crate::gql::ast::TypeExpr;
use crate::gql::ast::UnionKind;
use crate::gql::ast::ValueType;
use crate::graph::Bound;
use crate::procedure::Procedure;
use crate::procedure::Signature;

use super::builtin::Builtin;
use super::builtin::Search;
use super::datum::Datum;
use super::eval::Tokens;
use super::functions::Function;
use super::rows::Rows;

/// The index of a variable's value in a row. Every row of a query has one entry per slot.
pub(crate) type Slot = usize;

/// A bound query: read-only plans can only hold read clauses, so they run on a read transaction.
#[derive(Clone, Debug)]
pub(crate) enum Plan {
    ReadOnly(Arc<Program<ReadClause>>),
    Updating(Arc<Program<Clause>>),
}

impl Plan {
    /// The names of the parameters the query reads, in the order it first reads them.
    pub(crate) fn parameters(&self) -> &[String] {
        match self {
            Self::ReadOnly(program) => &program.parameters,
            Self::Updating(program) => &program.parameters,
        }
    }
}

/// One or more pipelines whose results are concatenated, as `UNION` does.
#[derive(Clone, Debug)]
pub(crate) struct Program<C> {
    pub(crate) parts: Vec<Pipeline<C>>,
    pub(crate) combine: UnionKind,
    pub(crate) columns: Vec<String>,
    pub(crate) slot_count: usize,
    /// The unconditionally evaluated expressions that read no row, no parameter, and match no
    /// pattern. Each is evaluated once before the first clause runs, so a type error in the
    /// query text is reported whatever the data.
    pub(crate) closed: Vec<Expr>,
    /// The names of the parameters the query reads, in the order it first reads them.
    pub(crate) parameters: Vec<String>,
    /// Whether the query calls a procedure the host registered, which then runs on the thread
    /// that runs the query.
    pub(crate) calls_host: bool,
    /// Per slot, what every value it holds is known to be.
    pub(crate) holds: Vec<Holds>,
    /// The committed tokens of the names the program reads, as its runs find them.
    pub(crate) tokens: Tokens,
    /// Whether `EXPLAIN` asks to describe how the program runs instead of running it.
    pub(crate) explain: bool,
    /// Whether a clause of its one part is a `CALL { ... } IN TRANSACTIONS`.
    pub(crate) batched: bool,
    /// For a conditional query, the condition of each of its parts but an `ELSE` part, which
    /// is last; only the part the first true condition picks runs, or else the `ELSE` part.
    pub(crate) conditions: Option<Vec<Expr>>,
}

/// What every value a slot holds is known to be, from the one binding that writes it. Every
/// binding has a slot of its own, so the clause that binds a slot decides this for every row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Holds {
    #[default]
    Any,
    /// A graph element or null: a node or single relationship a pattern binds.
    Element,
    /// An integer or null: an item of `UNWIND` over `range()` or over a list of integers, or a
    /// `count()`.
    Integer,
}

/// Clauses applied in order to the rows, then the slots read out as the result columns.
#[derive(Clone, Debug)]
pub(crate) struct Pipeline<C> {
    pub(crate) clauses: Vec<C>,
    pub(crate) output: Vec<Slot>,
}

#[derive(Clone, Debug)]
pub(crate) enum Clause {
    Read(ReadClause),
    Update(UpdateClause),
}

#[derive(Clone, Debug)]
pub(crate) enum ReadClause {
    Match(MatchClause),
    Unwind {
        expr: Expr,
        slot: Slot,
    },
    Project(Box<Projection>),
    Call(Box<CallClause>),
    /// Keeps the rows for which the condition is true.
    Filter(Expr),
    /// Extends each row with the value of each expression in its slot.
    Let(Vec<(Expr, Slot)>),
    CallSubquery(Box<CallSubquery<ReadClause>>),
}

/// `CALL { ... }`: runs every branch from each row and extends the row with each row the
/// branches return, in `outputs`. Without `outputs`, the branches end without `RETURN` and each
/// row is kept once.
///
/// A statement after `NEXT` is a `table` call instead: every branch runs once on all the rows,
/// and the rows the branches return, in `outputs`, replace them. Without `outputs` they become
/// one row.
#[derive(Clone, Debug)]
pub(crate) struct CallSubquery<C> {
    pub(crate) optional: bool,
    pub(crate) table: bool,
    pub(crate) combine: UnionKind,
    pub(crate) branches: Vec<Pipeline<C>>,
    pub(crate) outputs: Vec<Slot>,
    /// How `IN TRANSACTIONS` runs the call, or `None` without it.
    pub(crate) batch: Option<Batch>,
    /// For a conditional query, the condition of each branch, which reads the incoming row. A
    /// row runs only the first branch whose condition holds, or the branch after the last
    /// condition, the `ELSE` query, when none does and there is one.
    pub(crate) conditions: Option<Vec<Expr>>,
}

/// How `CALL { ... } IN TRANSACTIONS` runs its query in transactions of their own.
#[derive(Clone, Debug)]
pub(crate) struct Batch {
    /// How many input rows each transaction takes, which reads no row.
    pub(crate) rows: Expr,
    /// How many transactions `CONCURRENT` lets run at once, which reads no row; they run one
    /// after another all the same.
    pub(crate) concurrency: Option<Expr>,
    /// What the query does with a failed transaction once it is no longer retried.
    pub(crate) on_error: OnError,
    /// For `ON ERROR RETRY`, how many seconds a transaction that fails for a transient reason
    /// is retried for, which reads no row.
    pub(crate) retry: Option<Expr>,
    /// The slot that `REPORT STATUS AS` binds to the status of each row's transaction.
    pub(crate) status: Option<Slot>,
}

#[derive(Clone, Debug)]
pub(crate) enum UpdateClause {
    Create(Vec<PatternPart>),
    Merge(Box<MergeClause>),
    Set(Vec<SetAction>),
    Remove(Vec<RemoveAction>),
    Delete {
        detach: bool,
        targets: Vec<Expr>,
        retain: bool,
    },
    /// A `CALL { ... }` whose query updates the graph.
    CallSubquery(Box<CallSubquery<Clause>>),
    /// A command that creates or drops an index, the whole query on its own.
    Schema(Box<SchemaAction>),
}

/// What a schema command does. `name` gives a string, and `options` a map or null.
#[derive(Clone, Debug)]
pub(crate) enum SchemaAction {
    Create {
        name: Expr,
        if_not_exists: bool,
        kind: SchemaIndex,
        relationship: bool,
        target: String,
        properties: Vec<String>,
        options: Option<Expr>,
    },
    Drop {
        name: Expr,
        constraint: bool,
        if_exists: bool,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct MatchClause {
    pub(crate) optional: bool,
    pub(crate) patterns: Vec<PatternPart>,
    pub(crate) filter: Option<Expr>,
    /// Slots the clause binds, set to null when an optional match finds nothing.
    pub(crate) introduced: Vec<Slot>,
    pub(crate) by_id: Option<Box<IdStart>>,
}

/// How a match of one pattern part runs when the ID lookup of its start node succeeds: `value`
/// gives the ID, and `clause` matches from that node, bound, with the equality that the lookup
/// served read as true.
#[derive(Clone, Debug)]
pub(crate) struct IdStart {
    pub(crate) value: Expr,
    pub(crate) clause: MatchClause,
}

impl IdStart {
    /// The slot of the node the lookup binds when the node alone is the match: one node pattern
    /// with no labels or properties, which binds no path.
    pub(crate) fn lone_node(&self) -> Option<Slot> {
        match self.clause.patterns.as_slice() {
            [part]
                if part.steps.is_empty()
                    && part.path.is_none()
                    && part.start.labels.is_none()
                    && part.start.properties.is_none() =>
            {
                Some(part.start.slot)
            }
            _ => None,
        }
    }
}

/// A procedure call. Each row gets one row per result, with output `index` of the result in
/// `slot` for every `(index, slot)` of `yields`. A procedure without outputs keeps each row once.
#[derive(Clone, Debug)]
pub(crate) struct CallClause {
    pub(crate) callee: Callee,
    pub(crate) args: Vec<Expr>,
    pub(crate) yields: Vec<(usize, Slot)>,
    pub(crate) filter: Option<Expr>,
}

/// The procedure a `CALL` runs: one the host registered, or one the engine provides.
#[derive(Clone, Debug)]
pub(crate) enum Callee {
    Host(Arc<Procedure>),
    Builtin(Builtin),
    /// The vector search of a `SEARCH` with a `WHERE`, which takes the arguments and gives the
    /// outputs of `search`.
    Filtered(Box<FilteredSearch>),
    /// `SHOW FUNCTIONS` or `SHOW PROCEDURES`, whose rows the binder lists once for the plan.
    Listed(Arc<Listed>),
}

/// The rows a `SHOW` command gives whatever the graph holds, with the procedure whose outputs
/// are their columns.
#[derive(Debug)]
pub(crate) struct Listed {
    pub(crate) signature: &'static Signature,
    pub(crate) rows: Rows,
}

impl Callee {
    pub(crate) fn signature(&self) -> &Signature {
        match self {
            Self::Host(procedure) => &procedure.signature,
            Self::Builtin(builtin) => builtin.signature(),
            Self::Filtered(filtered) => filtered.search.signature(),
            Self::Listed(listed) => listed.signature,
        }
    }
}

/// A vector search that keeps the elements for which `filter` is true, read with the element in
/// `slot`, and gives the best of them up to its limit.
#[derive(Clone, Debug)]
pub(crate) struct FilteredSearch {
    pub(crate) search: Search,
    pub(crate) slot: Slot,
    pub(crate) filter: Expr,
}

#[derive(Clone, Debug)]
pub(crate) struct MergeClause {
    pub(crate) pattern: PatternPart,
    pub(crate) on_create: Vec<SetAction>,
    pub(crate) on_match: Vec<SetAction>,
}

/// A pattern in the order a match walks it. `start` is the node the match begins at, and the
/// first `left` steps walk from it toward the pattern's leftmost node, each with its direction
/// flipped. The steps after them walk from `start` again toward the rightmost node.
#[derive(Clone, Debug)]
pub(crate) struct PatternPart {
    pub(crate) path: Option<Slot>,
    /// Set when the part keeps only the shortest of its matches between each two end nodes, in
    /// which case it has one step, of a variable-length relationship.
    pub(crate) selector: Option<Selector>,
    pub(crate) start: NodePattern,
    pub(crate) steps: Vec<Step>,
    pub(crate) left: usize,
    /// Ways to find the start nodes without reading every node of the label, tried in order.
    pub(crate) seeks: Vec<Seek>,
    /// Each other node that an ID or index lookup may serve, which the match picks from when
    /// it runs.
    pub(crate) others: Vec<Other>,
    /// The conjuncts of the clause's `WHERE` that a match of this part settles, since they read
    /// something it binds and nothing a later part binds, besides those in `repeats`. The first
    /// part also takes those that read nothing the clause binds, and the last part takes none,
    /// as the clause tests its whole `WHERE` on each match.
    pub(crate) settles: Vec<Expr>,
    /// Set when the part matches the same nodes after every match of the parts before it.
    pub(crate) repeats: Option<Repeats>,
    /// Set when equalities tie properties of the start node to values that differ from row to
    /// row, so a table of those properties finds the start nodes when no index does.
    pub(crate) join: Option<Box<Join>>,
}

/// Another node of a [`PatternPart`] that a match may begin at.
#[derive(Clone, Debug)]
pub(crate) struct Other {
    /// The pattern begun at the node, cut after its first step, with the seeks of that start.
    /// A lookup of the start reads no more of the pattern.
    pub(crate) head: PatternPart,
    /// How many steps lie between the pattern's leftmost node and the node.
    pub(crate) at: usize,
    /// The whole pattern begun at the node, made when a match first begins there, so that a
    /// pattern does not hold a copy of itself for each node a lookup may serve.
    pub(crate) walk: OnceLock<Box<PatternPart>>,
}

/// The equalities a [`PatternPart`] joins its start node by, and everything else the clause
/// evaluates once the part has a start node, which must not fail on a node that a lookup skips.
#[derive(Clone, Debug, Default)]
pub(crate) struct Join {
    /// Each property of the start node, and which of `given` it equals in every match.
    pub(crate) keys: Vec<(String, usize)>,
    /// What gives the same value or error for every start node of the part.
    pub(crate) given: Vec<Operand>,
    /// What may differ from one start node to the next.
    pub(crate) varying: Vec<Operand>,
}

/// An expression that a [`Join`] looks at, and whether it is read as a condition, which fails
/// on a value that is neither a boolean nor null.
#[derive(Clone, Debug)]
pub(crate) struct Operand {
    pub(crate) expr: Expr,
    pub(crate) condition: bool,
}

/// A pattern part that matches the same nodes after every match of the parts before it: a
/// lone node pattern after the first part whose labels and properties read nothing the clause
/// binds.
#[derive(Clone, Debug)]
pub(crate) struct Repeats {
    /// The conjuncts of the clause's `WHERE` that read the part's node and nothing else the
    /// clause binds.
    pub(crate) alone: Vec<Expr>,
    /// Whether a lookup of the part reads something the clause binds, so its nodes repeat only
    /// while no index serves a lookup.
    pub(crate) unless_sought: bool,
}

/// Conditions that every match puts on one value of the start node or of the first
/// relationship, which an ID lookup or a property index turns into the start nodes to try.
#[derive(Clone, Debug)]
pub(crate) struct Seek {
    pub(crate) element: SeekElement,
    pub(crate) key: SeekKey,
    /// Each holds for every match, and none reads a variable that the pattern part or a later
    /// one binds.
    pub(crate) tests: Vec<SeekTest>,
    /// Whether the first test is the equality of the pattern's property map entry for the key.
    pub(crate) map_entry: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeekElement {
    Start,
    FirstRelationship,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SeekKey {
    Id,
    Property(String),
}

#[derive(Clone, Debug)]
pub(crate) enum SeekTest {
    /// The value equals the expression.
    Equal(Expr),
    /// The value equals an item of the list the expression gives.
    In(Expr),
    /// The value compares to the expression as the bound says.
    Compare(Bound, Expr),
}

#[derive(Clone, Debug)]
pub(crate) struct Step {
    pub(crate) relationship: RelationshipPattern,
    pub(crate) node: NodePattern,
}

/// `bound` means the slot already holds this element when the pattern element is reached.
#[derive(Clone, Debug)]
pub(crate) struct NodePattern {
    pub(crate) slot: Slot,
    pub(crate) bound: bool,
    /// In a pattern that creates, `None` or a label set.
    pub(crate) labels: Option<Labels>,
    pub(crate) properties: Option<Expr>,
}

#[derive(Clone, Debug)]
pub(crate) struct RelationshipPattern {
    pub(crate) slot: Slot,
    pub(crate) bound: bool,
    /// Set when no variable names the relationship, so nothing reads its slot.
    pub(crate) anonymous: bool,
    /// In a pattern that creates, a single name or dynamic label.
    pub(crate) labels: Option<Labels>,
    pub(crate) direction: Direction,
    pub(crate) length: Option<Hops>,
    /// Set on a variable-length relationship when each node its walks end at is given once,
    /// since nothing tells two walks to the same node apart.
    pub(crate) distinct_ends: bool,
    pub(crate) properties: Option<Expr>,
    /// The nodes around each relationship of a quantified path pattern.
    pub(crate) group: Option<Box<Group>>,
}

/// What each repetition of a quantified path pattern checks: the node it leaves from, `near`,
/// and the node it reaches, `far`, each bound to its own slot while the repetition is checked,
/// and the repetition's `WHERE`, which reads those slots and `relationship`.
#[derive(Clone, Debug)]
pub(crate) struct Group {
    pub(crate) near: NodePattern,
    pub(crate) far: NodePattern,
    pub(crate) relationship: Slot,
    pub(crate) filter: Option<Expr>,
    /// The slot of the variable that lists the `near` nodes of the repetitions, if any.
    pub(crate) near_list: Option<Slot>,
    /// The slot of the variable that lists the `far` nodes of the repetitions, if any.
    pub(crate) far_list: Option<Slot>,
}

/// Bounds of a variable-length relationship. `max` of `None` is unbounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Hops {
    pub(crate) min: u64,
    pub(crate) max: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) enum SetAction {
    Property {
        target: Expr,
        key: PropertyName<Expr>,
        value: Expr,
    },
    Properties {
        target: Slot,
        value: Expr,
        replace: bool,
    },
    Labels {
        target: Slot,
        labels: LabelSet,
    },
}

#[derive(Clone, Debug)]
pub(crate) enum RemoveAction {
    Property {
        target: Expr,
        key: PropertyName<Expr>,
    },
    Labels {
        target: Slot,
        labels: LabelSet,
    },
}

/// A label expression of a query's plan, whose dynamic labels hold bound expressions.
pub(crate) type Labels = LabelExpr<Expr>;

/// The labels a node is created with, or that `SET` or `REMOVE` give or take: those the query
/// names, and those the strings or lists of strings that its dynamic labels give.
#[derive(Clone, Debug, Default)]
pub(crate) struct LabelSet {
    pub(crate) names: Vec<String>,
    pub(crate) dynamic: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub(crate) struct Projection {
    pub(crate) items: Items,
    pub(crate) distinct: bool,
    /// The slots that make up the projected row, for `DISTINCT` and for `UNION`.
    pub(crate) outputs: Vec<Slot>,
    pub(crate) order_by: Vec<(Expr, SortDirection)>,
    pub(crate) skip: Option<Expr>,
    pub(crate) limit: Option<Expr>,
    pub(crate) filter: Option<Expr>,
}

#[derive(Clone, Debug)]
pub(crate) enum Items {
    /// Each row is extended with the projected values.
    Plain(Vec<(Expr, Slot)>),
    /// Rows are grouped by `keys`, each group yields one row with the aggregates filled in,
    /// then `finals` are computed from the key and aggregate slots.
    Aggregate {
        keys: Vec<(Expr, Slot)>,
        aggregates: Vec<(Aggregate, Slot)>,
        finals: Vec<(Expr, Slot)>,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Aggregate {
    pub(crate) function: AggregateFunction,
    pub(crate) distinct: bool,
    /// `None` only for `count(*)`.
    pub(crate) argument: Option<Expr>,
    pub(crate) extra: Option<Expr>,
}

impl Aggregate {
    /// Whether the aggregate counts rows in which `slot` is never null: `count(*)`, or
    /// `count(x)` without `DISTINCT` when `x` is that slot.
    pub(crate) fn counts_rows_binding(&self, slot: Slot) -> bool {
        self.function == AggregateFunction::Count
            && !self.distinct
            && match &self.argument {
                None => true,
                Some(Expr::Slot(held)) => *held == slot,
                Some(_) => false,
            }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Collect,
    StDev,
    StDevP,
    PercentileCont,
    PercentileDisc,
}

#[derive(Clone, Debug)]
pub(crate) enum Expr {
    Constant(Datum),
    /// The value of the supplied parameter that [`Program::parameters`] names at this index. It
    /// is data, not query text, so it never makes an expression closed.
    Parameter(usize),
    Slot(Slot),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    MapProjection(Box<MapProjection>),
    Property(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>),
    HasLabels(Box<Expr>, Labels),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    UnaryPlus(Box<Expr>),
    Binary(BinaryOp, Box<Expr>, Box<Expr>),
    /// Arithmetic or concatenating operators of one precedence, applied from the left. It holds
    /// at least two operators, so a chain of any length nests no deeper than one.
    Chain(Box<Expr>, Vec<(BinaryOp, Expr)>),
    Comparison(Box<Expr>, Vec<(ComparisonOp, Expr)>),
    IsNull {
        operand: Box<Expr>,
        negated: bool,
    },
    Call(Function, Vec<Expr>),
    /// `coalesce(...)`: the first argument that is not null. No argument after it is evaluated.
    Coalesce(Vec<Expr>),
    /// An aggregate argument that no row can change, checked against the types the aggregate takes.
    Admit(AggregateFunction, Box<Expr>),
    Case(Box<Case>),
    ListComprehension(Box<ListComprehension>),
    Quantified(Box<Quantified>),
    /// A pattern used as a predicate: true when it matches at least once.
    Exists(Box<PatternQuery>),
    /// `COUNT { pattern }`: how many times the patterns match.
    CountMatches(Box<PatternQuery>),
    /// `EXISTS`, `COUNT`, or `COLLECT` over the rows the clauses give from the current row.
    Subquery(SubqueryKind, Vec<ReadClause>),
    Reduce(Box<Reduce>),
    /// `[pattern WHERE filter | projection]`: one value per match.
    PatternComprehension(Box<PatternQuery>, Box<Expr>),
    /// Whether the value belongs to one of the types.
    Typed(Box<Expr>, Box<TypeExpr>),
    /// `CAST(value AS type)`.
    Cast(Box<Expr>, Box<ValueType>),
    /// `IS TRUE`, `IS FALSE`, or `IS UNKNOWN` as `None`, of a boolean or null.
    Truth(Box<Expr>, Option<bool>),
    /// `IS form NORMALIZED`, null for null.
    Normalized(Box<Expr>, NormalForm),
    /// `IS DISTINCT FROM`, which treats two nulls as the same and never gives null.
    Distinct(Box<Expr>, Box<Expr>),
}

/// `variable {...}`: null when `base` is null, and otherwise a map of the entries in order, where
/// an entry without a key is `properties(base)`, whose entries all go in.
#[derive(Clone, Debug)]
pub(crate) struct MapProjection {
    pub(crate) base: Expr,
    pub(crate) items: Vec<(Option<String>, Expr)>,
}

impl MapProjection {
    /// The values of the entries, which are evaluated only when the base is not null.
    pub(crate) fn values(&self) -> impl Iterator<Item = &Expr> {
        self.items.iter().map(|(_, value)| value)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Case {
    pub(crate) scrutinee: Option<Expr>,
    pub(crate) branches: Vec<(Expr, Expr)>,
    pub(crate) otherwise: Option<Expr>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum SubqueryKind {
    Exists,
    Count,
    /// The values of this slot, one per row.
    Collect(Slot),
    /// The value of this slot in the one row, or null without rows.
    Value(Slot),
}

#[derive(Clone, Debug)]
pub(crate) struct Reduce {
    pub(crate) accumulator: Slot,
    pub(crate) init: Expr,
    pub(crate) slot: Slot,
    pub(crate) source: Expr,
    pub(crate) body: Expr,
    /// The predicate of `allReduce`, which each accumulated value must satisfy.
    pub(crate) predicate: Option<Expr>,
}

#[derive(Clone, Debug)]
pub(crate) struct ListComprehension {
    pub(crate) slot: Slot,
    pub(crate) source: Expr,
    pub(crate) filter: Option<Expr>,
    pub(crate) projection: Option<Expr>,
}

#[derive(Clone, Debug)]
pub(crate) struct Quantified {
    pub(crate) quantifier: Quantifier,
    pub(crate) slot: Slot,
    pub(crate) source: Expr,
    pub(crate) predicate: Expr,
}

/// Patterns matched from the current row inside an expression.
#[derive(Clone, Debug)]
pub(crate) struct PatternQuery {
    pub(crate) patterns: Vec<PatternPart>,
    pub(crate) filter: Option<Expr>,
}

impl Plan {
    /// Whether `EXPLAIN` asks to describe how the plan runs instead of running it.
    pub(crate) fn explains(&self) -> bool {
        match self {
            Self::ReadOnly(program) => program.explain,
            Self::Updating(program) => program.explain,
        }
    }
}
