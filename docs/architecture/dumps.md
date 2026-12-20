# Dumps

Decides the logical dump format that `Database::export` writes and `Database::import` reads, and how its versions stay compatible.

## Background

A backup file only opens in a build that reads its storage format, and a host that keeps data for years also needs a copy that outlives formats and that other tools can read. A dump is that copy: text that names every node, relationship, value, and index definition, independent of how the storage lays them out.

## Decisions

- A dump is UTF-8 text with one JSON object per line, each line ended by a line feed.
- The first line is a header with `"type":"header"`, `"format":"rhizodb-dump"`, the format `version`, and the `next_node_id` and `next_relationship_id` of the exported database.
- Index lines follow the header in name order, then node lines in ascending ID order, then relationship lines in ascending ID order.
- The last line is `{"type":"end","nodes":<count>,"relationships":<count>}`, so a dump cut anywhere fails to import instead of importing in part unnoticed.
- An index line holds the `name`, the `index` kind `keyword`, `vector`, `property`, or `unique`, exactly one of `label` and `relationship_type`, and the kind's fields: `properties` in name order, or `property`, plus `dimension` and `metric` for a vector index.
- Version 2 adds the index kind `unique`, so a build that knows only version 1 refuses a dump that holds one instead of importing it without its rule.
- A vector metric is written `cosine`, `euclidean`, or `dot_product`.
- A node line holds its `id`, its `labels` in name order, and its `properties` as an object with keys in name order.
- A relationship line holds its `id`, `relationship_type`, `start` and `end` node IDs, and `properties`.
- A dump keeps node and relationship IDs, and an import gives them back, so a host's references by ID survive a dump and an import.
- Token, label set, and index IDs are internal and stay out of a dump.
- A boolean, a string, and a list are their JSON forms.
- An integer is a JSON number without a fraction or exponent.
- A finite float is the shortest JSON number that reads back as the same bits, always written with a fraction or an exponent, so `1.0` stays a float and `-0.0` keeps its sign.
- A NaN or an infinity is `{"$float":"<16 lowercase hex digits of its bits>"}`, so a NaN keeps its payload.
- A byte string is `{"$bytes":"<lowercase hex>"}`.
- A date is `{"$date":"YYYY-MM-DD"}`, with a year of at least four digits and a `-` before a negative one.
- A local time is `{"$localtime":"HH:MM:SS.nnnnnnnnn"}`, always with nine fraction digits.
- A time is `{"$time":...}`, its local time followed by its offset as `+HH:MM:SS` or `-HH:MM:SS`.
- A local datetime is `{"$localdatetime":...}`, its date and local time joined by `T`.
- A datetime is `{"$datetime":...}`, its local date and time, its offset, and `[zone]` for a datetime in a named zone.
- An import takes the instant of a datetime from its local time and offset, and the zone name from the brackets, so a later change of the zone's rules keeps the instant.
- A duration is `{"$duration":{"months":..,"days":..,"seconds":..,"nanoseconds":..}}`, with the parts as stored and nanoseconds below one second.
- A point is `{"$point":{"srid":..,"x":..,"y":..}}`, with `"z"` after `"y"` for a 3D point and the coordinates written as floats.
- Import refuses a point whose coordinates do not match its SRID's dimensions or lie outside the stored ranges, so it never wraps a longitude.
- Every JSON object in a value position is one of these tagged values, since a property never holds a map.
- Export writes one canonical form, so exporting a dump that export wrote, once imported, gives its bytes back.
- Import reads any JSON spelling of that grammar, whatever its field order, spacing, or escapes, refuses an unknown or repeated field, and accepts a carriage return before each line feed and a missing final line feed.
- An import goes only into a database that holds no index and has never held a node or relationship, so every dumped ID is still free.
- A header's next IDs and every dumped ID are JSON integers in the signed 64-bit range, which the ID counters never pass, so a dump that names a larger one fails as invalid.
- An import creates the indexes first and fills them as elements arrive.
- An import checks its unique indexes at the commit of each batch, so a dump whose elements share a value fails with `UniqueViolation`.
- An import commits a batch of lines at a time, so its memory is bounded by the batch and the longest line.
- A host can cap the bytes of one dump line, and a longer line fails as an invalid dump before it is read whole.
- No line cap is set by default, so every export imports.
- Write transactions on other threads, and in other processes of a multi-process session, wait until an import ends, so no other write lands between its batches.
- A process of a session that takes the write lock gives it back and waits while another live process holds the import lock, since the importing process gives the write lock up between its batches.
- So anything in another process of the session that needs the write lock waits for the whole import, not one batch: a write transaction, a close that checkpoints, and a demotion that polls for the lock until its deadline.
- The importing process takes the import lock and marks that it holds it under its writer mutex, and clears the mark and gives the lock up under it too, so none of its own threads takes the write lock in between and touches the import lock, whose lock the process's own lock would replace.
- An import refuses a thread that holds a write transaction before it takes the import lock, since that thread holds the writer mutex.
- A failed import leaves its committed batches behind, so a host imports into a new file and deletes it on failure.
- The first batch of an import writes a mark into the file's metadata and the last batch clears it, so a file whose import failed or whose process died fails every open and every later import with `ImportIncomplete` instead of passing for a whole database.
- The mark is a metadata key within the current file format, so it needs no format version.
- A replica opens a file with the mark, since the mark is its writer's replicated state and clears when the replica applies the import's last batch, so a replica restarted during an import still catches up.
- A process holds the side file's import lock while it imports, so an open that joins a multi-process session ignores the mark while the importing process lives and refuses it once that process died.
- An open that is alone or first in its session refuses the mark before recovery writes anything, so a refused open leaves the file and its log as it found them.
- A joining open that sees the mark with the import lock free takes that lock shared and reads the mark again on the newest commits before it refuses, since the import may have finished after the open's snapshot.
- Any open that is not a replica's refuses the mark, a fenced writer's included, since a writer that began a newer term reopens fenced.
- An export and a promotion refuse a database with the mark, on a replica too, so a partial import neither becomes a dump that passes for whole nor a writer.
- Export reads one snapshot and takes no write lock.
- The graph keeps one metadata byte with every kind of newer value it ever stored, set by the write that first stores one, so export picks the version without reading the properties.
- The byte never clears, so a database that stored a point and deleted it still writes version 3, which a reader of that version reads the same.
- A malformed or cut dump fails as an invalid dump, a newer version as an unsupported dump version, a used database as not empty, a database with an unfinished import as an incomplete import, and a failing reader or writer as an I/O error.
- An import into a database that takes no write fails as any write there does, read-only or not the writer, before it reads the dump.
- The version is a positive integer that counts up from one whenever the format changes.
- A build reads every dump version up to its own and refuses a newer one.
- A new version only adds, such as a value tag or a line type, so every older dump keeps its meaning.
- Version 3 adds points.
- A UUID is `{"$uuid":"<lowercase 8-4-4-4-12 form>"}`, and import refuses another spelling.
- Version 4 adds UUIDs.
- A vector is `{"$vector":{"type":"<coordinate type>","coordinates":[...]}}`, and import refuses a coordinate that its type does not hold exactly.
- Version 5 adds vectors.
- A build writes the oldest version that holds the dump: version 5 when the database ever stored a vector, version 4 when it ever stored a UUID, version 3 when it ever stored a point, version 2 when the database holds a unique index, and version 1 otherwise, so a dump that needs nothing newer still imports into an older build.

## Open

None
