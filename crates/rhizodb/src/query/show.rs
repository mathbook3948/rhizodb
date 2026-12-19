//! The rows of `SHOW INDEXES` and `SHOW CONSTRAINTS`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::LazyLock;

use crate::gql::ast::ConstraintListing;
use crate::gql::ast::IndexListing;
use crate::gql::ast::Listing;
use crate::graph::IndexDetails;
use crate::graph::IndexInfo;
use crate::graph::IndexTarget;
use crate::procedure::Signature;

use super::datum::Datum;
use super::rows::Rows;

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

const DEFAULT_INDEX_COLUMNS: usize = 12;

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

const DEFAULT_CONSTRAINT_COLUMNS: usize = 8;

static SHOW_INDEXES: LazyLock<Signature> =
    LazyLock::new(|| signature("SHOW INDEXES", &INDEX_COLUMNS));

static SHOW_CONSTRAINTS: LazyLock<Signature> =
    LazyLock::new(|| signature("SHOW CONSTRAINTS", &CONSTRAINT_COLUMNS));

fn signature(name: &str, columns: &[&str]) -> Signature {
    Signature {
        name: name.to_owned(),
        parameters: Vec::new(),
        outputs: columns.iter().map(|&column| column.to_owned()).collect(),
    }
}

/// Every column of `listing`, its default columns first.
pub(crate) fn signature_of(listing: Listing) -> &'static Signature {
    match listing {
        Listing::Indexes(_) => &SHOW_INDEXES,
        Listing::Constraints(_) => &SHOW_CONSTRAINTS,
    }
}

/// How many of the columns of `listing` a `SHOW` without `YIELD` gives.
pub(crate) fn default_columns(listing: Listing) -> usize {
    match listing {
        Listing::Indexes(_) => DEFAULT_INDEX_COLUMNS,
        Listing::Constraints(_) => DEFAULT_CONSTRAINT_COLUMNS,
    }
}

/// One row for each index of `indexes` that `listing` takes, in their order.
pub(crate) fn rows(listing: Listing, indexes: &[IndexInfo]) -> Rows {
    match listing {
        Listing::Indexes(kind) => indexes
            .iter()
            .filter(|index| lists_index(kind, index.details()))
            .map(index_row)
            .collect(),
        Listing::Constraints(kind) => indexes
            .iter()
            .filter(|index| lists_constraint(kind, index))
            .map(constraint_row)
            .collect(),
    }
}

fn lists_index(kind: IndexListing, details: &IndexDetails) -> bool {
    match kind {
        IndexListing::All => true,
        IndexListing::Range => matches!(
            details,
            IndexDetails::Property { .. } | IndexDetails::Unique { .. }
        ),
        IndexListing::Fulltext => matches!(details, IndexDetails::Keyword { .. }),
        IndexListing::Vector => matches!(details, IndexDetails::Vector { .. }),
        IndexListing::Absent => false,
    }
}

fn lists_constraint(kind: ConstraintListing, index: &IndexInfo) -> bool {
    if !matches!(index.details(), IndexDetails::Unique { .. }) {
        return false;
    }
    match kind {
        ConstraintListing::All | ConstraintListing::Unique { relationship: None } => true,
        ConstraintListing::Unique {
            relationship: Some(relationship),
        } => matches!(index.target(), IndexTarget::RelationshipType(_)) == relationship,
        ConstraintListing::Absent => false,
    }
}

fn text(text: &str) -> Datum {
    Datum::string(text.to_owned())
}

fn names(names: &[String]) -> Datum {
    Datum::list(names.iter().map(|name| text(name)).collect())
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

struct Element<'a> {
    entity: &'static str,
    target: &'a str,
    pattern: String,
    variable: &'static str,
}

fn element<'a>(index: &'a IndexInfo) -> Element<'a> {
    match index.target() {
        IndexTarget::Label(label) => Element {
            entity: "NODE",
            target: label,
            pattern: format!("(n:{})", quoted(label)),
            variable: "n",
        },
        IndexTarget::RelationshipType(rel_type) => Element {
            entity: "RELATIONSHIP",
            target: rel_type,
            pattern: format!("()-[r:{}]-()", quoted(rel_type)),
            variable: "r",
        },
    }
}

fn options(config: BTreeMap<Arc<str>, Datum>) -> Datum {
    Datum::map(BTreeMap::from([(
        Arc::from("indexConfig"),
        Datum::map(config),
    )]))
}

fn constraint_statement(index: &IndexInfo, element: &Element<'_>, property: &str) -> String {
    format!(
        "CREATE CONSTRAINT {} FOR {} REQUIRE {}.{} IS UNIQUE",
        quoted(index.name()),
        element.pattern,
        element.variable,
        quoted(property)
    )
}

fn index_row(index: &IndexInfo) -> Vec<Datum> {
    let element = element(index);
    let on = |property: &str| format!("{}.{}", element.variable, quoted(property));
    let name = quoted(index.name());
    let (kind, properties, owner, config, statement) = match index.details() {
        IndexDetails::Property { property } => (
            "RANGE",
            std::slice::from_ref(property),
            Datum::Null,
            BTreeMap::new(),
            format!(
                "CREATE RANGE INDEX {name} FOR {} ON ({})",
                element.pattern,
                on(property)
            ),
        ),
        IndexDetails::Unique { property } => (
            "RANGE",
            std::slice::from_ref(property),
            text(index.name()),
            BTreeMap::new(),
            constraint_statement(index, &element, property),
        ),
        IndexDetails::Keyword { properties } => (
            "FULLTEXT",
            &properties[..],
            Datum::Null,
            BTreeMap::new(),
            format!(
                "CREATE FULLTEXT INDEX {name} FOR {} ON EACH [{}]",
                element.pattern,
                properties
                    .iter()
                    .map(|property| on(property))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        IndexDetails::Vector {
            property,
            dimension,
            metric,
        } => {
            let similarity = metric.name().to_ascii_uppercase();
            (
                "VECTOR",
                std::slice::from_ref(property),
                Datum::Null,
                BTreeMap::from([
                    (
                        Arc::from("vector.dimensions"),
                        Datum::Integer(*dimension as i64),
                    ),
                    (Arc::from("vector.similarity_function"), text(&similarity)),
                ]),
                format!(
                    "CREATE VECTOR INDEX {name} FOR {} ON ({}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dimension}, `vector.similarity_function`: '{similarity}'}}}}",
                    element.pattern,
                    on(property)
                ),
            )
        }
    };
    vec![
        Datum::Null,
        text(index.name()),
        text("ONLINE"),
        Datum::Float(100.0),
        text(kind),
        text(element.entity),
        Datum::list(vec![text(element.target)]),
        names(properties),
        Datum::Null,
        owner,
        Datum::Null,
        Datum::Null,
        Datum::Null,
        options(config),
        Datum::Null,
        text(&statement),
    ]
}

fn constraint_row(index: &IndexInfo) -> Vec<Datum> {
    let element = element(index);
    let IndexDetails::Unique { property } = index.details() else {
        unreachable!("only a unique index is a constraint")
    };
    let kind = match index.target() {
        IndexTarget::Label(_) => "NODE_PROPERTY_UNIQUENESS",
        IndexTarget::RelationshipType(_) => "RELATIONSHIP_PROPERTY_UNIQUENESS",
    };
    vec![
        Datum::Null,
        text(index.name()),
        text(kind),
        text(element.entity),
        Datum::list(vec![text(element.target)]),
        names(std::slice::from_ref(property)),
        text(index.name()),
        Datum::Null,
        options(BTreeMap::new()),
        text(&constraint_statement(index, &element, property)),
    ]
}
