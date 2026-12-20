use crate::storage::ReadTransaction;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::ValueKinds;

use super::ColumnReader;
use super::GraphError;
use super::GraphTx;
use super::Label;
use super::NodeId;
use super::NodeRecord;
use super::Properties;
use super::RelationshipId;
use super::RelationshipRecord;
use super::Token;
use super::decode_u64;
use super::keys;

impl<T: ReadTransaction> GraphTx<T> {
    /// The IDs the next created node and relationship take.
    pub(crate) fn next_ids(&self) -> Result<(u64, u64), GraphError> {
        Ok((
            self.stored_counter(keys::NEXT_NODE_ID_KEY)?,
            self.stored_counter(keys::NEXT_RELATIONSHIP_ID_KEY)?,
        ))
    }

    /// Fails with [`GraphError::ImportIncomplete`] when an import into the graph began and never
    /// committed its last batch.
    pub(crate) fn refuse_incomplete_import(&self) -> Result<(), GraphError> {
        match self
            .transaction
            .get(Table::Metadata, keys::IMPORT_IN_PROGRESS_KEY)?
        {
            Some(_) => Err(GraphError::ImportIncomplete),
            None => Ok(()),
        }
    }

    /// Every kind of value the graph ever stored, including values deleted since.
    pub(crate) fn value_kinds(&self) -> Result<ValueKinds, GraphError> {
        match self
            .transaction
            .get(Table::Metadata, keys::VALUE_KINDS_KEY)?
            .as_deref()
        {
            Some(&[bits]) => Ok(ValueKinds::from_bits(bits)),
            Some(_) => Err(GraphError::Corrupt(
                "the stored value kinds are not one byte",
            )),
            None => Ok(ValueKinds::NONE),
        }
    }

    fn stored_counter(&self, key: &[u8]) -> Result<u64, GraphError> {
        match self.transaction.get(Table::Metadata, key)? {
            Some(bytes) => Ok(decode_u64(&bytes)?),
            None => Ok(0),
        }
    }

    /// Calls `visit` with every node in ascending ID order, with its labels and properties,
    /// holding the IDs of one row group at a time.
    pub(crate) fn visit_nodes(
        &self,
        mut visit: impl FnMut(NodeId, &[Token<Label>], Properties) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        self.visit_node_groups(0, None, |_, ids| {
            let mut reader = ColumnReader::default();
            for id in ids {
                let labels = self
                    .node_labels(*id)?
                    .ok_or(GraphError::Corrupt("a live node has no labels"))?;
                let properties = self.live_node_properties(&mut reader, *id)?;
                visit(*id, &labels, properties)?;
            }
            Ok(true)
        })
    }

    /// Calls `visit` with every relationship in ascending ID order.
    pub(crate) fn visit_relationships(
        &self,
        mut visit: impl FnMut(RelationshipId, RelationshipRecord) -> Result<(), GraphError>,
    ) -> Result<(), GraphError> {
        self.visit_relationship_records(|id, record| visit(id, RelationshipRecord::decode(record)?))
    }
}

impl<T: WriteTransaction> GraphTx<T> {
    fn advance_counter(&mut self, key: &[u8], next: u64) -> Result<(), GraphError> {
        let current = self.next_counter(key)?;
        let held = self
            .counters
            .iter_mut()
            .find(|(held, _)| held == key)
            .ok_or(GraphError::Corrupt("a counter vanished"))?;
        if next < current {
            held.1 = current;
            return Err(GraphError::Corrupt("an ID below the next one was claimed"));
        }
        held.1 = next;
        Ok(())
    }

    /// Creates a node under the ID `id`, which must not be below the next node ID.
    pub(crate) fn create_node_at(
        &mut self,
        id: NodeId,
        record: NodeRecord,
    ) -> Result<(), GraphError> {
        self.advance_counter(keys::NEXT_NODE_ID_KEY, id.0)?;
        let created = self.create_node(record)?;
        if created == id {
            Ok(())
        } else {
            Err(GraphError::Corrupt("a node was created under another ID"))
        }
    }

    /// Creates a relationship under the ID `id`, which must not be below the next relationship
    /// ID.
    pub(crate) fn create_relationship_at(
        &mut self,
        id: RelationshipId,
        record: &RelationshipRecord,
    ) -> Result<(), GraphError> {
        self.advance_counter(keys::NEXT_RELATIONSHIP_ID_KEY, id.0)?;
        let created = self.create_relationship(record)?;
        if created == id {
            Ok(())
        } else {
            Err(GraphError::Corrupt(
                "a relationship was created under another ID",
            ))
        }
    }

    /// Records that the transaction stores values of `kinds`, so that
    /// [`GraphTx::value_kinds`] names them from its commit on.
    pub(crate) fn note_kinds(&mut self, kinds: ValueKinds) -> Result<(), GraphError> {
        if kinds == ValueKinds::NONE {
            return Ok(());
        }
        self.add_kinds(kinds)
    }

    #[cold]
    fn add_kinds(&mut self, kinds: ValueKinds) -> Result<(), GraphError> {
        let known = match self.value_kinds {
            Some(known) => known,
            None => self.value_kinds()?,
        };
        if !known.contains(kinds) {
            self.transaction.put(
                Table::Metadata,
                keys::VALUE_KINDS_KEY,
                &[known.union(kinds).bits()],
            )?;
        }
        self.value_kinds = Some(known.union(kinds));
        Ok(())
    }

    /// Records that an import has begun, which every open refuses until
    /// [`GraphTx::finish_import`] commits.
    pub(crate) fn begin_import(&mut self) -> Result<(), GraphError> {
        Ok(self
            .transaction
            .put(Table::Metadata, keys::IMPORT_IN_PROGRESS_KEY, &[])?)
    }

    /// Moves the node and relationship counters up to `nodes` and `relationships`, and clears the
    /// mark [`GraphTx::begin_import`] wrote.
    pub(crate) fn finish_import(
        &mut self,
        nodes: u64,
        relationships: u64,
    ) -> Result<(), GraphError> {
        self.advance_counter(keys::NEXT_NODE_ID_KEY, nodes)?;
        self.advance_counter(keys::NEXT_RELATIONSHIP_ID_KEY, relationships)?;
        Ok(self
            .transaction
            .delete(Table::Metadata, keys::IMPORT_IN_PROGRESS_KEY)?)
    }
}
