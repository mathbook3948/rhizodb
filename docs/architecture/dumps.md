# Dumps

Decides the logical dump format that `Database::export` writes and `Database::import` reads, and how its versions stay compatible.

## Background

A backup file only opens in a build that reads its storage format, and a host that keeps data for years also needs a copy that outlives formats and that other tools can read. A dump is that copy: text that names every node, relationship, value, and index definition, independent of how the storage lays them out.

## Decisions

- A dump is UTF-8 text with one JSON object per line, so other tools read it without RhizoDB.
- A dump ends with a line that counts its elements, so a dump cut anywhere fails to import instead of importing in part unnoticed.
- A dump keeps node and relationship IDs, and an import gives them back, so a host's references by ID survive a dump and an import, while token, label set, and index IDs stay out.
- Every value keeps its exact type, so an integer and a float stay apart, `-0.0` keeps its sign, and a NaN keeps its payload.
- An import takes a datetime's instant from its local time and offset, so a later change of its zone's rules keeps the instant.
- Export writes one canonical form, so exporting an imported dump gives its bytes back, and import reads any JSON spelling of the same grammar.
- Export reads one snapshot and takes no write lock.
- An import goes only into a database that holds no index and has never held a node or relationship, so every dumped ID is still free.
- An import commits in batches, so its memory is bounded by a batch and the longest line, and a failed import leaves its committed batches behind for the host to discard with the file.
- A file whose import failed or whose process died fails every open but a replica's or one that joins the still-living importer's session, and every export, promotion, and later import, so a partial import never passes for a whole database.
- Every other write, in any process of the session, waits for the whole import, so no other write lands between its batches.
- No line cap is set by default, so every export imports.
- The version is an integer that counts up whenever the format changes, and a new version only adds, such as a value tag or a line type, so every older dump keeps its meaning.
- A build reads every dump version up to its own and refuses a newer one.
- Export writes the oldest version that holds the dump, so a dump that needs nothing newer still imports into an older build.
- An import records the kind of value its dump's version adds, so exporting the copy writes the same version even when the source once stored such a value and no longer holds it.
- Version 2 follows the unique indexes the database holds, not a stored kind, so an import that recreates them needs to record nothing for it.

## Open

None
