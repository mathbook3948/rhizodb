use std::collections::BTreeMap;
use std::sync::Arc;

use crate::error::Error;
use crate::graph::Properties;
use crate::query::datum::Datum;
use crate::query::datum::PathIds;
use crate::query::datum::owned;
use crate::query::eval::Env;
use crate::query::string::Counted;
use crate::query::string::StringValue;
use crate::query::update::Graveyard;
use crate::query::update::node_own_bytes;
use crate::query::update::property_entry_bytes;
use crate::query::update::relationship_own_bytes;
use crate::result;
use crate::result::Value;
use crate::storage::ReadTransaction;

impl<'e, T: ReadTransaction> Env<'e, T> {
    /// Turns a runtime value into a public value, reading graph elements as they are now and
    /// deleted ones as they were when deleted. With `KEPT`, the query keeps holding the value,
    /// as in a result it gives whole, so the record of each node and relationship read counts
    /// toward what the query may hold as the value copies it.
    pub(crate) fn value<const KEPT: bool>(
        &self,
        value: Datum,
        graveyard: &Graveyard,
    ) -> Result<Value, Error> {
        Ok(match value {
            Datum::Null => Value::Null,
            Datum::Boolean(value) => Value::Boolean(value),
            Datum::Integer(value) => Value::Integer(value),
            Datum::Float(value) => Value::Float(value),
            Datum::String(value) => Value::String(value),
            Datum::LongString(value) => Value::String(StringValue::Shared(value).into_string()),
            Datum::Bytes(value) => Value::Bytes(
                Arc::try_unwrap(value).map_or_else(|value| Vec::clone(&value), Counted::into_inner),
            ),
            Datum::Temporal(value) => Value::Temporal(value),
            Datum::Point(value) => Value::Point(value),
            Datum::Uuid(value) => Value::Uuid(value),
            Datum::Vector(value) => Value::Vector(Arc::unwrap_or_clone(value)),
            Datum::List(items) => Value::List(self.list_value::<KEPT>(owned(items), graveyard)?),
            Datum::Map(entries) => Value::Map(self.map_value::<KEPT>(owned(entries), graveyard)?),
            Datum::Node(id) => Value::Node(self.node_value(id, graveyard, KEPT)?),
            Datum::Relationship(id) => {
                Value::Relationship(self.relationship_value(id, graveyard, KEPT)?)
            }
            Datum::Path(path) => Value::Path(self.path_value::<KEPT>(path, graveyard)?),
        })
    }

    fn list_value<const KEPT: bool>(
        &self,
        items: Vec<Datum>,
        graveyard: &Graveyard,
    ) -> Result<Vec<Value>, Error> {
        let mut values = Vec::with_capacity(items.len());
        for item in items {
            values.push(self.value::<KEPT>(item, graveyard)?);
        }
        Ok(values)
    }

    fn map_value<const KEPT: bool>(
        &self,
        entries: BTreeMap<Arc<str>, Datum>,
        graveyard: &Graveyard,
    ) -> Result<BTreeMap<String, Value>, Error> {
        let mut values = BTreeMap::new();
        for (key, value) in entries {
            values.insert(key.to_string(), self.value::<KEPT>(value, graveyard)?);
        }
        Ok(values)
    }

    fn path_value<const KEPT: bool>(
        &self,
        path: PathIds,
        graveyard: &Graveyard,
    ) -> Result<result::Path, Error> {
        Ok(result::Path::new(
            path.nodes
                .into_iter()
                .map(|id| self.node_value(id, graveyard, KEPT))
                .collect::<Result<_, _>>()?,
            path.relationships
                .into_iter()
                .map(|id| self.relationship_value(id, graveyard, KEPT))
                .collect::<Result<_, _>>()?,
        ))
    }

    fn node_value(
        &self,
        id: crate::graph::NodeId,
        graveyard: &Graveyard,
        kept: bool,
    ) -> Result<result::Node, Error> {
        let record = match graveyard.nodes.get(&id) {
            Some(record) => record.clone(),
            None => self.node(id)?,
        };
        Ok(result::Node {
            id,
            labels: self
                .label_names(record.labels.iter().copied())?
                .into_iter()
                .collect(),
            properties: self.properties(
                &record.properties,
                kept.then(|| node_own_bytes(record.labels.len())),
                graveyard,
            )?,
        })
    }

    fn relationship_value(
        &self,
        id: crate::graph::RelationshipId,
        graveyard: &Graveyard,
        kept: bool,
    ) -> Result<result::Relationship, Error> {
        let record = match graveyard.relationships.get(&id) {
            Some(record) => record.clone(),
            None => self.relationship(id)?,
        };
        Ok(result::Relationship {
            id,
            relationship_type: self.tx.token_name(record.rel_type)?.to_string(),
            start: record.source,
            end: record.target,
            properties: self.properties(
                &record.properties,
                kept.then(relationship_own_bytes),
                graveyard,
            )?,
        })
    }

    fn properties(
        &self,
        properties: &Properties,
        kept: Option<usize>,
        graveyard: &Graveyard,
    ) -> Result<BTreeMap<String, Value>, Error> {
        let Some(own) = kept else {
            return self.map_value::<false>(self.property_map(properties)?, graveyard);
        };
        let mut bytes = own;
        let entries = self.property_map_seeing(properties, |value| {
            bytes = bytes.saturating_add(property_entry_bytes(value));
        })?;
        self.charge(bytes)?;
        self.map_value::<false>(entries, graveyard)
    }
}
