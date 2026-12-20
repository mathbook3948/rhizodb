# Verification

Decides how RhizoDB proves its query results and durability are correct.

## Background

A database that returns wrong results or loses data after a crash is worse than none. Correctness is checked against external references rather than only against our own tests.

## Decisions

- The parts of GQL that overlap with Cypher are verified with the openCypher TCK, vendored unchanged with its license and upstream commit.
- A checked-in list names the scenarios that must pass, and a scenario that starts or stops passing fails the run until the list is updated.
- TCK error expectations match on error kind and detail, not on whether the error is raised at compile time or at runtime.
- GQL features outside the Cypher overlap are verified with hand-written scenarios in the TCK's format, each citing the ISO/IEC 39075 clause it checks.
- GQL scenarios also cover syntax RhizoDB does not accept yet, so the pass list shows what is missing.
- Kuzu test files are vendored unchanged and run under a pass list by the same rule, with schema-only statements accepted and any error matching an expected one.
- The same queries run on LadybugDB, built from the source of a pinned release, and the results are compared.
- TCK scenarios that build or read a graph stay out of that comparison, since LadybugDB would need a schema derived for each one.
- A checked-in list names every query on which the engines disagree, with the reason, and a run fails when an outcome or RhizoDB's own answer to a listed query changes.
- Every storage backend passes one conformance suite and is checked against a model of its committed versions.
- Power loss, failed I/O, and a full disk are simulated at points sampled from a seed, and the recovered file must pass the integrity check, hold some run of the acknowledged steps, and take writes.
- Each stored structure is checked against a model, failed at each storage operation of a commit, and corrupted byte by byte, and every read must then fail as corrupt data or answer as before.
- A damaged database file must make opening or the query fail with an error, never panic or hang.
- Every file format a release wrote has fixtures that release wrote, closed cleanly and left with commits only in its log, and each must upgrade, export the same dump, pass the integrity check, and take writes.
- A checked-in dump of each format version must import and export again to its own bytes.
- Durability and backups through the public API are tested by killing a writing child process and checking that every reported commit is whole and nothing uncommitted remains.
- When a disk operation fails, every public call fails with an error kind its docs name, never as damaged data.
- Every call a host can make wrongly, and every host callback that panics, must fail with an error kind, give back every lock, and never panic out of RhizoDB, hang, or corrupt the file.
- Inputs at and past each resource limit run on the smallest stack a query may use, in a child process so an overflow fails one test instead of the run.
- Isolation is checked by recording histories of concurrent list-append transactions and requiring their dependencies and real-time order to form no cycle.
- Random queries are compared with a model of the graph and a reference evaluator, with rewrites that must give the same answer, and across memory and file, thread counts, indexes, reopens, compaction, and dump and import.
- Live heap bytes must level off over long loops of work that keeps no new data.
- The concurrency protocols are explored across thread interleavings with shuttle models that copy each protocol, since the library uses `std` primitives, and with loom models that run the real code.
- Replication is checked by a seeded deterministic simulation with lost, duplicated, reordered, and delayed changes, partitions, crashes, and failovers, which must never diverge and must converge once faults stop.
- Every input format a host or file can feed in is fuzzed, and the fuzz run fails on any panic, hang, or running out of memory.
- Every failing case a randomized test or the fuzzer finds is checked in and replayed by every later run.
- Every push to `main` runs each randomized test with a fixed number of cases, and nightly runs many times as many.
- Locked dependencies are checked against the RustSec advisories nightly, so a new advisory fails the nightly rather than every pull request.
- Code and tests taken from other projects keep their source and license.

## Open

- How power loss under a real file system is tested, such as on LazyFS in a nightly job, since the simulated file system models only the syncs the engine asks for and a killed process keeps the page cache.
