//! The rows of `SHOW FUNCTIONS` and `SHOW PROCEDURES`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::LazyLock;

use crate::gql::ast::FunctionListing;
use crate::gql::ast::Listing;
use crate::procedure::Accepts;
use crate::procedure::Procedures;
use crate::procedure::Signature;
use crate::procedure::ValueType;

use super::builtin::Builtin;
use super::builtin::Search;
use super::catalog::FUNCTIONS;
use super::datum::Datum;
use super::rows::Rows;
use super::show;

static SHOW_FUNCTIONS: LazyLock<Signature> =
    LazyLock::new(|| show::signature("SHOW FUNCTIONS", Listing::Functions(FunctionListing::All)));

static SHOW_PROCEDURES: LazyLock<Signature> =
    LazyLock::new(|| show::signature("SHOW PROCEDURES", Listing::Procedures));

/// The procedure of `SHOW FUNCTIONS`, whose outputs are its columns.
pub(crate) fn functions_signature() -> &'static Signature {
    &SHOW_FUNCTIONS
}

/// The procedure of `SHOW PROCEDURES`, whose outputs are its columns.
pub(crate) fn procedures_signature() -> &'static Signature {
    &SHOW_PROCEDURES
}

fn described(builtin: Builtin) -> (&'static str, &'static [&'static str]) {
    match builtin {
        Builtin::Indexes => (
            "Lists the indexes of the database.",
            &[
                "STRING",
                "STRING",
                "STRING",
                "STRING",
                "LIST<STRING>",
                "INTEGER",
                "STRING",
            ],
        ),
        Builtin::Labels => (
            "Lists the labels that nodes of the database carry.",
            &["STRING"],
        ),
        Builtin::RelationshipTypes => (
            "Lists the relationship types that relationships of the database have.",
            &["STRING"],
        ),
        Builtin::PropertyKeys => (
            "Lists the property keys the database has used.",
            &["STRING"],
        ),
        Builtin::Search(Search::KeywordNodes) => (
            "Finds the nodes of a keyword index that match a query, with their scores, best first.",
            &["NODE", "FLOAT"],
        ),
        Builtin::Search(Search::KeywordRelationships) => (
            "Finds the relationships of a keyword index that match a query, with their scores, \
             best first.",
            &["RELATIONSHIP", "FLOAT"],
        ),
        Builtin::Search(Search::VectorNodes) => (
            "Finds the nodes of a vector index nearest to a vector, with their scores, best first.",
            &["NODE", "FLOAT"],
        ),
        Builtin::Search(Search::VectorRelationships) => (
            "Finds the relationships of a vector index nearest to a vector, with their scores, \
             best first.",
            &["RELATIONSHIP", "FLOAT"],
        ),
        Builtin::Show(_) => ("", &[]),
    }
}

const DEPRECATED: [(&str, &str); 3] = [
    ("id", "elementId"),
    ("stdev_pop", "stdDev_pop"),
    ("stdev_samp", "stdDev_samp"),
];

/// One row for each function of the engine that `kind` takes, ordered by name.
pub(crate) fn function_rows(kind: FunctionListing) -> Rows {
    if kind == FunctionListing::UserDefined {
        return Rows::new();
    }
    FUNCTIONS
        .iter()
        .map(|&(category, signature, description)| {
            let (name, arguments, returns) = parsed(signature);
            let replacement = DEPRECATED
                .iter()
                .find(|(deprecated, _)| *deprecated == name)
                .map(|(_, replacement)| *replacement);
            vec![
                text(name),
                text(category),
                text(description),
                text(signature),
                Datum::Boolean(true),
                Datum::list(
                    arguments
                        .iter()
                        .map(|argument| argument.description())
                        .collect(),
                ),
                text(returns),
                Datum::Boolean(category == "Aggregating"),
                Datum::Null,
                Datum::Null,
                Datum::Boolean(replacement.is_some()),
                replacement.map_or(Datum::Null, text),
            ]
        })
        .collect()
}

/// One row for each procedure a query can call, the engine's and those of `procedures`,
/// ordered by name.
pub(crate) fn procedure_rows(procedures: &Procedures) -> Rows {
    let builtins = Builtin::ALL.into_iter().map(|builtin| {
        let (description, types) = described(builtin);
        (builtin.signature(), Some(description), types)
    });
    let hosts = procedures.values().map(|procedure| {
        let types: &[&str] = &[];
        (
            &procedure.signature,
            procedure.description.as_deref(),
            types,
        )
    });
    let mut rows: Vec<_> = builtins
        .chain(hosts)
        .map(|(signature, description, types)| procedure_row(signature, description, types))
        .collect();
    rows.sort_by(|a, b| a[0].text().cmp(&b[0].text()));
    rows.into_iter().collect()
}

fn procedure_row(signature: &Signature, description: Option<&str>, types: &[&str]) -> Vec<Datum> {
    let parameters: Vec<_> = signature
        .parameters
        .iter()
        .map(|(name, accepts)| Argument {
            name,
            default: None,
            kind: type_name(*accepts),
        })
        .collect();
    let outputs: Vec<_> = signature
        .outputs
        .iter()
        .enumerate()
        .map(|(at, name)| Argument {
            name,
            default: None,
            kind: types.get(at).copied().unwrap_or("ANY"),
        })
        .collect();
    let listed = |arguments: &[Argument<'_>]| {
        arguments
            .iter()
            .map(Argument::declared)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut written = format!("{}({})", signature.name, listed(&parameters));
    if !outputs.is_empty() {
        written.push_str(&format!(" :: ({})", listed(&outputs)));
    }
    let described = |arguments: &[Argument<'_>]| {
        Datum::list(
            arguments
                .iter()
                .map(|argument| argument.description())
                .collect(),
        )
    };
    vec![
        text(&signature.name),
        description.map_or(Datum::Null, text),
        text("READ"),
        Datum::Boolean(false),
        text(&written),
        described(&parameters),
        described(&outputs),
        Datum::Boolean(false),
        Datum::Null,
        Datum::Null,
        Datum::Boolean(false),
        Datum::Null,
        Datum::map(BTreeMap::from([(
            Arc::from("deprecated"),
            Datum::Boolean(false),
        )])),
    ]
}

fn type_name(accepts: Accepts) -> &'static str {
    let Accepts::Type(accepts) = accepts else {
        return "VECTOR | LIST<INTEGER | FLOAT>";
    };
    match accepts {
        ValueType::Any => "ANY",
        ValueType::Boolean => "BOOLEAN",
        ValueType::Integer => "INTEGER",
        ValueType::Float => "FLOAT",
        ValueType::Number => "INTEGER | FLOAT",
        ValueType::String => "STRING",
        ValueType::List => "LIST<ANY>",
        ValueType::Map => "MAP",
        ValueType::Node => "NODE",
        ValueType::Relationship => "RELATIONSHIP",
        ValueType::Path => "PATH",
    }
}

fn text(text: &str) -> Datum {
    Datum::string(text.to_owned())
}

/// An argument of a signature, or an output of a procedure.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Argument<'a> {
    pub(crate) name: &'a str,
    pub(crate) default: Option<&'a str>,
    pub(crate) kind: &'a str,
}

impl Argument<'_> {
    fn declared(&self) -> String {
        match self.default {
            Some(default) => format!("{} = {default} :: {}", self.name, self.kind),
            None => format!("{} :: {}", self.name, self.kind),
        }
    }

    fn description(&self) -> Datum {
        let mut entries = BTreeMap::from([
            (Arc::from("name"), text(self.name)),
            (Arc::from("type"), text(self.kind)),
            (Arc::from("description"), text(&self.declared())),
            (Arc::from("isDeprecated"), Datum::Boolean(false)),
        ]);
        if let Some(default) = self.default {
            entries.insert(Arc::from("default"), text(default));
        }
        Datum::map(entries)
    }
}

const SEPARATORS: [&str; 5] = [", ", " IN ", " WHERE ", " = ", " | "];

/// The name, arguments, and return type of a function signature as Neo4j writes it, such as
/// `round(value :: FLOAT, precision :: INTEGER) :: FLOAT`, where an argument may give a default
/// as `input = DEFAULT_TEMPORAL_ARGUMENT :: ANY` and the arguments of a predicate or `reduce`
/// may be joined by `IN`, `WHERE`, `=`, or `|`.
pub(crate) fn parsed(signature: &str) -> (&str, Vec<Argument<'_>>, &str) {
    let (name, rest) = signature.split_once('(').unwrap_or((signature, ""));
    let (inner, returns) = rest.rsplit_once(") :: ").unwrap_or((rest, ""));
    let mut arguments = Vec::new();
    let mut rest = inner;
    while !rest.is_empty() {
        let (head, kind_and_rest) = rest.split_once(" :: ").unwrap_or((rest, ""));
        let (argument, default) = match head.split_once(" = ") {
            Some((argument, default)) => (argument, Some(default)),
            None => (head, None),
        };
        let end = SEPARATORS
            .iter()
            .filter_map(|separator| {
                kind_and_rest
                    .match_indices(separator)
                    .find(|(at, _)| {
                        kind_and_rest[at + separator.len()..]
                            .starts_with(|c: char| c.is_ascii_lowercase())
                    })
                    .map(|(at, _)| (at, separator.len()))
            })
            .min();
        let (kind, next) = match end {
            Some((at, length)) => (&kind_and_rest[..at], &kind_and_rest[at + length..]),
            None => (kind_and_rest, ""),
        };
        arguments.push(Argument {
            name: argument,
            default,
            kind,
        });
        rest = next;
    }
    (name, arguments, returns)
}

#[cfg(test)]
#[path = "routines.test.rs"]
mod tests;
