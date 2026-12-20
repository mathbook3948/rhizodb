use std::fmt;

use crate::vector::CoordinateType;
use crate::vector::Vector;

/// An identifier: a variable, label, relationship type, property key, or parameter name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Name(pub String);

impl Name {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }
}

/// A byte range in the query text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Span {
    pub start: usize,
    pub end: usize,
}

/// A query, which `EXPLAIN` asks to describe instead of run.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Statement {
    pub explain: bool,
    pub query: Query,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Query {
    Single(SingleQuery),
    Union(Union),
    /// Statements joined by `NEXT`, each fed the rows the one before it returns. Holds two or
    /// more blocks, none of them a `Next`, and the first block has no `YIELD`.
    Next(Vec<Block>),
    /// `WHEN condition THEN query ... [ELSE query]`, which runs the first query whose condition
    /// holds, or the `ELSE` query when none does.
    When(Box<When>),
}

/// The branches of a conditional query. `branches` is never empty.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct When {
    pub branches: Vec<(Expr, SingleQuery)>,
    pub otherwise: Option<SingleQuery>,
}

impl When {
    /// The query of each branch, the `ELSE` query last.
    pub(crate) fn queries(&self) -> impl Iterator<Item = &SingleQuery> {
        self.branches
            .iter()
            .map(|(_, query)| query)
            .chain(&self.otherwise)
    }
}

/// One statement of a `NEXT` chain: `NEXT YIELD a, b query`, where `yields` is `None` without
/// `YIELD`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Block {
    pub yields: Option<Vec<Name>>,
    pub query: Query,
}

/// Two or more single queries joined by one set operator.
///
/// `rest` is never empty. Mixing operators, or `UNION` and `UNION ALL`, is a syntax error.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Union {
    pub kind: UnionKind,
    pub first: SingleQuery,
    pub rest: Vec<SingleQuery>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UnionKind {
    Distinct,
    All,
    /// The rows of the first operand that the second lacks, as a multiset with `ALL`.
    Except {
        all: bool,
    },
    /// The rows in both operands, as a multiset with `ALL`.
    Intersect {
        all: bool,
    },
    /// The first operand's rows, or the second's when the first gives none.
    Otherwise,
}

/// Clauses in source order. Never empty.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SingleQuery {
    pub clauses: Vec<Clause>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Clause {
    Match(Match),
    Merge(Merge),
    /// `INSERT` and Cypher's `CREATE`.
    Insert(Vec<PatternPart>),
    With(With),
    Return(Projection),
    Unwind(Unwind),
    Set(Vec<SetItem>),
    Remove(Vec<RemoveItem>),
    Delete(Delete),
    Call(Call),
    /// `FILTER condition` or `FILTER WHERE condition`.
    Filter(Expr),
    /// `LET a = value, b = value`. Never empty.
    Let(Vec<(Name, Expr)>),
    CallSubquery(Box<CallSubquery>),
    /// `FOREACH (x IN list | clauses)`, held as the `CALL (*) { UNWIND list AS x clauses }` it
    /// means, which is an updating clause like the clauses inside it. Its list must be a list
    /// where the query shows its type.
    Foreach(Box<CallSubquery>),
    /// `CREATE ... INDEX`, `CREATE CONSTRAINT`, `DROP INDEX`, or `DROP CONSTRAINT`, which is a
    /// whole query on its own.
    Schema(Box<Schema>),
    /// `SHOW ... INDEXES` or `SHOW ... CONSTRAINTS`, which only begins a query.
    Show(Box<Show>),
    /// `FINISH`, which ends a query that returns no rows.
    Finish,
}

/// `SHOW listing [YIELD columns [WHERE filter] | WHERE filter]`, which gives one row for each
/// index, constraint, function, or procedure of the listing.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Show {
    pub listing: Listing,
    pub columns: ShowColumns,
    pub filter: Option<Expr>,
}

/// What a `SHOW` command lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Listing {
    Indexes(IndexListing),
    Constraints(ConstraintListing),
    Functions(FunctionListing),
    Procedures,
}

const INDEX_COLUMNS: [&str; 16] = [
    "id",
    "name",
    "state",
    "populationPercent",
    "type",
    "entityType",
    "labelsOrTypes",
    "properties",
    "indexProvider",
    "owningConstraint",
    "lastRead",
    "readCount",
    "trackedSince",
    "options",
    "failureMessage",
    "createStatement",
];

const CONSTRAINT_COLUMNS: [&str; 10] = [
    "id",
    "name",
    "type",
    "entityType",
    "labelsOrTypes",
    "properties",
    "ownedIndex",
    "propertyType",
    "options",
    "createStatement",
];

const FUNCTION_COLUMNS: [&str; 12] = [
    "name",
    "category",
    "description",
    "signature",
    "isBuiltIn",
    "argumentDescription",
    "returnDescription",
    "aggregating",
    "rolesExecution",
    "rolesBoostedExecution",
    "isDeprecated",
    "deprecatedBy",
];

const PROCEDURE_COLUMNS: [&str; 13] = [
    "name",
    "description",
    "mode",
    "worksOnSystem",
    "signature",
    "argumentDescription",
    "returnDescription",
    "admin",
    "rolesExecution",
    "rolesBoostedExecution",
    "isDeprecated",
    "deprecatedBy",
    "option",
];

impl Listing {
    /// Every column the listing has, as Neo4j names and orders them.
    pub(crate) fn columns(self) -> &'static [&'static str] {
        match self {
            Self::Indexes(_) => &INDEX_COLUMNS,
            Self::Constraints(_) => &CONSTRAINT_COLUMNS,
            Self::Functions(_) => &FUNCTION_COLUMNS,
            Self::Procedures => &PROCEDURE_COLUMNS,
        }
    }

    /// The columns a `SHOW` without `YIELD` gives, the first of `columns`.
    pub(crate) fn default_columns(self) -> &'static [&'static str] {
        let count = match self {
            Self::Indexes(_) => 12,
            Self::Constraints(_) => 8,
            Self::Functions(_) => 3,
            Self::Procedures => 4,
        };
        &self.columns()[..count]
    }

    /// The columns `columns` names, in its order.
    pub(crate) fn shown(self, columns: &ShowColumns) -> Vec<YieldItem> {
        let named = |names: &[&str]| {
            names
                .iter()
                .map(|&name| YieldItem {
                    output: Name::new(name),
                    alias: None,
                })
                .collect()
        };
        match columns {
            ShowColumns::Default => named(self.default_columns()),
            ShowColumns::All => named(self.columns()),
            ShowColumns::Items(items) => items.clone(),
        }
    }
}

/// The type word of `SHOW [type] INDEXES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IndexListing {
    All,
    Range,
    Fulltext,
    Vector,
    /// `TEXT`, `POINT`, or `LOOKUP`, kinds of index the database has none of.
    Absent,
}

/// The type words of `SHOW [type] CONSTRAINTS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConstraintListing {
    All,
    /// `UNIQUE`, after `NODE` or `RELATIONSHIP` when `relationship` is not `None`.
    Unique {
        relationship: Option<bool>,
    },
    /// Existence, key, and property type constraints, which the database has none of.
    Absent,
}

/// The words before `FUNCTIONS` in `SHOW [ALL | BUILT IN | USER DEFINED] FUNCTIONS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum FunctionListing {
    All,
    BuiltIn,
    UserDefined,
}

/// The columns a `SHOW` command yields.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ShowColumns {
    /// No `YIELD`, so the command's default columns.
    Default,
    /// `YIELD *`.
    All,
    Items(Vec<YieldItem>),
}

/// `[OPTIONAL] CALL [(variables)] { query }`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CallSubquery {
    pub optional: bool,
    /// The variable scope clause, or `None` when the body imports with a leading `WITH`.
    pub imports: Option<Imports>,
    pub body: Query,
    /// `IN TRANSACTIONS`, which runs the body in transactions of their own.
    pub batches: Option<InTransactions>,
}

/// `IN TRANSACTIONS [OF rows ROWS] [ON ERROR mode] [REPORT STATUS AS status]`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct InTransactions {
    /// How many input rows each transaction takes, or `None` for the default.
    pub rows: Option<Expr>,
    /// Whether `CONCURRENT` asks for the transactions to run at once, and how many.
    pub concurrent: Option<Option<Expr>>,
    /// What a query does once a failed transaction is no longer retried.
    pub on_error: OnError,
    /// Whether `ON ERROR RETRY` retries a transaction that fails for a transient reason, and
    /// for how many seconds.
    pub retry: Option<Option<Expr>>,
    /// The variable `REPORT STATUS AS` binds.
    pub status: Option<Name>,
}

/// What a query does when a transaction of `IN TRANSACTIONS` fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum OnError {
    /// Fail the query, keeping the transactions committed before.
    #[default]
    Fail,
    /// Give the failed transaction's rows with null outputs and run the later transactions.
    Continue,
    /// Give the rows of the failed transaction and of every later one with null outputs, without
    /// running them.
    Break,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Imports {
    /// `(*)`
    All,
    /// `(a, b)`, possibly empty.
    Variables(Vec<Name>),
}

/// `CALL name(args) YIELD items WHERE filter`. `args` is `None` when the parentheses are left
/// out, and `yields` is `None` without `YIELD`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call {
    pub name: Vec<Name>,
    pub args: Option<Vec<Expr>>,
    pub yields: Option<Yield>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Yield {
    /// `YIELD *`, which only a query that is a single `CALL` accepts.
    Star,
    Items {
        items: Vec<YieldItem>,
        filter: Option<Expr>,
    },
}

/// `output AS alias`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct YieldItem {
    pub output: Name,
    pub alias: Option<Name>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Match {
    pub optional: bool,
    pub patterns: Vec<PatternPart>,
    pub search: Option<Box<Search>>,
    pub filter: Option<Expr>,
}

/// `SEARCH variable IN (VECTOR INDEX index FOR query WHERE filter LIMIT limit) SCORE AS score`,
/// where `filter` is `None` without `WHERE` and `score` is `None` without `SCORE AS`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Search {
    pub variable: Name,
    pub index: Name,
    pub query: Expr,
    pub filter: Option<Expr>,
    pub limit: Expr,
    pub score: Option<Name>,
}

/// `MERGE pattern ON CREATE SET ... ON MATCH SET ...`. Repeated `ON` actions of
/// one kind are concatenated in source order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Merge {
    pub pattern: PatternPart,
    pub on_create: Vec<SetItem>,
    pub on_match: Vec<SetItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct With {
    pub projection: Projection,
    pub filter: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Projection {
    pub distinct: bool,
    pub items: ProjectionItems,
    pub order_by: Vec<SortItem>,
    /// From `SKIP` or `OFFSET`.
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ProjectionItems {
    /// `*`, optionally followed by extra items. Never empty on its own.
    Star(Vec<ProjectionItem>),
    /// One or more explicit items.
    Items(Vec<ProjectionItem>),
}

/// One projected expression. `span` covers the expression text, which is the
/// column name when there is no alias.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProjectionItem {
    pub expr: Expr,
    pub alias: Option<Name>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SortItem {
    pub expr: Expr,
    pub direction: SortDirection,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SortDirection {
    /// Nulls last.
    #[default]
    Ascending,
    /// Nulls first.
    Descending,
    AscendingNullsFirst,
    DescendingNullsLast,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Unwind {
    pub expr: Expr,
    pub variable: Name,
}

/// A command that creates or drops an index, as Neo4j writes it. `name` is a string literal or
/// a parameter.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Schema {
    Create(CreateIndex),
    /// `DROP INDEX name` or, with `constraint`, `DROP CONSTRAINT name`.
    Drop {
        name: Expr,
        constraint: bool,
        if_exists: bool,
    },
}

/// `CREATE [RANGE | FULLTEXT | VECTOR] INDEX name [IF NOT EXISTS] FOR pattern ON properties
/// [OPTIONS map]` or `CREATE CONSTRAINT name [IF NOT EXISTS] FOR pattern REQUIRE property IS
/// UNIQUE`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CreateIndex {
    pub name: Expr,
    pub if_not_exists: bool,
    pub kind: SchemaIndex,
    /// Whether the pattern is a relationship's, so `target` is a relationship type.
    pub relationship: bool,
    pub target: Name,
    /// Never empty.
    pub properties: Vec<Name>,
    pub options: Option<Expr>,
}

/// The kind of index a schema command creates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SchemaIndex {
    /// `CREATE [RANGE] INDEX`.
    Property,
    /// `CREATE CONSTRAINT ... IS UNIQUE`.
    Unique,
    /// `CREATE FULLTEXT INDEX`.
    Keyword,
    /// `CREATE VECTOR INDEX`.
    Vector,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Delete {
    pub detach: bool,
    pub targets: Vec<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SetItem {
    /// `base.key = value` or `base[key] = value`
    Property {
        base: Expr,
        key: PropertyName,
        value: Expr,
    },
    /// `variable = map`
    ReplaceProperties { variable: Name, value: Expr },
    /// `variable += map`
    MergeProperties { variable: Name, value: Expr },
    /// `variable:A:B`, `variable:A&B`, or `variable IS A&B`
    Labels { variable: Name, labels: LabelExpr },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RemoveItem {
    Property { base: Expr, key: PropertyName },
    Labels { variable: Name, labels: LabelExpr },
}

/// The property that `SET` or `REMOVE` writes: one the query names after `.`, or the one whose
/// name a string in brackets gives, as Neo4j's `n[key]` does.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PropertyName<E = Expr> {
    Name(Name),
    Dynamic(E),
}

/// A comma-separated pattern, optionally bound to a path variable.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PatternPart {
    pub path_variable: Option<Name>,
    pub selector: Option<Selector>,
    pub element: PatternElement,
}

/// Which matches of a pattern part a match keeps, out of those that begin and end at the same
/// two nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Selector {
    /// One of the shortest, as `ANY SHORTEST` or Cypher's `shortestPath` asks.
    AnyShortest,
    /// Every one of the shortest, as `ALL SHORTEST` or Cypher's `allShortestPaths` asks.
    AllShortest,
}

/// A node followed by zero or more relationship-and-node steps.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PatternElement {
    pub start: NodePattern,
    pub steps: Vec<PatternStep>,
}

impl PatternElement {
    /// Every node pattern of the element, with the nodes of its quantified groups.
    pub(crate) fn nodes(&self) -> impl Iterator<Item = &NodePattern> {
        std::iter::once(&self.start).chain(self.steps.iter().flat_map(|step| {
            step.relationship
                .group
                .iter()
                .flat_map(|group| [&group.near, &group.far])
                .chain(std::iter::once(&step.node))
        }))
    }

    /// The `WHERE` of each quantified group of the element.
    pub(crate) fn group_filters(&self) -> impl Iterator<Item = &Expr> {
        self.steps.iter().filter_map(|step| {
            step.relationship
                .group
                .as_ref()
                .and_then(|group| group.filter.as_ref())
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PatternStep {
    pub relationship: RelationshipPattern,
    pub node: NodePattern,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NodePattern {
    pub variable: Option<Name>,
    /// `None` accepts any node.
    pub labels: Option<LabelExpr>,
    pub properties: Option<Properties>,
    /// The predicate of `(n WHERE predicate)`.
    pub filter: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RelationshipPattern {
    pub variable: Option<Name>,
    /// A test on the type, which is the only label of a relationship. `None` accepts any type.
    pub labels: Option<LabelExpr>,
    pub length: Option<Length>,
    pub properties: Option<Properties>,
    /// The predicate of `-[r WHERE predicate]-`, which each relationship of a quantified
    /// relationship must satisfy.
    pub filter: Option<Expr>,
    pub direction: Direction,
    /// The nodes around the relationship of a quantified path pattern `((a)-[r]->(b)){m,n}`,
    /// whose length is the quantifier.
    pub group: Option<Box<Group>>,
}

/// The group of a quantified path pattern of one relationship: the nodes before and after the
/// relationship, and the `WHERE` that each repetition must satisfy.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Group {
    pub near: NodePattern,
    pub far: NodePattern,
    pub filter: Option<Expr>,
}

/// A label expression. Cypher's `:A:B` is the conjunction of `A` and `B`. `E` is the expression
/// a dynamic label holds: the parsed form in a query's syntax tree, the bound form in its plan.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LabelExpr<E = Expr> {
    Name(Name),
    /// `%`, which an element with at least one label satisfies.
    Wildcard,
    Not(Box<LabelExpr<E>>),
    /// Two or more operands.
    And(Vec<LabelExpr<E>>),
    /// Two or more operands.
    Or(Vec<LabelExpr<E>>),
    /// `$(expr)`, `$all(expr)`, or `$any(expr)`: the labels or types that a string or a list of
    /// strings names, read when the element is tested or created.
    Dynamic(Box<E>, LabelQuantifier),
}

/// Which of the labels a dynamic label names an element needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum LabelQuantifier {
    /// Every one, as `$(expr)` and `$all(expr)` ask.
    All,
    /// At least one, as `$any(expr)` asks.
    Any,
}

impl<E> LabelExpr<E> {
    /// Whether an element satisfies the expression, where `labeled` says whether it has any
    /// label, `has` whether it has the named one, and `dynamic` whether it has what a dynamic
    /// label asks for.
    pub(crate) fn matches<X>(
        &self,
        labeled: bool,
        has: &mut impl FnMut(&str) -> Result<bool, X>,
        dynamic: &mut impl FnMut(&E, LabelQuantifier) -> Result<bool, X>,
    ) -> Result<bool, X> {
        Ok(match self {
            Self::Name(name) => has(&name.0)?,
            Self::Wildcard => labeled,
            Self::Not(operand) => !operand.matches(labeled, has, dynamic)?,
            Self::And(operands) => {
                for operand in operands {
                    if !operand.matches(labeled, has, dynamic)? {
                        return Ok(false);
                    }
                }
                true
            }
            Self::Or(operands) => {
                for operand in operands {
                    if operand.matches(labeled, has, dynamic)? {
                        return Ok(true);
                    }
                }
                false
            }
            Self::Dynamic(expr, quantifier) => dynamic(expr, *quantifier)?,
        })
    }

    /// Every label the expression names, in source order and with repeats. A dynamic label
    /// names none.
    pub(crate) fn names(&self) -> Vec<&Name> {
        match self {
            Self::Name(name) => vec![name],
            Self::Wildcard | Self::Dynamic(..) => Vec::new(),
            Self::Not(operand) => operand.names(),
            Self::And(operands) | Self::Or(operands) => {
                operands.iter().flat_map(Self::names).collect()
            }
        }
    }

    /// A label that every element satisfying the expression has, if the expression names one
    /// that it requires.
    pub(crate) fn required(&self) -> Option<&Name> {
        match self {
            Self::Name(name) => Some(name),
            Self::And(operands) => operands.iter().find_map(Self::required),
            Self::Wildcard | Self::Not(_) | Self::Or(_) | Self::Dynamic(..) => None,
        }
    }

    /// The expressions of the expression's dynamic labels, in source order.
    pub(crate) fn exprs(&self) -> Vec<&E> {
        match self {
            Self::Dynamic(expr, _) => vec![expr],
            Self::Not(operand) => operand.exprs(),
            Self::And(operands) | Self::Or(operands) => {
                operands.iter().flat_map(Self::exprs).collect()
            }
            Self::Name(_) | Self::Wildcard => Vec::new(),
        }
    }

    /// Whether the expression holds a dynamic label.
    pub(crate) fn is_dynamic(&self) -> bool {
        match self {
            Self::Dynamic(..) => true,
            Self::Not(operand) => operand.is_dynamic(),
            Self::And(operands) | Self::Or(operands) => operands.iter().any(Self::is_dynamic),
            Self::Name(_) | Self::Wildcard => false,
        }
    }

    /// The labels of a name or a conjunction of names, the only forms a pattern that creates
    /// accepts, with the expressions of its dynamic labels. `$any(expr)` is not a set.
    pub(crate) fn label_set(&self) -> Option<(Vec<&Name>, Vec<&E>)> {
        let mut names = Vec::new();
        let mut dynamic = Vec::new();
        self.gather_set(&mut names, &mut dynamic)
            .then_some((names, dynamic))
    }

    fn gather_set<'s>(&'s self, names: &mut Vec<&'s Name>, dynamic: &mut Vec<&'s E>) -> bool {
        match self {
            Self::Name(name) => names.push(name),
            Self::Dynamic(expr, LabelQuantifier::All) => dynamic.push(expr),
            Self::And(operands) => {
                return operands
                    .iter()
                    .all(|operand| operand.gather_set(names, dynamic));
            }
            Self::Wildcard
            | Self::Not(_)
            | Self::Or(_)
            | Self::Dynamic(_, LabelQuantifier::Any) => {
                return false;
            }
        }
        true
    }

    /// The same expression with each dynamic label's expression mapped by `map`.
    pub(crate) fn try_map<F, X>(
        &self,
        map: &mut impl FnMut(&E) -> Result<F, X>,
    ) -> Result<LabelExpr<F>, X> {
        Ok(match self {
            Self::Name(name) => LabelExpr::Name(name.clone()),
            Self::Wildcard => LabelExpr::Wildcard,
            Self::Not(operand) => LabelExpr::Not(Box::new(operand.try_map(map)?)),
            Self::And(operands) => LabelExpr::And(
                operands
                    .iter()
                    .map(|operand| operand.try_map(map))
                    .collect::<Result<_, X>>()?,
            ),
            Self::Or(operands) => LabelExpr::Or(
                operands
                    .iter()
                    .map(|operand| operand.try_map(map))
                    .collect::<Result<_, X>>()?,
            ),
            Self::Dynamic(expr, quantifier) => {
                LabelExpr::Dynamic(Box::new(map(expr)?), *quantifier)
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Properties {
    Map(Vec<(Name, Expr)>),
    Parameter(Name),
}

/// Variable-length bounds. `*` is both `None`, `*3` is both `Some(3)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Length {
    pub min: Option<u64>,
    pub max: Option<u64>,
}

/// The orientations of edge a relationship pattern accepts, one variant per edge pattern form.
/// Cypher's `--` is `Any` and its `<-->` is `IncomingOrOutgoing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    /// `-[]->` and `->`.
    Outgoing,
    /// `<-[]-` and `<-`.
    Incoming,
    /// `~[]~` and `~`.
    Undirected,
    /// `<~[]~` and `<~`.
    IncomingOrUndirected,
    /// `~[]~>` and `~>`.
    UndirectedOrOutgoing,
    /// `<-[]->` and `<->`.
    IncomingOrOutgoing,
    /// `-[]-` and `-`.
    Any,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Expr {
    Literal(Literal),
    Parameter(Name),
    Variable(Name),
    List(Vec<Expr>),
    Map(Vec<(Name, Expr)>),
    Property {
        base: Box<Expr>,
        key: Name,
    },
    Index {
        base: Box<Expr>,
        index: Box<Expr>,
    },
    Slice {
        base: Box<Expr>,
        from: Option<Box<Expr>>,
        to: Option<Box<Expr>>,
    },
    HasLabels {
        operand: Box<Expr>,
        labels: LabelExpr,
    },
    Unary {
        op: UnaryOp,
        operand: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    /// `a + b - c` is one chain of operators of one precedence, applied from the left. `rest`
    /// holds at least two operators.
    Chain {
        first: Box<Expr>,
        rest: Vec<(BinaryOp, Expr)>,
    },
    /// `a < b <= c` is one chain meaning `a < b AND b <= c`. `rest` is never empty.
    Comparison {
        first: Box<Expr>,
        rest: Vec<(ComparisonOp, Expr)>,
    },
    IsNull {
        operand: Box<Expr>,
        negated: bool,
    },
    Function(Box<FunctionCall>),
    CountStar,
    Case(Case),
    ListComprehension(ListComprehension),
    ListPredicate(ListPredicate),
    /// A pattern used as a boolean expression, as in `WHERE (a)-->(b)`.
    Pattern(Box<PatternElement>),
    PatternComprehension(Box<PatternComprehension>),
    Exists(Box<Subquery>),
    /// `COUNT { ... }`: how many rows the subquery gives.
    Count(Box<Subquery>),
    /// `COLLECT { query }`: the values of the single column the query returns.
    Collect(Box<Query>),
    /// `VALUE { query }`: the value of the single column in the one row the query returns.
    Value(Box<Query>),
    /// `operand IS [NOT] ...` for the tests after `IS` other than `NULL` and `LABELED`.
    Is(Box<IsTest>),
    /// `CAST(operand AS target)`.
    Cast(Box<Cast>),
    Reduce(Box<Reduce>),
    /// `variable {.key, .*, name, key: value}`: a map of the selected properties and entries of
    /// the node, relationship, or map a variable holds.
    MapProjection(Box<MapProjection>),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MapProjection {
    /// The variable projected, always an [`Expr::Variable`].
    pub base: Expr,
    pub items: Vec<MapProjectionItem>,
}

impl MapProjection {
    /// The variable projected and the value of each entry, in order.
    pub(crate) fn exprs(&self) -> impl Iterator<Item = &Expr> {
        std::iter::once(&self.base).chain(self.items.iter().filter_map(|item| match item {
            MapProjectionItem::Entry(_, value) => Some(value),
            MapProjectionItem::All => None,
        }))
    }
}

/// An item of a map projection. `.key` is the entry `key: variable.key`, and a variable
/// selector `name` is the entry `name: name`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum MapProjectionItem {
    Entry(Name, Expr),
    /// `.*`: every property of a node or relationship, or every entry of a map.
    All,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct IsTest {
    pub operand: Expr,
    pub negated: bool,
    pub test: Test,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Test {
    /// `IS TYPED type` and `IS :: type`.
    Typed(TypeExpr),
    /// `IS TRUE`, `IS FALSE`, and `IS UNKNOWN` as `None`.
    Truth(Option<bool>),
    /// `IS [form] NORMALIZED`.
    Normalized(NormalForm),
    /// `IS DISTINCT FROM other`.
    DistinctFrom(Expr),
}

/// A Unicode normalization form.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum NormalForm {
    Nfc,
    Nfd,
    Nfkc,
    Nfkd,
}

impl NormalForm {
    /// The form named by `name`, in any letter case.
    pub(crate) fn named(name: &str) -> Option<Self> {
        [
            ("NFC", Self::Nfc),
            ("NFD", Self::Nfd),
            ("NFKC", Self::Nfkc),
            ("NFKD", Self::Nfkd),
        ]
        .into_iter()
        .find(|(held, _)| held.eq_ignore_ascii_case(name))
        .map(|(_, form)| form)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nfc => "NFC",
            Self::Nfd => "NFD",
            Self::Nfkc => "NFKC",
            Self::Nfkd => "NFKD",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Cast {
    pub operand: Expr,
    pub target: ValueType,
}

/// A union of value types, any of which a value may belong to. Never empty.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TypeExpr {
    pub members: Vec<TypeMember>,
}

/// One type of a union. Null belongs to it unless `not_null` is set.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TypeMember {
    pub value_type: ValueType,
    pub not_null: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ValueType {
    /// Every value.
    Any,
    /// No value, not even null.
    Nothing,
    /// Only null.
    Null,
    Boolean,
    String,
    Integer,
    Float,
    Date,
    LocalTime,
    ZonedTime,
    LocalDateTime,
    ZonedDateTime,
    Duration,
    Point,
    Uuid,
    Vector(VectorType),
    Bytes,
    Map,
    Node,
    Relationship,
    Path,
    /// A list whose every item belongs to the union.
    List(Box<TypeExpr>),
}

/// The coordinate type and dimension a `VECTOR` type names, where `None` takes any.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct VectorType {
    pub(crate) coordinate: Option<CoordinateType>,
    pub(crate) dimension: Option<usize>,
}

impl VectorType {
    /// The type of `vector` itself, with both its coordinate type and dimension.
    pub(crate) fn of(vector: &Vector) -> Self {
        Self {
            coordinate: Some(vector.coordinate_type()),
            dimension: Some(vector.dimension()),
        }
    }

    /// Whether `vector` belongs to the type.
    pub(crate) fn holds(&self, vector: &Vector) -> bool {
        self.coordinate
            .is_none_or(|coordinate| coordinate == vector.coordinate_type())
            && self
                .dimension
                .is_none_or(|dimension| dimension == vector.dimension())
    }
}

impl fmt::Display for VectorType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("VECTOR")?;
        if let Some(coordinate) = self.coordinate {
            write!(formatter, "<{coordinate} NOT NULL>")?;
        }
        if let Some(dimension) = self.dimension {
            write!(formatter, "({dimension})")?;
        }
        Ok(())
    }
}

/// `reduce(accumulator = init, variable IN source | body)`, or with a predicate,
/// `allReduce(accumulator = init, variable IN source | body, predicate)`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Reduce {
    pub accumulator: Name,
    pub init: Expr,
    pub variable: Name,
    pub source: Expr,
    pub body: Expr,
    pub predicate: Option<Expr>,
}

/// `[path = pattern WHERE filter | projection]`
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PatternComprehension {
    pub path_variable: Option<Name>,
    pub element: PatternElement,
    pub filter: Option<Box<Expr>>,
    pub projection: Box<Expr>,
}

/// The body of `EXISTS { ... }` and `COUNT { ... }`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Subquery {
    Pattern {
        patterns: Vec<PatternPart>,
        filter: Option<Expr>,
    },
    Query(Query),
}

/// A unary minus directly in front of a number is folded into the literal.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Literal {
    Integer(i64),
    Float(f64),
    String(String),
    Boolean(bool),
    Null,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum UnaryOp {
    Negate,
    Plus,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BinaryOp {
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Power,
    And,
    Or,
    Xor,
    In,
    StartsWith,
    EndsWith,
    Contains,
    RegexMatch,
    /// GQL's `||`, on two strings or two lists.
    Concat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ComparisonOp {
    Equal,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FunctionCall {
    pub namespace: Vec<Name>,
    pub name: Name,
    pub distinct: bool,
    pub args: Vec<Expr>,
}

/// `scrutinee` is `Some` for the simple form `CASE x WHEN 1 THEN ...`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Case {
    pub scrutinee: Option<Box<Expr>>,
    pub branches: Vec<WhenThen>,
    pub otherwise: Option<Box<Expr>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WhenThen {
    /// One condition in the searched form, and one or more tests of the scrutinee in the simple
    /// form, any of which takes the branch.
    pub when: Vec<WhenOperand>,
    pub then: Expr,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum WhenOperand {
    /// The condition of a searched branch, or a value the scrutinee must equal.
    Value(Expr),
    /// `WHEN < value` and the other comparisons.
    Compare(ComparisonOp, Expr),
    /// `WHEN IS NULL` and `WHEN IS NOT NULL`.
    IsNull { negated: bool },
}

impl WhenOperand {
    pub(crate) fn expr(&self) -> Option<&Expr> {
        match self {
            Self::Value(expr) | Self::Compare(_, expr) => Some(expr),
            Self::IsNull { .. } => None,
        }
    }
}

/// `[variable IN source WHERE filter | projection]`
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ListComprehension {
    pub variable: Name,
    pub source: Box<Expr>,
    pub filter: Option<Box<Expr>>,
    pub projection: Option<Box<Expr>>,
}

/// `all(x IN list WHERE predicate)` and its siblings.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ListPredicate {
    pub quantifier: Quantifier,
    pub variable: Name,
    pub source: Box<Expr>,
    pub predicate: Box<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Quantifier {
    All,
    Any,
    None,
    Single,
}

#[cfg(test)]
#[path = "ast.test.rs"]
mod tests;
