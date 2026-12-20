# Indexes

Decides how keyword, vector, and property indexes are stored, kept current, and searched.

## Background

A host that keeps people, places, and tasks for years must find them by words, by meaning, and by property value, not only by label and pattern. An index kept outside the graph can drift from the data it describes, so the indexes live in the database and follow its transactions.

## Decisions

- Every index lives inside the graph, in the same storage as the data it indexes.
- An index is updated in the same write transaction as the data it covers, so a search never sees an entry that disagrees with committed data, and a rollback leaves it as it was.
- A search inside a write transaction sees that transaction's own writes.
- Creating and dropping an index is part of a transaction, so it commits or rolls back with the transaction's other writes.
- An index covers the nodes of one label or the relationships of one type.
- Index names are unique across every kind of index, and entries are keyed by an internal index ID, so a dropped index's name can be reused at once.
- A keyword search or vector search fails with `CorruptData` on an entry whose element does not exist, rather than yield an element the graph does not hold.
- Keyword text is split at Unicode word boundaries, and runs of scripts written without spaces, such as Hangul, Han, kana, and Thai, are indexed as overlapping pairs and single units, with no word dictionary.
- Keyword queries take phrases and prefixes but offer no fuzzy matching, and matches rank by BM25.
- The database records a fingerprint of the tokenizer that built its keyword indexes, and opening it with a tokenizer that gives other output rebuilds them.
- Vector search is exact, and RhizoDB offers no approximate vector index such as HNSW.
- A host with more vectors than one query can scan keeps an approximate index of its own outside the database and reads the elements it returns by ID.
- A vector index reads a `VECTOR` property as it reads a list of numbers, and a search takes either as its query vector.
- A vector index stores every number exactly, so a search scores what the property holds.
- A value that cannot be indexed, such as a vector of the wrong dimension, leaves its element out of the index without an error.
- Because vector search is exact, the filter of `SEARCH` may be any predicate.
- Two property values share an index key exactly when `=` holds between them, so an integer and a float of the same number collide.
- A unique index is checked at the end of each statement and at commit, so a statement may pass through a shared value, as a swap does.
- Queries never name a property index, and a query uses one whenever its conditions allow.
- The integrity check derives every index entry from the graph and compares it with the stored entries.

## Open

None
