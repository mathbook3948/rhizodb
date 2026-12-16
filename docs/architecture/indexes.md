# Indexes

Decides how keyword, vector, and property indexes are stored, kept current, and searched.

## Background

A host that keeps people, places, and tasks for years must find them by words, by meaning, and by property value, not only by label and pattern. An index kept outside the graph can drift from the data it describes, so the indexes live in the database and follow its transactions.

## Decisions

- Every index lives inside the graph, in the same storage as the data it indexes.
- An index is updated in the same write transaction as the labels and properties it covers, so a search never sees an entry that disagrees with committed data.
- A rolled-back transaction leaves every index as it was.
- A search inside a write transaction sees that transaction's own writes.
- A keyword or vector search checks that each element it finds exists and fails with `CorruptData` when one does not, so an index entry that damage left never yields a node or relationship the graph does not hold.
- An index covers the nodes that carry one label or the relationships of one type.
- A keyword or vector index entry is keyed by its element's ID alone.
- Index names are case-sensitive and unique across every kind of index and both kinds of element.
- The host creates and drops indexes with `Database` methods, each in a write transaction of its own.
- The same `Database` method creates an index of one kind over a label or over a relationship type, named by an `IndexTarget`.
- Creating an index fills it from the nodes or relationships already there, in the transaction that records it.
- Creating an index that exists with the same definition changes nothing.
- Creating an index under a name that another definition holds fails with its own error kind.
- Dropping an index removes its definition and every entry in one transaction.
- The database keeps the committed index definitions in memory, and a commit that changes them replaces that copy once its storage commit returns.
- A commit that changes the index definitions holds no lock that reads wait for, and a transaction that begins while it runs reads the definitions from its own snapshot.
- Dropping an index that does not exist succeeds and reports that nothing was dropped.
- `Database::indexes` lists every committed index in byte order of name, with its kind, its label or relationship type, its properties, and the settings of its kind.
- A listed index keeps its fields behind accessors, and its kind is a non-exhaustive enum whose variants are non-exhaustive, so a later kind or setting adds to the API instead of breaking it.
- A keyword index lists its properties once each, in byte order.
- Queries list the indexes their transaction sees with the built-in procedure `db.indexes()`, which yields `name`, `kind`, `label`, `relationshipType`, `properties`, `dimension`, and `metric`, with null for the target and settings an index does not have, and spells the metric as dumps do.
- Each index has an internal ID that keys its entries, so a dropped index's name can be reused at once.
- Queries search an index over a label with the built-in procedures `db.index.keyword.queryNodes(index, query, limit)` and `db.index.vector.queryNodes(index, vector, limit)`.
- Queries search an index over a relationship type with `db.index.keyword.queryRelationships` and `db.index.vector.queryRelationships`, which take the same arguments.
- The procedures over a label yield `node` and `score`, and those over a relationship type yield `relationship` and `score`.
- Searching an index that does not exist, one of the other kind, or one over the other kind of element fails with its own error kind when the query runs.
- A null argument to an index procedure gives no rows.
- A negative limit fails the query.
- Results come in descending score order.
- Equal scores come in ascending element ID order.
- A keyword index covers one or more properties, and an element's document is the terms of all of them together.
- A keyword index reads strings and lists of strings, and ignores values of other types.
- Invisible format characters, the default ignorable code points other than the zero-width joiner, the zero-width non-joiner, and the Hangul fillers, are removed from text before anything else.
- Text is put in Unicode normalization form NFKC before it is split.
- Text splits into words at Unicode word boundaries.
- Words are lowercased.
- A word starts and ends at a grapheme cluster whose first character is a letter or digit, so punctuation that a script change leaves at its edge, and a mark after punctuation, are not part of it.
- A grapheme cluster that starts with whitespace, or with a character that Unicode grapheme rules join to the character before it, separates words.
- A `"` inside a word of stored text, as in a Hebrew acronym, separates words, since a keyword query reads it as the edge of a phrase.
- A run of Hangul, Han, Hiragana, Katakana, or a script that Unicode line breaking leaves to a dictionary, such as Thai, Lao, Khmer, or Myanmar, is indexed as its overlapping pairs of units and its single units.
- A unit of such a run is a grapheme cluster, except in Hangul.
- Such a run starts at a grapheme cluster whose first character is a letter.
- Digits of such a script are words, not part of a run.
- A unit of a Hangul run is a syllable or a jamo left over after normalization, with the marks and joiners of its grapheme cluster that follow it.
- A query run looks for its pairs of units, or for its one unit when it has one.
- No text is split with a word dictionary.
- Text between two `"` characters in a keyword query is a phrase.
- An unclosed `"` starts a phrase that runs to the end of the query.
- A phrase matches an element that holds its terms at the same distances from one another as in the query, inside one string value.
- A word directly followed by `*` outside a phrase is a prefix.
- A prefix matches every term that starts with it.
- A `*` after a run of Hangul, Han, kana, or another paired script changes nothing.
- A keyword query matches an element that holds any of its terms, prefixes, or phrases.
- Keyword queries offer no fuzzy matching of misspelled terms.
- Keyword matches are ranked by BM25.
- A phrase is ranked as one term whose occurrences are the phrase's.
- A prefix is ranked in each element by the best of the terms it matches there.
- Each keyword index keeps its element count and total term count.
- The postings of one term are stored in blocks of 128 consecutive element IDs, one entry per term and block.
- A write transaction holds each posting block it changes and writes it once at commit, or earlier when the held blocks grow past a bound.
- Each posting keeps its element's term count.
- Each posting keeps the positions of its term in the element.
- Each indexed element keeps the terms it was indexed under.
- Removing an element from a keyword index deletes the terms it kept, without tokenizing again.
- The database records which tokenizer built its keyword indexes, as the tokenizer's version, the Unicode version of each table it reads, and its terms and their positions for a fixed probe text that exercises those tables.
- A process tokenizes the probe text once and keeps the fingerprint for every later open, since it depends on the build alone.
- Opening a database recorded with another tokenizer as its writer rebuilds every keyword index as a step of its upgrade, in commits of bounded size that resume after a crash.
- That rebuild records the current tokenizer.
- Changing what the tokenizer produces on purpose raises its version.
- The word segmentation and normalization crates take any semver-compatible version, and one whose Unicode tables change the tokenizer's output rebuilds keyword indexes through the recorded tokenizer.
- A vector index covers one property and has a fixed dimension and one metric: cosine, euclidean, or dot product.
- An element is in a vector index when the property is a list of finite numbers of the index's dimension whose length is small enough that no score can overflow, and under cosine large enough that no product of lengths can underflow.
- Any other value leaves the element out of the vector index without an error.
- A query vector that breaks the same rules fails the query.
- Vectors are stored in a table of their own, so a search reads no node or relationship records.
- A vector index stores a vector in four bytes a number when single precision holds each of its numbers bit for bit, as a property list of such floats is stored, and in eight otherwise, so it keeps every number exactly and scores as before.
- The index's dimension tells the two widths apart by the stored length, so a vector carries no width mark.
- Opening a database written before graph format 18 stores each vector that fits in four bytes a number as a step of the upgrade, and the step leaves a vector already in four bytes as it is, so it can restart from its beginning.
- Vector search is exact: each query reads and scores every vector in its index.
- A keyword or vector search keeps only the best results it has scored so far, so its memory follows its limit rather than the index size, and a score below the worst of them costs one comparison.
- RhizoDB offers no approximate vector index, such as HNSW.
- A host with more vectors than one query can scan keeps an approximate index of its own outside the database and reads the elements it returns by ID.
- The score is higher for closer vectors: the cosine similarity, the dot product, or the negative euclidean distance.
- The integrity check derives every index entry from the nodes and relationships and compares it with the stored entries byte for byte.
- An entry under an ID that more than one index holds, which the check reports as a duplicate, is judged only by whether it is there, since each of those indexes builds its own value for it.
- A property index covers one property, and the host creates it with `Database::create_property_index`.
- A unique index is a property index that holds each value for at most one element, and the host creates it with `Database::create_unique_index`.
- A unique index is its own kind of index: `Database::indexes` lists it as `IndexDetails::Unique`, and `db.indexes()` and dumps name its kind `unique`.
- Two elements hold the same value in a unique index exactly when their property index keys are equal, so `=` decides it, an integer and a float of one number collide, and an element without the property or with NaN holds no value.
- Each write transaction keeps the values it stored in its unique indexes, and the end of each statement and each commit reads every one of them back from the index and fails with `UniqueViolation` when two elements hold it.
- So a statement may pass through a shared value, as a swap of two values does, and a value freed earlier in the statement may go to a new element.
- A unique index violation rolls back the whole transaction, as any failed query does, so a host learns of it at the statement that caused it.
- Creating a unique index over elements that already share a value fails with `UniqueViolation` after one ordered scan of its entries, holding no values in memory.
- Queries look values up through a unique index as through any property index, and a pattern part uses either when both cover its property.
- The integrity check reports two stored entries of one value in a unique index, read from the entries in key order.
- A write transaction creates indexes of every kind too, so they commit with its other writes or roll back with them, and a failed creation rolls back the whole transaction as a failed query does.
- A property index entry is keyed by the index ID, the key of the property value, and the element ID.
- Two property values have the same key exactly when `=` holds between them.
- An integer and a float of the same number have the same key.
- A number in the range of integers is keyed by its whole part and the exact fraction left over.
- A float outside the range of integers is keyed by its bits, below or above every number in that range.
- NaN, and a list that holds NaN, is left out of a property index.
- Keys of values that `<` orders sort in that order, inside one family of comparable types.
- A string or byte string is keyed by its bytes with zeros escaped and a terminator after them.
- A time is keyed by its instant and then its offset, and a datetime by its instant, then its offset, then its zone.
- A list is keyed by the keys of its items and an end marker.
- Queries never name a property index, and a query uses one whenever its conditions allow.
- A `MATCH` or `MERGE` pattern part uses a property index over the label of its start node or the type of its first relationship, and a `MATCH` part may start at any of its nodes, as `docs/architecture/pattern-starts.md` decides.
- A pattern part that uses an index over a relationship type starts at the ends of the relationships the index returns.
- The conditions a property index serves are a property in the pattern's map and `=`, `IN`, `<`, `<=`, `>`, and `>=` on the property in the `WHERE` of the `MATCH`, alone or joined by `AND`.
- A served condition compares the property with an expression that reads no variable the pattern part or a later one binds.
- A served condition's expression is evaluated once per incoming row, so it must give every element the same value: an expression that calls `rand()` or a realtime clock, or holds a subquery, a pattern, or a pattern comprehension, leaves the condition to the scan.
- `id()` compared with `=` or `IN` in the `WHERE` of a `MATCH` reads the node, or the ends of the relationship, by ID.
- A pattern part tries an ID lookup first, then an index lookup by `=` or `IN`, then an index range, then the label scan.
- A comparison that is never true, such as one with null, NaN, a byte string, or a duration, makes an index lookup return nothing.
- An order comparison with a list, or a value that fails to evaluate, leaves the lookup to the label scan, while `=` and `IN` look a list up in the index.
- A query applies every condition to each element an index or ID lookup returns, except the pattern map entry whose `=` an index lookup served, since equal keys mean `=` holds.
- A query reads the one `id()` equality that an ID lookup of the start node served as true for the node the lookup returns, since that node's ID is the value it compares.
- A pattern map that repeats a key looks up its last entry for that key, which is the one the map holds.
- Elements that an index or ID lookup returns are matched in ascending ID order, as a label scan matches them.
- A value error in a condition is raised only for the elements a lookup returns, not for the elements it skips.

## Open

None
