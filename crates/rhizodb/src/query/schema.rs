use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::SchemaIndex;
use crate::graph::GraphError;
use crate::graph::GraphTx;
use crate::graph::IndexDetails;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;
use crate::storage::WriteTransaction;

use super::datum::Datum;
use super::eval::Row;
use super::eval::type_error;
use super::plan::SchemaAction;
use super::update::Writer;

const DIMENSIONS: &str = "vector.dimensions";
const SIMILARITY: &str = "vector.similarity_function";

const IGNORED: [&str; 4] = [
    "fulltext.eventually_consistent",
    "vector.quantization.enabled",
    "vector.hnsw.m",
    "vector.hnsw.ef_construction",
];

impl<W: WriteTransaction> Writer<'_, W> {
    fn build(
        &mut self,
        create: impl FnOnce(&mut GraphTx<W>) -> Result<(), GraphError>,
    ) -> Result<(), Error> {
        self.tx.pace_builds(Some(self.now.stop.pace()));
        let built = create(self.tx);
        self.tx.pace_builds(None);
        match built {
            Err(GraphError::Stopped) => Err(self.now.stop.error()),
            built => Ok(built?),
        }
    }

    /// Creates or drops the index that `action` names, on the row the query starts with.
    pub(crate) fn schema(&mut self, action: &SchemaAction, row: &Row) -> Result<(), Error> {
        match action {
            SchemaAction::Create {
                name,
                if_not_exists,
                kind,
                relationship,
                target,
                properties,
                options,
            } => {
                let name = self.index_name(name, row)?;
                let options = match options {
                    Some(options) => self.env().eval(options, row)?,
                    None => Datum::Null,
                };
                if self
                    .tx
                    .index_infos()?
                    .iter()
                    .any(|index| index.name() == name)
                {
                    if *if_not_exists {
                        return Ok(());
                    }
                    return Err(Error::new(
                        ErrorKind::IndexAlreadyExists,
                        format!("an index named `{name}` already exists"),
                    ));
                }
                let target = if *relationship {
                    IndexTarget::RelationshipType(target)
                } else {
                    IndexTarget::Label(target)
                };
                let [property, ..] = properties.as_slice() else {
                    unreachable!("the parser gives an index at least one property")
                };
                match kind {
                    SchemaIndex::Property => {
                        no_options(&options)?;
                        self.build(|tx| tx.create_property_index(&name, target, property))
                    }
                    SchemaIndex::Unique => {
                        no_options(&options)?;
                        self.build(|tx| tx.create_unique_index(&name, target, property))
                    }
                    SchemaIndex::Keyword => {
                        no_options(&options)?;
                        let properties: Vec<&str> = properties.iter().map(String::as_str).collect();
                        self.build(|tx| tx.create_keyword_index(&name, target, &properties))
                    }
                    SchemaIndex::Vector => {
                        let (dimension, metric) = vector_options(&options)?;
                        self.build(|tx| {
                            tx.create_vector_index(&name, target, property, dimension, metric)
                        })
                    }
                }
            }
            SchemaAction::Drop {
                name,
                constraint,
                if_exists,
            } => {
                let name = self.index_name(name, row)?;
                let found = self.tx.index_infos()?.into_iter().find(|index| {
                    index.name() == name
                        && matches!(index.details(), IndexDetails::Unique { .. }) == *constraint
                });
                match found {
                    Some(_) => {
                        self.tx.drop_index(&name)?;
                        Ok(())
                    }
                    None if *if_exists => Ok(()),
                    None => Err(Error::new(
                        ErrorKind::IndexNotFound,
                        format!(
                            "there is no {} named `{name}`",
                            if *constraint { "constraint" } else { "index" }
                        ),
                    )),
                }
            }
        }
    }

    fn index_name(&self, name: &super::plan::Expr, row: &Row) -> Result<String, Error> {
        let value = self.env().eval(name, row)?;
        value.text().map(str::to_owned).ok_or_else(|| {
            type_error(format!(
                "an index name must be a string, not {}",
                value.type_phrase()
            ))
        })
    }
}

fn entries(options: &Datum) -> Result<Option<&BTreeMap<Arc<str>, Datum>>, Error> {
    match options {
        Datum::Null => Ok(None),
        Datum::Map(entries) => Ok(Some(entries)),
        other => Err(type_error(format!(
            "index options must be a map, not {}",
            other.type_phrase()
        ))),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidIndexDefinition, message.into())
}

fn no_options(options: &Datum) -> Result<(), Error> {
    for (key, _) in index_config(options)? {
        if !IGNORED.contains(&key) {
            return Err(invalid(format!(
                "this kind of index takes no setting `{key}`"
            )));
        }
    }
    Ok(())
}

fn index_config(options: &Datum) -> Result<Vec<(&str, &Datum)>, Error> {
    let mut settings = Vec::new();
    for (key, value) in entries(options)?.into_iter().flatten() {
        match &**key {
            "indexProvider" => {}
            "indexConfig" => {
                for (key, value) in entries(value)?.into_iter().flatten() {
                    settings.push((&**key, value));
                }
            }
            other => return Err(invalid(format!("an index takes no option `{other}`"))),
        }
    }
    Ok(settings)
}

fn vector_options(options: &Datum) -> Result<(usize, VectorMetric), Error> {
    let mut dimension = None;
    let mut metric = VectorMetric::Cosine;
    for (key, value) in index_config(options)? {
        match key {
            DIMENSIONS => {
                dimension = Some(match value {
                    Datum::Integer(dimension) => usize::try_from(*dimension)
                        .map_err(|_| invalid("`vector.dimensions` must be positive"))?,
                    other => {
                        return Err(type_error(format!(
                            "`vector.dimensions` must be an integer, not {}",
                            other.type_phrase()
                        )));
                    }
                });
            }
            SIMILARITY => {
                let name = value.text().ok_or_else(|| {
                    type_error(format!(
                        "`vector.similarity_function` must be a string, not {}",
                        value.type_phrase()
                    ))
                })?;
                metric = [
                    VectorMetric::Cosine,
                    VectorMetric::Euclidean,
                    VectorMetric::DotProduct,
                ]
                .into_iter()
                .find(|metric| metric.name().eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    invalid(format!("there is no vector similarity function `{name}`"))
                })?;
            }
            other if IGNORED.contains(&other) => {}
            other => {
                return Err(invalid(format!(
                    "a vector index takes no setting `{other}`"
                )));
            }
        }
    }
    let dimension = dimension.ok_or_else(|| invalid("a vector index needs `vector.dimensions`"))?;
    Ok((dimension, metric))
}
