use crate::error::Error;
use crate::graph::IndexInfo;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;

use super::Database;

impl Database {
    /// Creates the keyword index `name` over the string properties `properties` of every node
    /// or relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. Text is put in Unicode normalization form NFKC, split into words at
    /// Unicode word boundaries, and lowercased, so a composed accent matches its decomposed
    /// form, and a ligature or a full-width letter matches its plain form. Hangul, Han, kana,
    /// and scripts written without spaces between words, such as Thai, are indexed as
    /// overlapping pairs of letters, so a query finds a word inside a longer run. A letter here
    /// is a grapheme cluster, or in Hangul a syllable or a loose jamo. A property that holds a
    /// list of strings is indexed string by string.
    ///
    /// Search an index over a label with
    /// `CALL db.index.keyword.queryNodes(name, text, limit) YIELD node, score`, and one over a
    /// relationship type with
    /// `CALL db.index.keyword.queryRelationships(name, text, limit) YIELD relationship, score`.
    /// Both match an element that holds any term of `text`, ranked by BM25. Text between two
    /// `"`, as in `"new york" pizza`, is a phrase, which matches only its terms in order and
    /// next to each other inside one string. A word directly followed by `*` outside quotes, as
    /// in `graph*`, matches every term that starts with it. There is no fuzzy matching.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// db.execute(
    ///     "INSERT (:Person)-[:WROTE {note: 'a graph store'}]->(:Paper)",
    ///     &Parameters::new(),
    /// )?;
    /// db.create_keyword_index("notes", IndexTarget::RelationshipType("WROTE"), &["note"])?;
    /// let result = db.execute(
    ///     "CALL db.index.keyword.queryRelationships('notes', 'graph', 10) YIELD relationship \
    ///      RETURN relationship.note",
    ///     &Parameters::new(),
    /// )?;
    /// assert_eq!(result.rows().len(), 1);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name or no properties, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    pub fn create_keyword_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        properties: &[&str],
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.pace_builds(Some(self.statements.build_pace()));
        tx.create_keyword_index(name, target, properties)?;
        Ok(tx.commit()?)
    }

    /// Creates the vector index `name` over the property `property` of every node or
    /// relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. An element is indexed when the property is a list of `dimension`
    /// finite numbers whose length leaves every score finite, and under
    /// [`VectorMetric::Cosine`] not zero.
    ///
    /// Search an index over a label with
    /// `CALL db.index.vector.queryNodes(name, vector, limit) YIELD node, score`, and one over a
    /// relationship type with
    /// `CALL db.index.vector.queryRelationships(name, vector, limit) YIELD relationship, score`.
    /// Search is exact: each query reads and scores every vector in the index, so its cost
    /// grows with the number of indexed vectors times their dimension. There is no approximate
    /// index. A host with more vectors than one query can scan keeps an approximate index of
    /// its own outside the database and reads the elements it returns by ID, for example with
    /// `MATCH (n) WHERE id(n) IN $ids` or `MATCH ()-[r]->() WHERE id(r) IN $ids`.
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name or a dimension of zero or above `u32::MAX`, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    /// use rhizodb::VectorMetric;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_vector_index("embedding", IndexTarget::Label("Doc"), "vec", 3, VectorMetric::Euclidean)?;
    /// db.execute(
    ///     "INSERT (:Doc {title: 'near', vec: [1.0, 1.0, 1.0]}), (:Doc {title: 'far', vec: [9, 9, 9]})",
    ///     &Parameters::new(),
    /// )?;
    /// let result = db.execute(
    ///     "CALL db.index.vector.queryNodes('embedding', [1.0, 1.0, 0.0], 1) YIELD node, score \
    ///      RETURN node.title, score",
    ///     &Parameters::new(),
    /// )?;
    /// assert_eq!(result.rows(), [vec![Value::String("near".to_owned()), Value::Float(-1.0)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn create_vector_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
        dimension: usize,
        metric: VectorMetric,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.pace_builds(Some(self.statements.build_pace()));
        tx.create_vector_index(name, target, property, dimension, metric)?;
        Ok(tx.commit()?)
    }

    /// Creates the property index `name` over the property `property` of every node or
    /// relationship that `target` covers, and fills it from the ones already there, in one
    /// write transaction. A query that looks a property up by value reads the elements the
    /// index holds for that value instead of every element of the label or type, when it names
    /// the property in the pattern, as in `MATCH (p:Person {id: $id})`, or compares it in the
    /// `WHERE` of the `MATCH` with `=`, `IN`, `<`, `<=`, `>`, or `>=`, as in
    /// `MATCH (p:Person) WHERE p.age >= 18 AND p.age < 30`, against a value that the pattern
    /// does not bind. A pattern that starts at a node of the label, or at a relationship of the
    /// type, uses it.
    ///
    /// Values are found under the same rules as `=` and `<`: an integer finds the float of the
    /// same number, a string sorts by its bytes, and a time or datetime compares by its instant.
    /// NaN, which equals nothing, is not indexed.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    /// use rhizodb::Value;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("person_id", IndexTarget::Label("Person"), "id")?;
    /// db.execute("INSERT (:Person {id: 1, name: 'Ada'}), (:Person {id: 2.0, name: 'Grace'})", &Parameters::new())?;
    /// let parameters = Parameters::from([("id".to_owned(), Value::Integer(2))]);
    /// let result = db.execute("MATCH (p:Person {id: $id}) RETURN p.name", &parameters)?;
    /// assert_eq!(result.rows(), [vec![Value::String("Grace".to_owned())]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Creating an index that exists with the same definition changes nothing. Fails with
    /// [`ErrorKind::IndexAlreadyExists`](crate::ErrorKind::IndexAlreadyExists) when an index of
    /// another definition holds the name, with
    /// [`ErrorKind::InvalidIndexDefinition`](crate::ErrorKind::InvalidIndexDefinition) for an
    /// empty name, and with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    pub fn create_property_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.pace_builds(Some(self.statements.build_pace()));
        tx.create_property_index(name, target, property)?;
        Ok(tx.commit()?)
    }

    /// Creates the unique index `name` over the property `property` of every node or
    /// relationship that `target` covers, in one write transaction. It is a property index
    /// that queries use as they use any other, and it also holds each value for at most one
    /// element: two elements hold the same value when `=` holds between their values, so the
    /// integer 1 and the float 1.0 are the same value. An element without the property, or
    /// with NaN, holds no value, so any number of them may exist.
    ///
    /// Each statement, and each commit, checks the values it wrote. A statement that leaves
    /// two elements with one value fails with
    /// [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) and rolls back the
    /// whole transaction, as any failed query does, while one that only passes through a shared
    /// value, as a swap of two values does, succeeds.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::ErrorKind;
    /// use rhizodb::IndexTarget;
    /// use rhizodb::Parameters;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_unique_index("person_email", IndexTarget::Label("Person"), "email")?;
    /// db.execute("INSERT (:Person {email: 'ada@example.com'})", &Parameters::new())?;
    /// let error = db
    ///     .execute("INSERT (:Person {email: 'ada@example.com'})", &Parameters::new())
    ///     .unwrap_err();
    /// assert_eq!(error.kind(), ErrorKind::UniqueViolation);
    /// let people = db.execute("MATCH (p:Person) RETURN count(p)", &Parameters::new())?;
    /// assert_eq!(people.rows(), [vec![rhizodb::Value::Integer(1)]]);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    ///
    /// Fails with [`ErrorKind::UniqueViolation`](crate::ErrorKind::UniqueViolation) when two
    /// of the elements already there hold one value, and otherwise as
    /// [`Database::create_property_index`] does. A unique index and a property index are
    /// different definitions, so one name cannot hold both.
    pub fn create_unique_index(
        &self,
        name: &str,
        target: IndexTarget<'_>,
        property: &str,
    ) -> Result<(), Error> {
        let mut tx = self.graph.write()?;
        tx.pace_builds(Some(self.statements.build_pace()));
        tx.create_unique_index(name, target, property)?;
        Ok(tx.commit()?)
    }

    /// Drops the index `name` and all its entries in one write transaction. Returns whether an
    /// index of that name existed, so a missing index is not an error.
    ///
    /// Fails with
    /// [`ErrorKind::WriteTransactionOnThisThread`](crate::ErrorKind::WriteTransactionOnThisThread)
    /// when the calling thread holds a write transaction. Like any write, it fails with
    /// [`ErrorKind::ReadOnly`](crate::ErrorKind::ReadOnly) on a database opened read-only and
    /// with [`ErrorKind::NotWriter`](crate::ErrorKind::NotWriter) on a replica or a fenced writer.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexTarget;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("by_id", IndexTarget::Label("Item"), "id")?;
    /// assert!(db.drop_index("by_id")?);
    /// assert!(!db.drop_index("by_id")?);
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn drop_index(&self, name: &str) -> Result<bool, Error> {
        let mut tx = self.graph.write()?;
        let dropped = tx.drop_index(name)?;
        tx.commit()?;
        Ok(dropped)
    }

    /// Every index of the database, in ascending byte order of name, as the last commit left
    /// them. Each names its kind, the label or relationship type it covers, its properties, and
    /// the settings of its kind. Queries list them with `CALL db.indexes()`, which also sees the
    /// indexes its own transaction created or dropped.
    ///
    /// ```
    /// use rhizodb::Database;
    /// use rhizodb::IndexDetails;
    /// use rhizodb::IndexTarget;
    ///
    /// let db = Database::in_memory()?;
    /// db.create_property_index("by_id", IndexTarget::RelationshipType("PAID"), "id")?;
    /// db.create_keyword_index("bios", IndexTarget::Label("Person"), &["bio", "name"])?;
    /// let names: Vec<_> = db.indexes()?.iter().map(|index| index.name().to_owned()).collect();
    /// assert_eq!(names, ["bios", "by_id"]);
    /// let bios = &db.indexes()?[0];
    /// assert_eq!(bios.target(), IndexTarget::Label("Person"));
    /// assert!(matches!(bios.details(), IndexDetails::Keyword { properties, .. } if properties == &["bio", "name"]));
    /// # Ok::<(), rhizodb::Error>(())
    /// ```
    pub fn indexes(&self) -> Result<Vec<IndexInfo>, Error> {
        Ok(self.graph.read()?.index_infos()?)
    }
}
