use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::RwLock;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::gql::ast::LabelExpr;
use crate::gql::ast::LabelQuantifier;
use crate::graph::ChunkReader;
use crate::graph::ColumnReader;
use crate::graph::GraphError;
use crate::graph::Label;
use crate::graph::LabelReader;
use crate::graph::NodeId;
use crate::graph::NodeRecord;
use crate::graph::PropertyKey;
use crate::graph::RelationshipId;
use crate::graph::RelationshipRecord;
use crate::graph::RelationshipType;
use crate::graph::Target;
use crate::graph::Token;
use crate::graph::TokenKind;
use crate::query::datum::Datum;
use crate::query::plan::Labels;
use crate::query::spatial;
use crate::query::temporals;
use crate::storage::ReadTransaction;

use super::Env;
use super::Names;
use super::Row;
use super::deleted;
use super::keep_token;
use super::kept_token;
use super::type_error;

impl<T: ReadTransaction> Env<'_, T> {
    pub(crate) fn node(&self, id: NodeId) -> Result<NodeRecord, Error> {
        let labels = self
            .with_labels(id, |labels| labels.iter().copied().collect())?
            .ok_or_else(deleted)?;
        let properties = self.node_properties(id)?.ok_or_else(deleted)?;
        Ok(NodeRecord { labels, properties })
    }

    /// Calls `read` with the labels of the node with ID `id`, if there is such a node. A read
    /// started inside `read` looks the labels up on its own.
    pub(crate) fn with_labels<R>(
        &self,
        id: NodeId,
        read: impl FnOnce(&[Token<Label>]) -> R,
    ) -> Result<Option<R>, Error> {
        let Ok(mut reader) = self.caches.labels.try_borrow_mut() else {
            return Ok(self.tx.node_labels(id)?.map(|labels| read(&labels)));
        };
        Ok(self.tx.with_labels(&mut reader, id, read)?)
    }

    pub(crate) fn label_token(&self, name: &str) -> Result<Option<Token<Label>>, Error> {
        self.token(name, &self.tokens.labels, &self.caches.label_tokens)
    }

    pub(crate) fn rel_type_token(
        &self,
        name: &str,
    ) -> Result<Option<Token<RelationshipType>>, Error> {
        self.token(name, &self.tokens.rel_types, &self.caches.rel_type_tokens)
    }

    fn token<K: TokenKind>(
        &self,
        name: &str,
        program: &RwLock<Names<Token<K>>>,
        own: &RefCell<Names<Token<K>>>,
    ) -> Result<Option<Token<K>>, Error> {
        if let Some(token) = kept_token(program, name) {
            return Ok(Some(token));
        }
        if let Some(token) = own.borrow().get(name) {
            return Ok(Some(token));
        }
        Ok(match self.tx.find_token::<K>(name)? {
            Some((token, true)) => {
                keep_token(program, name, token);
                Some(token)
            }
            Some((token, false)) => {
                own.borrow_mut().insert(name, token);
                Some(token)
            }
            None => None,
        })
    }

    /// The ID of the property index over `property` of the elements `target` covers, if any.
    pub(crate) fn property_index(
        &self,
        target: Target,
        property: Token<PropertyKey>,
    ) -> Result<Option<u32>, Error> {
        if let Some((_, _, index)) = self
            .caches
            .property_indexes
            .borrow()
            .iter()
            .find(|(held, key, _)| *held == target && *key == property)
        {
            return Ok(*index);
        }
        let index = self.tx.property_index(target, property)?;
        self.caches
            .property_indexes
            .borrow_mut()
            .push((target, property, index));
        Ok(index)
    }

    /// One property of the node with ID `id`, or `None` when there is no such node. A `key` of
    /// `None` names a property no node holds.
    pub(crate) fn node_property(
        &self,
        id: NodeId,
        key: Option<Token<PropertyKey>>,
    ) -> Result<Option<Option<crate::value::PropertyValue>>, Error> {
        self.node_property_read(id, key, |cell| cell.to_value())
    }

    fn node_property_read<R>(
        &self,
        id: NodeId,
        key: Option<Token<PropertyKey>>,
        read: impl Fn(crate::graph::Cell<'_>) -> Result<R, GraphError>,
    ) -> Result<Option<Option<R>>, Error> {
        let (Ok(mut labels), Ok(mut columns)) = (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) else {
            return Ok(self.tx.node_property(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
                key,
                read,
            )?);
        };
        Ok(self
            .tx
            .node_property(&mut labels, &mut columns, id, key, read)?)
    }

    /// Every property of the node with ID `id`, or `None` when there is no such node.
    pub(crate) fn node_properties(
        &self,
        id: NodeId,
    ) -> Result<Option<crate::graph::Properties>, Error> {
        let (Ok(mut labels), Ok(mut columns)) = (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) else {
            return Ok(self.tx.node_properties(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
            )?);
        };
        Ok(self.tx.node_properties(&mut labels, &mut columns, id)?)
    }

    fn with_chunks<R>(
        &self,
        read: impl FnOnce(&mut ChunkReader) -> Result<R, GraphError>,
    ) -> Result<R, Error> {
        Ok(match self.caches.chunks.try_borrow_mut() {
            Ok(mut chunks) => read(&mut chunks)?,
            Err(_) => read(&mut ChunkReader::default())?,
        })
    }

    pub(crate) fn relationship(&self, id: RelationshipId) -> Result<RelationshipRecord, Error> {
        self.tx.relationship(id)?.ok_or_else(deleted)
    }

    /// The type of a relationship, which stays readable after the query deleted it.
    pub(crate) fn relationship_type(&self, id: RelationshipId) -> Result<Arc<str>, Error> {
        let rel_type = match self.graveyard.relationships.get(&id) {
            Some(record) => record.rel_type,
            None => self
                .with_chunks(|chunks| self.tx.relationship_type(chunks, id))?
                .ok_or_else(deleted)?,
        };
        Ok(self.tx.token_name(rel_type)?)
    }

    pub(crate) fn label_names(
        &self,
        labels: impl IntoIterator<Item = Token<Label>>,
    ) -> Result<Vec<String>, Error> {
        labels
            .into_iter()
            .map(|label| Ok(self.tx.token_name(label)?.to_string()))
            .collect()
    }

    /// The label names of the node with ID `id`, read without its properties.
    pub(crate) fn node_label_names(&self, id: NodeId) -> Result<Vec<String>, Error> {
        self.with_labels(id, |labels| self.label_names(labels.iter().copied()))?
            .ok_or_else(deleted)?
    }

    /// The property names of the node with ID `id`, ascending, read without their values.
    pub(crate) fn node_keys(&self, id: NodeId) -> Result<Vec<Arc<str>>, Error> {
        let keys = match (
            self.caches.labels.try_borrow_mut(),
            self.caches.columns.try_borrow_mut(),
        ) {
            (Ok(mut labels), Ok(mut columns)) => {
                self.tx.node_property_keys(&mut labels, &mut columns, id)?
            }
            _ => self.tx.node_property_keys(
                &mut LabelReader::default(),
                &mut ColumnReader::default(),
                id,
            )?,
        };
        self.key_names(&keys.ok_or_else(deleted)?)
    }

    /// The property names of the relationship with ID `id`, ascending, read without their
    /// values.
    pub(crate) fn relationship_keys(&self, id: RelationshipId) -> Result<Vec<Arc<str>>, Error> {
        self.key_names(
            &self
                .with_chunks(|chunks| self.tx.relationship_keys(chunks, id))?
                .ok_or_else(deleted)?,
        )
    }

    fn key_names(&self, keys: &[Token<PropertyKey>]) -> Result<Vec<Arc<str>>, Error> {
        let mut names = keys
            .iter()
            .map(|key| Ok(self.tx.token_name(*key)?))
            .collect::<Result<Vec<_>, Error>>()?;
        names.sort_unstable();
        Ok(names)
    }

    pub(crate) fn property_map(
        &self,
        properties: &crate::graph::Properties,
    ) -> Result<BTreeMap<Arc<str>, Datum>, Error> {
        self.property_map_seeing(properties, |_| ())
    }

    /// The properties as a map by key name, with `see` shown each value as the map copies it.
    #[inline]
    pub(crate) fn property_map_seeing(
        &self,
        properties: &crate::graph::Properties,
        mut see: impl FnMut(&crate::value::PropertyValue),
    ) -> Result<BTreeMap<Arc<str>, Datum>, Error> {
        properties
            .iter()
            .map(|(key, value)| {
                see(value);
                Ok((self.tx.token_name(*key)?, Datum::from(value.clone())))
            })
            .collect()
    }

    #[inline]
    pub(crate) fn property_key(&self, key: &str) -> Result<Option<Token<PropertyKey>>, Error> {
        self.token(key, &self.tokens.keys, &self.caches.keys)
    }

    fn element_property(&self, value: &Datum, key: &str) -> Result<Option<Datum>, Error> {
        self.element_property_by(value, self.property_key(key)?)
    }

    /// The property whose key has the token `token`, or none when the key has no token, of
    /// the node or relationship `value`, or `None` when `value` is neither.
    pub(crate) fn element_property_by(
        &self,
        value: &Datum,
        token: Option<Token<PropertyKey>>,
    ) -> Result<Option<Datum>, Error> {
        let stored = match (value, token) {
            (Datum::Node(id), token) => self.node_property_read(*id, token, Datum::of_cell)?,
            (Datum::Relationship(id), Some(token)) => self
                .with_chunks(|chunks| self.tx.relationship_property(chunks, *id, token))?
                .map(|value| value.map(Datum::from)),
            (Datum::Relationship(id), None) => self.tx.relationship(*id)?.map(|_| None),
            _ => return Ok(None),
        };
        Ok(Some(stored.ok_or_else(deleted)?.unwrap_or(Datum::Null)))
    }

    pub(crate) fn property(&self, value: &Datum, key: &str) -> Result<Datum, Error> {
        match value {
            Datum::Null => Ok(Datum::Null),
            Datum::Map(entries) => Ok(entries.get(key).cloned().unwrap_or(Datum::Null)),
            Datum::Node(_) | Datum::Relationship(_) => {
                Ok(self.element_property(value, key)?.unwrap_or(Datum::Null))
            }
            Datum::Temporal(value) => temporals::component(value, key),
            Datum::Point(point) => spatial::component(point, key),
            other => Err(Error::new(
                ErrorKind::PropertyAccessOnNonEntity,
                format!("cannot read property `{key}` of {}", other.type_phrase()),
            )),
        }
    }

    /// Whether a node with labels `found` satisfies `labels`, where `names` gives the names
    /// that each dynamic label holds.
    pub(crate) fn node_has_labels<E>(
        &self,
        found: &[Token<Label>],
        labels: &LabelExpr<E>,
        names: impl Fn(&E) -> &[String],
    ) -> Result<bool, Error> {
        let has = |name: &str| -> Result<bool, Error> {
            Ok(self
                .label_token(name)?
                .is_some_and(|token| found.binary_search(&token).is_ok()))
        };
        labels.matches(
            !found.is_empty(),
            &mut |name| has(name),
            &mut |label, quantifier| quantified(names(label), quantifier, &has),
        )
    }

    /// `labels` with each dynamic label replaced by the names its value on `row` gives. A test
    /// reads every dynamic label of the element it tests, so a value that is not a string or a
    /// list of strings fails the test whatever the rest of the expression decides.
    pub(crate) fn named_labels(&self, labels: &Labels, row: &Row) -> Result<Named, Error> {
        labels.try_map(&mut |label| owned_names(&self.eval(label, row)?))
    }

    /// Whether node `id` satisfies `labels` on `row`, or `None` when the node is gone.
    pub(crate) fn node_labelled_by(
        &self,
        id: NodeId,
        labels: &Labels,
        row: &Row,
    ) -> Result<Option<bool>, Error> {
        if labels.is_dynamic() {
            let named = self.named_labels(labels, row)?;
            self.with_labels(id, |found| {
                self.node_has_labels(found, &named, Vec::as_slice)
            })?
            .transpose()
        } else {
            self.with_labels(id, |found| self.node_has_labels(found, labels, no_names))?
                .transpose()
        }
    }
}

/// Labels whose dynamic labels hold the names their values gave.
pub(crate) type Named = LabelExpr<Vec<String>>;

/// The names of a dynamic label in labels that have none.
pub(crate) fn no_names<E>(_: &E) -> &[String] {
    &[]
}

/// Whether a relationship of type `rel_type` satisfies `labels`, where `names` gives the names
/// that each dynamic label holds.
pub(crate) fn rel_type_matches<E>(
    rel_type: &str,
    labels: &LabelExpr<E>,
    names: impl Fn(&E) -> &[String],
) -> Result<bool, Error> {
    let has = |name: &str| -> Result<bool, Error> { Ok(name == rel_type) };
    labels.matches(true, &mut |name| has(name), &mut |label, quantifier| {
        quantified(names(label), quantifier, &has)
    })
}

fn quantified(
    names: &[String],
    quantifier: LabelQuantifier,
    has: &impl Fn(&str) -> Result<bool, Error>,
) -> Result<bool, Error> {
    for name in names {
        match (quantifier, has(name)?) {
            (LabelQuantifier::All, false) => return Ok(false),
            (LabelQuantifier::Any, true) => return Ok(true),
            _ => {}
        }
    }
    Ok(quantifier == LabelQuantifier::All)
}

/// The names that `value`, as a dynamic label, gives, as [`label_names`] reads them.
pub(crate) fn owned_names(value: &Datum) -> Result<Vec<String>, Error> {
    Ok(label_names(value)?.into_iter().map(str::to_owned).collect())
}

/// The labels or types a dynamic label's value names: the string it is, or each string of the
/// list it is.
pub(crate) fn label_names(value: &Datum) -> Result<Vec<&str>, Error> {
    if let Some(text) = value.text() {
        return Ok(vec![text]);
    }
    let not_names = || {
        type_error(format!(
            "a dynamic label or type must be a string or a list of strings, not {}",
            value.type_phrase()
        ))
    };
    let Datum::List(items) = value else {
        return Err(not_names());
    };
    items
        .iter()
        .map(|item| item.text().ok_or_else(not_names))
        .collect()
}
