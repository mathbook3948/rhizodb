# Verification

Decides how RhizoDB proves its query results and durability are correct.

## Background

A database that returns wrong results or loses data after a crash is worse than none. Correctness is checked against external references rather than only against our own tests.

## Decisions

- The parts of GQL that overlap with Cypher are verified with the openCypher TCK.
- The TCK is vendored unchanged, with its license and the upstream commit it came from.
- A checked-in list names the TCK scenarios that must pass.
- A scenario that starts or stops passing fails the run until the list is updated.
- TCK error expectations match on error kind and detail, not on whether the error is raised at compile time or at runtime.
- GQL features outside the Cypher overlap are verified with hand-written scenarios in the TCK's format, run by the same runner.
- Each GQL scenario sits in a directory named for the ISO/IEC 39075 clause it checks, and its feature cites that clause.
- The GQL scenarios have their own checked-in list of scenarios that must pass, under the same rule as the TCK's.
- GQL scenarios also cover GQL syntax RhizoDB does not accept yet, so the list shows what is missing.
- The same queries run on LadybugDB and the results are compared.
- LadybugDB is built from the source of a pinned release, never from a prebuilt library it would download.
- The comparison lives in its own crate outside the main workspace, with its own CI workflow.
- The comparison runs in CI on Linux only.
- The comparison crate has its own license policy, which allows the main list plus named exceptions for crates only LadybugDB pulls in.
- The corpus joins a hand-written file, queries generated from a fixed seed, and the TCK scenarios that need no graph.
- Hand-written and generated queries run on one generated graph, which LadybugDB gets with a schema declared before the data loads.
- Every node of the generated graph has an integer primary key, which RhizoDB stores as an ordinary property.
- TCK scenarios that build or read a graph stay out of the corpus, since LadybugDB would need a schema derived for each one.
- Rows are compared as a multiset unless the query orders by every returned column.
- Column names are not compared.
- A null property of a LadybugDB node or relationship counts as absent.
- A checked-in list names every query on which the engines do not agree, and a run fails when an outcome differs from it.
- Each listed query that RhizoDB answers with rows also records a digest of those rows, taken under the same order and list rules as the comparison, so a run fails when RhizoDB's answer changes.
- Each listed difference in returned rows carries the reason the engines differ.
- A query that only one engine accepts is listed with the error it raised.
- Consistency after a forced shutdown is tested.
- Every storage backend passes one conformance suite written against the storage trait.
- Every storage backend is checked against a model of its committed versions over random sequences of transactions, reads, and reopens.
- The own engine's behavior under power loss and I/O errors is tested on the simulated file system.
- Whole GQL workloads with property, keyword, and vector indexes run through the `Database` API on the simulated file system, with a power loss or one failed operation at points sampled from a seed that changes every run, and the recovered file must pass the integrity check, answer as some run of the acknowledged steps with each failed step applied or not, and take writes.
- Those workload tests try at most 16 reorders of unsynced writes at each point, since each reorder reopens and checks the database.
- The own engine runs the same whole GQL workloads with checkpoint and log limits small enough that every step checkpoints and rolls its log over.
- A full disk is simulated by a backend that refuses to grow the file, and the database must fail writes as storage errors, keep reads, and open with every acknowledged step once space returns.
- Node meta is checked against a model of node labels over random sequences of node and label edits, commits, rollbacks, reopens, and power losses.
- A commit that writes node meta is failed at each of its storage operations in turn, and the graph recovered from every power loss must be the one before or after it.
- Node meta is corrupted byte by byte, in its stored entries and in the database file, and every read must then fail as corrupt data or answer as before.
- Property columns are checked against a model of typed and mixed property values over random sequences of value, label, and node edits, commits, rollbacks, reopens, and power losses, with every index entry checked against the properties.
- A commit that writes property column chunks or deltas is failed at each of its storage operations in turn, and the graph recovered from every power loss must be the one before or after it.
- Property column chunks and deltas are corrupted byte by byte, in their encoding, in their stored entries, and in the database file, and every read must then fail as corrupt data or answer as before.
- Each checked-in damaged file input replays on the file it was found on, written by a checked-in program with the last commit of that file's format.
- Every format upgrade from a version that RhizoDB's own engine wrote is tested on a fixture that a checked-in program writes with the last commit whose engine wrote that version, or, for a version that only builds between releases wrote, on a current file rewritten into that version's layout.
- Every fixture is opened through the public API, and its answers to a set of queries, printed by the commit that wrote it, must hold after the upgrade.
- Every file format a release wrote has fixtures that a release of that format wrote, one closed cleanly and one left by an aborted process with commits only in its log, and each upgraded copy must export the dump that the release exported, pass the integrity check, and take writes.
- Every push to `main` runs each randomized test with a fixed number of cases, and a nightly workflow runs a hundred times as many of the storage and integration tests on every CI platform, up to the bound a long test sets for itself.
- A failing case a randomized test finds is checked in, and every later run of that test, on `main` and nightly, replays it.
- A seeded integration test whose cases a seed replays exactly runs each seed listed in its file under `tests/seed-regressions` before its own.
- The parser, the value decoder, damaged database files, random write transactions, and dump import are fuzzed.
- A damaged database file must make opening or the query fail with an error, never panic or hang.
- Every input the fuzzer found a failure with is checked in and replayed by an integration test.
- The fuzz run fails on any panic that escapes RhizoDB, any hang, and any run out of memory.
- The writer slot, the committed index definitions, the exclusive writes of an import, the column delta counts, the node meta and segment parts readers share, catching up with another process, the creation of a session's side file, the election of a session's first process, the reclaim of a dead process's slot, and the tree a joining process holds are explored across thread interleavings with shuttle models that copy each protocol, in a crate of their own, since the library uses `std` primitives.
- The stores and fences of the multi-process session, in claiming a slot, holding a generation, publishing a header, and finding the oldest generation another process holds, are explored with loom models that run the real code over modeled side-file words, in a build made with `--cfg rhizodb_loom`, which `mise run check` runs on every pull request and `mise run loom` runs nightly and before every release in a release build with debug assertions.
- Every public call of a database fails, at each disk operation in turn and from it on, with a kind its docs name or one every call may fail with, never as damaged data, and the same database still reads while the file reopens whole and takes writes after a crash.
- Every call a host can make wrongly, such as opening a file twice, forgetting or moving a transaction, a procedure that panics or calls back into its database, and invalid parameters or index definitions, must fail with an error kind, never panic out of RhizoDB, hang, or corrupt the file.
- Inputs at and past each resource limit run on a 1 MiB stack, the most a query may use, in debug and release builds, with queries nested to the parser's limit on half of it in release, and in a child process where a stack overflow would end the run, so it fails one test instead.
- Isolation is checked by recording histories of concurrent list-append transactions and requiring their dependencies and real-time order to form no cycle.
- Durability through the public API is tested by killing a writing child process and checking that the reopened file holds every reported commit whole, nothing uncommitted, and indexes that agree with the data.
- Backups are tested by killing a child process that writes and backs up in turn, and every backup file it left must open and hold one commit whole.
- Dumps are checked by exporting random graphs with every value type, importing them, and requiring the same elements, IDs, next IDs, and dump bytes, and an index integrity check that passes.
- Random graphs under every index kind are also exported through GQL into a new file, which must answer every query and every index-served query as the source did, after a reopen and a compaction too.
- A power loss or a failed write at sampled points of an import must leave a new file that takes the import again, a file every open refuses as an unfinished import, or the whole dump once the import returned.
- A checked-in dump of each format version must import with known values and export again to its own bytes, and every cut of it must fail to import.
- Host callbacks that panic, procedure bodies and the readers and writers of dumps and snapshots, must give every lock back, in-process and across a session's processes, roll back what they were writing, and leave a file that reopens and passes the check, and a body that uses its own database must get the kinds its thread would.
- Random write transactions through GQL are compared after each transaction with a model of the graph, together with read queries the model answers on its own.
- Random well-typed queries over a random graph are compared with a reference evaluator of the model, and with rewrites of the same query that must give the same answer.
- Those queries also run inside a write transaction with uncommitted edits, with property indexes added and dropped, and on a reopened file.
- Random reading and writing queries over random graphs with mixed property types, nulls, self-loops, and parallel relationships must give one answer in memory and on a file, with and without property indexes, on one thread and on four, before and after a compaction and a reopen, and inside the writing transaction and after its commit.
- Random pairs of queries that the language defines to give the same rows, such as an `OPTIONAL MATCH` and the union of its matches and misses, must give one answer, and each first query and random writes must give one answer on one thread and on four, with property indexes, and after a dump and an import.
- Live heap bytes, counted by a global allocator, must level off over long loops of work that keeps no new data.
- A nightly soak kills a child process that writes large values, so the own engine checkpoints in the background, at random points for twenty minutes, and checks every reopened file against what the child reported.
- Kuzu test files on the empty dataset are vendored unchanged with their license and upstream commit, and their cases run under a checked-in list of cases that must pass, by the TCK's rule.
- The Kuzu runner lets statements that only declare a schema succeed without running, and an expected error matches any error.
- Code and tests taken from other projects keep their source and license.
- Replication is checked by a deterministic simulation of three databases on the simulated file system, seeded, with lost, duplicated, delayed, and reordered changes, partitions, crashes, failed writes during apply, planned handovers, failovers that leave a stale writer, and resyncs.
- The simulation checks that every position a replica reaches is one a writer passed, with the same export, that no replica's term goes back, that any two databases at one term, writer id, and LSN hold the same chain hash and export after every step, and that every database converges on the writer with the same export once faults stop.
- A failed simulation names its seed, and setting `RHIZODB_REPLICATION_SEED` reruns that seed alone.
- A crash at every write point of an apply must leave a position the writer passed, with its export, from which applying the same changes again converges.
- A test kills a child process that applies changes to a replica on disk at varied points and checks each reopened replica the same way.
- A fuzz target damages valid changes, reseals their checksums, decodes them, applies them to a replica, and reads it, and must never panic.
- A fuzz target damages a valid snapshot stream, reseals its chunks, installs it, and reads it, and must never panic or read entries that differ from the source's without an error.
- Another damages a valid snapshot stream and also writes the checksum of every page it carries again, so the install and the reads see malformed pages, and must never panic.
- A fuzz target damages a clean database file and writes every page's checksum again, and another damages one stored graph entry and writes its checksum again, so the parsers behind the checksums see malformed bytes, and both must never panic.
- A fuzz target damages the database file the damaged file test uses, writes every page's checksum again, opens it, and runs that test's probes, and must never panic or hang.
- A fuzz target imports arbitrary bytes and damaged copies of a valid dump, and must never panic.
- A fuzz target runs reading and writing queries with parameters of every value kind, including nodes and paths of IDs that do not exist, and must never panic.
- Every check rejects a wildcard version and a dependency from an unknown registry or git source, and warns on duplicate versions.
- A nightly job checks the workspace's locked dependencies against the RustSec advisories, so a new advisory fails the nightly rather than every pull request.

## Open

- How power loss under a real file system is tested, such as on LazyFS in a nightly job, since the simulated file system models only the syncs the engine asks for and a killed process keeps the page cache.
