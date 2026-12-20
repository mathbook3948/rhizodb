use std::sync::LazyLock;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::Listing;
use crate::graph::ElementKind;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::IndexDetails;
use crate::graph::IndexInfo;
use crate::graph::IndexTarget;
use crate::graph::NodeId;
use crate::graph::PropertyKey;
use crate::graph::Ranked;
use crate::graph::RelationshipId;
use crate::graph::Token;
use crate::graph::TokenKind;
use crate::procedure::Accepts;
use crate::procedure::Signature;
use crate::procedure::ValueType;
use crate::storage::ReadTransaction;

use super::datum::Datum;
use super::rows::Rows;
use super::show;

/// The namespace whose procedures the engine provides. A host cannot register a procedure in it.
pub(crate) const RESERVED_NAMESPACE: &str = "db";

/// A procedure the engine provides. Unlike a host procedure, it reads the graph of the
/// transaction that calls it, including that transaction's own writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Builtin {
    Indexes,
    Labels,
    RelationshipTypes,
    PropertyKeys,
    Search(Search),
    /// `SHOW INDEXES` or `SHOW CONSTRAINTS`, which no `CALL` names.
    Show(Listing),
}

/// A built-in procedure that searches one index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Search {
    KeywordNodes,
    KeywordRelationships,
    VectorNodes,
    VectorRelationships,
}

const KEYWORD: (&str, Accepts) = ("query", Accepts::Type(ValueType::String));
const VECTOR: (&str, Accepts) = ("vector", Accepts::Embedding);

fn signature(name: &str, query: (&str, Accepts), element: &str) -> Signature {
    Signature {
        name: name.to_owned(),
        parameters: vec![
            ("index".to_owned(), Accepts::Type(ValueType::String)),
            (query.0.to_owned(), query.1),
            ("limit".to_owned(), Accepts::Type(ValueType::Integer)),
        ],
        outputs: vec![element.to_owned(), "score".to_owned()],
    }
}

static INDEXES: LazyLock<Signature> = LazyLock::new(|| Signature {
    name: "db.indexes".to_owned(),
    parameters: Vec::new(),
    outputs: [
        "name",
        "kind",
        "label",
        "relationshipType",
        "properties",
        "dimension",
        "metric",
    ]
    .map(str::to_owned)
    .to_vec(),
});

fn names(name: &str, output: &str) -> Signature {
    Signature {
        name: name.to_owned(),
        parameters: Vec::new(),
        outputs: vec![output.to_owned()],
    }
}

static LABELS: LazyLock<Signature> = LazyLock::new(|| names("db.labels", "label"));

static RELATIONSHIP_TYPES: LazyLock<Signature> =
    LazyLock::new(|| names("db.relationshipTypes", "relationshipType"));

static PROPERTY_KEYS: LazyLock<Signature> =
    LazyLock::new(|| names("db.propertyKeys", "propertyKey"));

static KEYWORD_NODES: LazyLock<Signature> =
    LazyLock::new(|| signature("db.index.keyword.queryNodes", KEYWORD, "node"));

static KEYWORD_RELATIONSHIPS: LazyLock<Signature> = LazyLock::new(|| {
    signature(
        "db.index.keyword.queryRelationships",
        KEYWORD,
        "relationship",
    )
});

static VECTOR_NODES: LazyLock<Signature> =
    LazyLock::new(|| signature("db.index.vector.queryNodes", VECTOR, "node"));

static VECTOR_RELATIONSHIPS: LazyLock<Signature> =
    LazyLock::new(|| signature("db.index.vector.queryRelationships", VECTOR, "relationship"));

/// Whether `name` lies in the namespace reserved for built-in procedures.
pub(crate) fn is_reserved(name: &str) -> bool {
    name.split('.').next() == Some(RESERVED_NAMESPACE)
}

impl Builtin {
    /// Every procedure the engine provides that a `CALL` names.
    pub(crate) const ALL: [Builtin; 8] = [
        Builtin::Indexes,
        Builtin::Labels,
        Builtin::RelationshipTypes,
        Builtin::PropertyKeys,
        Builtin::Search(Search::KeywordNodes),
        Builtin::Search(Search::KeywordRelationships),
        Builtin::Search(Search::VectorNodes),
        Builtin::Search(Search::VectorRelationships),
    ];

    pub(crate) fn named(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|builtin| builtin.signature().name == name)
    }

    pub(crate) fn signature(self) -> &'static Signature {
        match self {
            Self::Indexes => &INDEXES,
            Self::Labels => &LABELS,
            Self::RelationshipTypes => &RELATIONSHIP_TYPES,
            Self::PropertyKeys => &PROPERTY_KEYS,
            Self::Search(Search::KeywordNodes) => &KEYWORD_NODES,
            Self::Search(Search::KeywordRelationships) => &KEYWORD_RELATIONSHIPS,
            Self::Search(Search::VectorNodes) => &VECTOR_NODES,
            Self::Search(Search::VectorRelationships) => &VECTOR_RELATIONSHIPS,
            Self::Show(listing) => show::signature_of(listing),
        }
    }

    /// Runs the procedure on arguments that already match its parameters. A null argument to a
    /// search gives no rows.
    pub(crate) fn call<T: ReadTransaction>(
        self,
        tx: &GraphTx<T>,
        args: &[Datum],
    ) -> Result<Rows, Error> {
        match self {
            Self::Indexes => Ok(tx.index_infos()?.iter().map(index_row).collect()),
            Self::Labels => name_rows(tx, tx.labels_in_use()?),
            Self::RelationshipTypes => name_rows(tx, tx.relationship_types_in_use()?),
            Self::PropertyKeys => name_rows(tx, tx.tokens::<PropertyKey>()?),
            Self::Search(search) => search.call(tx, args),
            Self::Show(listing) => Ok(show::rows(listing, &tx.index_infos()?)),
        }
    }
}

fn name_rows<T: ReadTransaction, K: TokenKind>(
    tx: &GraphTx<T>,
    tokens: Vec<Token<K>>,
) -> Result<Rows, Error> {
    let mut names = tokens
        .into_iter()
        .map(|token| tx.token_name(token))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort_unstable();
    Ok(names
        .into_iter()
        .map(|name| vec![Datum::string(name.to_string())])
        .collect())
}

fn index_row(index: &IndexInfo) -> Vec<Datum> {
    let text = |text: &str| Datum::string(text.to_owned());
    let (label, relationship_type) = match index.target() {
        IndexTarget::Label(label) => (text(label), Datum::Null),
        IndexTarget::RelationshipType(rel_type) => (Datum::Null, text(rel_type)),
    };
    let (kind, properties, dimension, metric) = match index.details() {
        IndexDetails::Keyword { properties } => {
            ("keyword", &properties[..], Datum::Null, Datum::Null)
        }
        IndexDetails::Vector {
            property,
            dimension,
            metric,
        } => (
            "vector",
            std::slice::from_ref(property),
            Datum::Integer(*dimension as i64),
            text(metric.name()),
        ),
        IndexDetails::Property { property } => (
            "property",
            std::slice::from_ref(property),
            Datum::Null,
            Datum::Null,
        ),
        IndexDetails::Unique { property } => (
            "unique",
            std::slice::from_ref(property),
            Datum::Null,
            Datum::Null,
        ),
    };
    vec![
        text(index.name()),
        text(kind),
        label,
        relationship_type,
        Datum::list(properties.iter().map(|property| text(property)).collect()),
        dimension,
        metric,
    ]
}

impl Search {
    pub(crate) fn signature(self) -> &'static Signature {
        Builtin::Search(self).signature()
    }

    fn element(self) -> ElementKind {
        match self {
            Self::KeywordNodes | Self::VectorNodes => ElementKind::Node,
            Self::KeywordRelationships | Self::VectorRelationships => ElementKind::Relationship,
        }
    }

    fn call<T: ReadTransaction>(self, tx: &GraphTx<T>, args: &[Datum]) -> Result<Rows, Error> {
        let Some((index, query, limit)) = self.arguments(args)? else {
            return Ok(Rows::new());
        };
        let element = self.element();
        let found = match query {
            Query::Text(text) => tx.keyword_search(index, element, text, limit)?,
            Query::Vector(vector) => tx.vector_search(index, element, &vector, limit)?,
        };
        found
            .into_iter()
            .map(|(id, score)| Ok(vec![found_element(tx, element, id)?, Datum::Float(score)]))
            .collect()
    }

    /// The rows of a vector search that keeps only the elements `keep` holds for, best first,
    /// until it has as many as its limit. Each element `keep` passes over leaves room for the
    /// next best one, so the search gives fewer rows only when fewer elements pass.
    pub(crate) fn filtered<T: ReadTransaction>(
        self,
        tx: &GraphTx<T>,
        args: &[Datum],
        mut keep: impl FnMut(&Datum) -> Result<bool, Error>,
    ) -> Result<Rows, Error> {
        let Some((index, Query::Vector(vector), limit)) = self.arguments(args)? else {
            return Ok(Rows::new());
        };
        let element = self.element();
        let mut rows = Rows::new();
        if limit == 0 {
            return Ok(rows);
        }
        for (id, score) in Ranked::new(tx.vector_scores(index, element, &vector)?) {
            let found = found_element(tx, element, id)?;
            if keep(&found)? {
                rows.push(vec![found, Datum::Float(score)]);
                if rows.len() == limit {
                    break;
                }
            }
        }
        Ok(rows)
    }

    fn arguments(self, args: &[Datum]) -> Result<Option<(&str, Query<'_>, usize)>, Error> {
        if args.iter().any(Datum::is_null) {
            return Ok(None);
        }
        let [index, query, Datum::Integer(limit)] = args else {
            return Ok(None);
        };
        let Some(index) = index.text() else {
            return Ok(None);
        };
        let name = &self.signature().name;
        let limit = usize::try_from(*limit).map_err(|_| {
            Error::new(
                ErrorKind::InvalidArgumentValue,
                format!("the limit of `{name}` cannot be negative"),
            )
        })?;
        let query = match (self, query) {
            (Self::KeywordNodes | Self::KeywordRelationships, text)
                if let Some(text) = text.text() =>
            {
                Query::Text(text)
            }
            (Self::VectorNodes | Self::VectorRelationships, Datum::Vector(vector)) => {
                Query::Vector(vector.to_floats())
            }
            (Self::VectorNodes | Self::VectorRelationships, Datum::List(items)) => {
                let vector = items
                    .iter()
                    .map(|item| match item {
                        Datum::Integer(value) => Some(*value as f64),
                        Datum::Float(value) => Some(*value),
                        _ => None,
                    })
                    .collect::<Option<Vec<f64>>>()
                    .ok_or_else(|| {
                        Error::new(
                            ErrorKind::InvalidArgumentValue,
                            format!("the vector of `{name}` must hold only numbers"),
                        )
                    })?;
                Query::Vector(vector)
            }
            (Self::VectorNodes | Self::VectorRelationships, other) => {
                return Err(Error::rejecting_type(
                    ErrorKind::InvalidArgumentValue,
                    format!(
                        "the vector of `{name}` is a vector or a list of numbers, not {}",
                        other.type_phrase()
                    ),
                ));
            }
            _ => return Ok(None),
        };
        Ok(Some((index, query, limit)))
    }
}

enum Query<'a> {
    Text(&'a str),
    Vector(Vec<f64>),
}

fn found_element<T: ReadTransaction>(
    tx: &GraphTx<T>,
    element: ElementKind,
    id: u64,
) -> Result<Datum, Error> {
    let (found, exists) = match element {
        ElementKind::Node => (
            Datum::Node(NodeId(id)),
            tx.node_label_set(NodeId(id))?.is_some(),
        ),
        ElementKind::Relationship => (
            Datum::Relationship(RelationshipId(id)),
            tx.relationship(RelationshipId(id))?.is_some(),
        ),
    };
    if !exists {
        return Err(
            GraphError::Corrupt("an index entry names an element that does not exist").into(),
        );
    }
    Ok(found)
}
