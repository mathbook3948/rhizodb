# Data model

Decides how nodes, relationships, and values are laid out inside the storage layer.

## Background

Every layer above storage, from the executor to the TCK adapter, depends on how a graph maps to keys and bytes. This layout is the most expensive thing to change later, so it is fixed before query features grow on top of it.

## Decisions

- Node and relationship IDs are separate `u64` counters that only grow.
- A deleted ID is never reused.
- Labels, relationship types, and property keys are interned to `u32` tokens in a dictionary table.
- Each kind of token has its own token space.
- The database remembers each committed token that a read transaction looks up, by name and by ID, and a write transaction never adds to that memory.
- A write transaction remembers the tokens it looks up or creates only until it ends.
- The storage trait is an ordered key-value store over a fixed set of tables, and the graph layer is written once on top of it.
- Keys of the relationship chunk and adjacency tables are fixed-width big-endian integers, so key order matches ID order.
- Each relationship is listed twice in adjacency, under its source node for outgoing scans and under its target node for incoming scans.
- An adjacency entry holds the relationship ID and the node at the other end, so a traversal reads no relationship record.
- A relationship record holds its type, its source and target node IDs, its property count, and each property key as varints, each key followed by its tagged value.
- An integer property of a relationship takes a tag of its own and a zigzag varint when that fits in eight bytes, and a record written before still reads its fixed-width integers as they are.
- Relationship records are stored in chunks of 32 consecutive IDs, one entry per chunk under the chunk's number, so a load writes one entry per 32 relationships.
- A chunk holds a layout byte, a checksum, a bitmap of the slots that hold a relationship, and those relationships in columns: their types, sources, and targets, and one column per property key the chunk's relationships hold.
- A column of numbers packs each number in the fewest bits that hold its distance from the column's least, so reading one relationship reads one place of each column.
- A property key's column holds a bitmap of the slots whose relationship holds the key, and its values packed when all are integers or each in its tagged value encoding otherwise.
- A write transaction holds each changed chunk's records whole, as a relationship record encodes them, and lays out the columns when it writes the chunk.
- Every read of a relationship chunk checks its checksum, so a damaged chunk fails as corruption instead of reading as other records.
- A relationship chunk's checksum covers its key, so a chunk read under another key is reported as corruption.
- Relationship chunk checksums are CRC-32, like the node meta, column, and adjacency checksums of the graph layer.
- A chunk without relationships is not stored.
- A chunk stays one value however long its records make it, and a chunk longer than 1 KiB but no longer than a quarter of a block cache shard is read from the block cache once a read has loaded its run, until the cache evicts it, so chunks need no cut into parts the way columns and adjacency segments have.
- A write transaction loads a chunk the first time it changes it and writes the chunks it changed at commit, or all of them earlier once they hold more than 4 MiB of records.
- Opening a database written before relationship chunks moves every relationship record into its chunk, in the opening write transaction.
- Opening a database written before relationship chunk checksums rewrites each chunk with its checksum as a step of the upgrade, and leaves a chunk that already carries one as it is.
- That upgrade fails on a chunk whose records do not decode instead of sealing damage under a valid checksum.
- Opening a database written before chunk columns rewrites each chunk in columns as a step of the upgrade, and that step leaves a chunk already in columns as it is.
- `Database::check` checks every relationship chunk against its checksum, except while the database waits for its writer's upgrade.
- Adjacency is stored per row group, side, run of 16 slots, and relationship type, as one segment in compressed sparse row form, so reading one node's adjacency of one type usually meets one part.
- An adjacency key holds the side, the group, the segment, the relationship type, and the entry, so the segments of one run of slots of every type are one run of keys.
- A segment lists each slot's relationships in ascending ID order, each ID after the first as its distance from the one before and each far node as a varint, all varints in their shortest form.
- A segment is stored as parts that each cover the same run of slots, the longest under which every part fits a page, or one slot when none does, and a part without relationships is not stored.
- A part's key holds its run of slots and its index, so a reader finds the part that holds a slot from the keys of one prefix scan.
- A part holds the end offset of each of its slots but the last, two bytes each, or four when its relationships take more than 64 KiB.
- Reading a node's adjacency of one type is one prefix scan of the segment, and of every type one prefix scan of the run of slots.
- A read reads the value of a part larger than a part may be, which holds one slot and lives apart from its key, only when it reads that slot, so reading a hub's neighbour never reads the hub's part.
- A query that reads the same adjacency prefix twice in a row keeps its entries for its next reads on that side, and still checks each entry only where a read meets it.
- A slot's relationships come out by type and then by ID, outgoing ones before incoming ones.
- A commit that changes a few slots of a segment with stored parts writes one delta per changed slot, which lists the relationships it removes from the parts and the ones it adds.
- Deltas sort before the parts of their segment, so a read of one slot meets its delta before its part and merges them in one pass.
- A segment keeps at most 4 deltas.
- A delta of a slot that shares its part holds at most half a part, and one of a slot with a part larger than a part may be at most the square root of eight times that part's bytes, so a hub that gains one relationship a commit rewrites its part ever more rarely as it grows.
- A commit that would leave more deltas, or a larger one, lays the segment out again and deletes every delta but those within their bound of slots with a part larger than a part may be, at most 4 and the largest parts first.
- Laying a segment out again copies the encoded relationships of each slot no change touched as they are stored, and writes only the parts whose bytes differ, so a change beside a hub does not rewrite the hub's part.
- A commit that leaves a segment without relationships deletes its parts and deltas.
- A write transaction loads a segment, with its deltas, the first time it changes it, and keeps each changed slot as its change against the stored parts until commit.
- A write transaction reads a part larger than a part may be only to read, remove from, or fold its slot, so a commit beside a hub, or one that adds to the hub's delta, never reads the hub's part.
- A commit writes the segments it changed in key order.
- Each adjacency part and delta carries a CRC-32 that covers its key, so a damaged entry or one read under another key is reported as corruption.
- Nodes fall into row groups of 4096 consecutive IDs.
- Each row group with a live node has one node meta chunk, keyed by the group, that holds a live bitmap and each live node's label set.
- A node's labels live only in node meta, and its properties live only in property columns.
- Each distinct set of labels is interned once to a `u32` label set ID in two tables, one by ID and one by labels.
- Label set ID 0 is the empty set and has no stored entry.
- Label sets are never deleted.
- A write transaction stores only the label sets its live nodes have at commit, so a set a node passes through between clauses or statements never reaches the file.
- A node meta chunk lists the label sets its group uses and stores each slot's position in that list, with no positions when the group uses one label set.
- A node meta chunk keeps the live count of its group and of each label in its group.
- Counting the nodes of one label, or all nodes, reads only the counts of each group.
- A count trusts each delta's state in the chunk, and every other read of a delta checks it against the chunk.
- A label scan walks the node meta chunks in group order and yields node IDs in ascending order.
- There is no table from label to node ID.
- A write transaction edits node meta in memory and writes it once, at commit.
- A write transaction decodes all slots of a group only when it rewrites the group's chunk or a read needs every slot.
- A commit that changes a few slots of a group with a stored chunk writes one small delta per changed slot beside the chunk instead of rewriting it.
- A delta holds its slot's state in the chunk and its state now, so a count applies it without reading the chunk's slots.
- A group keeps at most 64 deltas, and a commit that would leave more rewrites the chunk and deletes them.
- A node meta chunk keeps one checksum over its counts and dictionary and one over its slots, so a count checks only the first.
- A node meta chunk holds its group inside its first checksum, and a delta's checksum covers its key, so an entry read under another key is reported as corruption.
- Node meta checksums are CRC-32, which needs no dependency outside the allowed licenses.
- A write transaction reads each ID and token counter once and writes it once, at commit.
- Each row group keeps one property column per property key that a live node of the group holds, stored as segments of 64 slots.
- A segment is stored as one or more parts, keyed by the group, the key, the segment, and the part, with each number in its fewest big-endian bytes.
- A part stays small enough that the storage engine packs four or more parts with their keys into one page, so no stored value spans a page and reading one value copies little.
- A segment that does not fit one part is split into parts that each cover the same run of slots, the longest run under which every part fits, with the last part ending at the end of the segment.
- A part records the run of slots each part of its segment covers, and the first part of a split segment is stored even without values, so a reader finds the part that holds a slot with at most two reads.
- A part holds a presence bitmap of its slots and the values of the present slots in slot order.
- A part whose values all have one type stores them in that type's encoding: booleans as bits, integers and floats as eight bytes each, strings as end offsets and one byte heap.
- A part whose values differ in type, or are of another type, stores each value in its tagged value encoding.
- A value of one of the four column types in a mixed segment reads back as that type, so a segment re-encoded from its values is the same bytes.
- Only a live node's slot holds a property value, so deleting a node removes its value from every column of its group.
- A segment with no value is not stored.
- Each node with properties that differ from its group's segments keeps one delta, keyed by the group and the slot, that holds each such property's value now or that it holds none.
- Deltas sort before every segment, so a load that fills groups in order writes each segment past the end of the column table, where the storage engine packs entries into full pages, and a scan of one column's segments reads no delta.
- A commit writes the column entries of all its groups in key order.
- A commit that creates or changes a few nodes of a group writes or replaces one delta per node and leaves the segments as they are.
- A node created in a transaction holds no stored value, so its delta is written without reading the segments.
- A transaction keeps the properties of the nodes it creates encoded in one buffer per group until it commits, so a large load holds few allocations.
- A delta entry whose value is the segment's value again is dropped, with values compared bit for bit, so `-0.0` and `0.0` differ, and a delta left with no entry is deleted.
- A group keeps at most 64 deltas, and a commit whose changed nodes and the group's stored deltas together number more than 64 folds them into the segments they touch, without first comparing each change with the segments, and deletes the deltas with one range delete.
- A write transaction takes the number of deltas a group stores from the count the last commit that changed the group left in memory, and scans the group's delta keys only for a group no commit changed since the database opened.
- A commit holds the counts while the storage commits, so the next writer cannot read the counts from before it.
- A commit that fails forgets every count, since the storage may hold either side of it.
- The counts record the position in the log of each commit that changed them, and a dropped set of counts starts over from the position the store reads then.
- A read snapshot trusts a group's count when its position is at or past both where the counts started over and the group's last recorded change, and a count of zero lets it read the group's values without looking for deltas.
- A read snapshot that finds no count it can trust loads the group's deltas once and records their number, when its position is at or past the group's last recorded change.
- Starting the counts over reads the store's position while holding them, since a commit publishes while it holds them.
- Applying changes outside a graph transaction, as a replica's `apply` does, leaves no count for a reader to trust while the changes publish, and starts the counts over once they have.
- While several works outside graph transactions overlap, such as an `apply` and a read following a catch-up, the counts start over only when the last of them ends.
- A write transaction and a store without log positions look up each node's delta on its first read, and a query that reads a second node of a group loads all of the group's deltas once.
- A query that reads many values of one column of a group loads and checks its segments once, with one prefix scan, and a query that reads only a few, as a traversal does, reads each in place.
- A query holds what it loaded of columns, deltas, and node meta up to a fixed budget of bytes per kind, and drops what it used longest ago, so its memory does not grow with the groups it reaches.
- A column or node meta chunk the budget dropped is read in place for the rest of the query, since loading it again would copy it over and over when a traversal reaches more groups than the budget holds.
- A traversal that reads more columns in random group order than the budget holds pays for bounded memory with reads in place, since a larger budget only helps once it holds most of the columns the traversal reads.
- A query reads only the columns of the properties it reads.
- Listing a node's properties seeks to the first segment of each column of its group and reads the node's delta.
- Listing a node's or a relationship's property keys, its labels, or a relationship's type decodes no property value.
- A part's checksum covers its key, and a delta's checksum covers its key, so an entry read under another key is reported as corruption.
- Setting a property updates only the indexes on a label of the node that cover that property, and changing a label updates only the indexes on that label.
- Stored property values are null-free.
- Setting a property to null removes it.
- A stored value is a boolean, integer, float, string, byte string, temporal value, or a list of stored values.
- Maps, nodes, relationships, and paths exist only while a query runs.
- The temporal values are the openCypher ones: date, local time, time, local datetime, datetime, and duration.
- Temporal values have nanosecond precision on the proleptic Gregorian calendar, with years from -999,999,999 to 999,999,999.
- A time keeps its UTC offset.
- A datetime keeps its instant and either a UTC offset or an IANA zone name.
- The offset of a datetime in a named zone is derived from the zone's rules at its instant.
- A duration keeps months, days, seconds, and nanoseconds apart.
- The nanoseconds of a duration are always below one second, so a negative duration has negative seconds and a non-negative fraction.
- Time-zone rules come from the IANA database that the jiff crate bundles into the build, so results do not depend on the host.
- A temporal value is stored as its tag and fixed-width big-endian fields: a date as its day number from 1970-01-01, a time of day as nanoseconds since midnight, an offset as signed seconds, an instant as seconds from the Unix epoch and nanoseconds, a zone name as UTF-8 text.
- Adding a stored value type changes the format version, so an older build refuses the database instead of failing on an unknown tag.
- A non-empty list whose items are all floats that single precision holds bit for bit is stored as four bytes a float.
- Stored lists have a fixed nesting limit, enforced on write as well as on read.
- The database records one format version in a metadata table.

## Open

None
