# Data model

Decides how nodes, relationships, and values are laid out inside the storage layer.

## Background

Every layer above storage, from the executor to the TCK adapter, depends on how a graph maps to keys and bytes. This layout is the most expensive thing to change later, so it is fixed before query features grow on top of it.

## Decisions

- The graph layer is written once over an ordered key-value store with a fixed set of tables.
- Node and relationship IDs are separate counters that only grow and stop below 2^63, so every ID fits the signed 64-bit integer that GQL and a dump hold.
- A deleted ID is never reused.
- Labels, relationship types, and property keys are interned to tokens, each kind in its own space, and a token is never deleted, since counting its uses would cost every commit that writes it.
- Keys hold IDs as fixed-width big-endian integers, so key order matches ID order.
- Nodes fall into row groups of consecutive IDs, and each group stores its live bitmap and label sets as node meta and its properties as one column per property key.
- A node's labels live only in node meta and its properties only in columns, and there is no table from label to node, so a label scan walks node meta in ID order.
- Each distinct set of labels is interned once, a label set ID is never reused, and a set no group names any more is deleted.
- Relationship records are stored in column chunks of consecutive IDs, so a load writes one entry per chunk rather than per relationship.
- Each relationship is listed in adjacency under both its ends, with the node at the other end, so a traversal reads no relationship record.
- Adjacency is stored per row group, run of slots, and relationship type in compressed sparse row form, cut into small parts, and a hub's large slot lives apart from its key, so reading a hub's neighbour never reads the hub's relationships.
- A commit that changes a few slots of a stored node meta chunk, column segment, or adjacency segment writes a small delta per slot beside it, and folds the deltas once a group holds more than a fixed number, so small writes do not rewrite large entries.
- A commit that removes every relationship of a hub's slot stored apart lays its segment out again without the slot instead of keeping a delta beside the part, so no stored adjacency segment is left without relationships, and `compact` lays out again the segments that an earlier release left with such a delta.
- Node meta keeps live counts per group and per label, and metadata keeps a count per relationship type, so counting reads only counts.
- Deleting a node writes no column change and marks its group for erasure, and the values are erased once deleted nodes outnumber live ones or at the next `compact`, so a large delete rewrites no segment and compaction still leaves no byte of a deleted value.
- Every stored chunk, part, and delta carries a checksum that covers its key, so damage or an entry read under another key is reported as corruption.
- A query holds what it loaded up to a fixed budget per kind, so its memory does not grow with the groups it reaches, and readers of committed state share what one statement loaded with later ones.
- `Database::check` checks every table against the others in bounded memory, and tests require it to report the same violations as a check that holds the whole graph.
- Stored property values are null-free, and setting a property to null removes it.
- A stored value is a boolean, integer, float, string, byte string, temporal value, point, UUID, vector, or a list of stored values, and maps, nodes, relationships, and paths exist only while a query runs.
- Temporal values follow openCypher, with nanosecond precision on the proleptic Gregorian calendar.
- A datetime keeps its instant and either a UTC offset or an IANA zone name, and derives a named zone's offset from the zone's rules at its instant.
- Time-zone rules come from the IANA database bundled into the build, so results do not depend on the host.
- A point keeps its coordinate reference system and two or three finite coordinates, and a geographic point keeps its latitude and longitude in range rather than wrapping them.

## Open

None
