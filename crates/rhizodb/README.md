# RhizoDB

[![CI](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml/badge.svg)](https://github.com/mathbook3948/rhizodb/actions/workflows/check.yml)
[![Crates.io](https://img.shields.io/crates/v/rhizodb.svg)](https://crates.io/crates/rhizodb)
[![Documentation](https://docs.rs/rhizodb/badge.svg)](https://docs.rs/rhizodb)
[![License](https://img.shields.io/crates/l/rhizodb)](#license)

English | [한국어](https://github.com/mathbook3948/rhizodb/blob/main/README.ko.md)

An embedded, schemaless property graph database for Rust, queried with GQL.

RhizoDB runs inside your program, with no server to set up. A database is a single file plus its write-ahead log, or can live entirely in memory. You store nodes, relationships, and their properties without declaring a schema first, and query them with ISO GQL, the standard graph query language. Cypher's `CREATE` works too.

```rust
use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

fn main() -> Result<(), rhizodb::Error> {
    let db = Database::in_memory()?;
    db.execute(
        "INSERT (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Grace'})",
        &Parameters::new(),
    )?;

    let result = db.execute(
        "MATCH (a:Person {name: $name})-[:KNOWS]->(b) RETURN b.name AS friend",
        &Parameters::from([("name", "Ada")]),
    )?;
    assert_eq!(result.columns(), ["friend"]);
    assert_eq!(result.rows(), [vec![Value::from("Grace")]]);
    Ok(())
}
```

`Database::open("graph.rhizodb")` keeps the same graph in a file instead.
[`crates/rhizodb/examples`](https://github.com/mathbook3948/rhizodb/tree/main/crates/rhizodb/examples) has more programs: a file-backed social graph with transactions and traversals, keyword and vector search, and a host-registered procedure.
Run one from a clone with `cargo run --example social`.

## Status

RhizoDB is in early development, below 1.0. Think of it as SQLite for graphs: a graph store for Rust programs that want one in-process.
A breaking change to the API or the on-disk format raises the minor version and is listed in [CHANGELOG.md](https://github.com/mathbook3948/rhizodb/blob/main/CHANGELOG.md).
A database written by an older version is upgraded in place the first time a newer version opens it for writing. The [upgrade guide](https://docs.rs/rhizodb/latest/rhizodb/#upgrades) explains what that means for backups.
RhizoDB needs Rust 1.100 or later.

```bash
cargo add rhizodb
```

## Features

* GQL queries: `MATCH`, `OPTIONAL MATCH`, `INSERT`, `SET`, `REMOVE`, `DELETE`, `MERGE`, `FILTER`, `LET`, variable-length paths, label expressions, every GQL edge orientation, aggregation, ordering with `NULLS FIRST` and `NULLS LAST`, and simple `CASE` branches with lists of values and comparisons.
* Subqueries and query composition: `EXISTS`, `COUNT`, and `COLLECT` subqueries, `CALL { ... }` subqueries, `UNION`, `EXCEPT`, `INTERSECT`, and `OTHERWISE`.
* Values: strings with `||` concatenation and regular expression matching, lists, byte strings, dates, times, datetimes with zones, and durations.
* ACID transactions: one writer and snapshot readers that never block each other, through `begin_read`, `begin_write`, or a one-shot `execute`.
* Crash safe by default: a commit returns only once it is on disk, and tests cut power and kill writers mid-write to check it.
* Corruption is reported, never served: a damaged file fails with `ErrorKind::CorruptData`.
* Property indexes, BM25 keyword indexes with phrases and prefixes, and exact vector indexes, all updated in the same transaction as the data they index.
* Online backups, and a versioned JSON Lines export and import.
* Replication that your program wires up: one writer, replicas that apply and relay its changes, a writer handover that loses no write, and new replicas seeded while writes go on.
* Several processes on one machine can share a database with `OpenOptions::multi_process`. It needs a local file system with byte-range locks and shared mappings.
* Per-query limits on the rows held in memory (1 GiB by default), running time, and stack, so a runaway query fails with an error instead of taking down your program. `Database::interrupt` stops running queries.
* Procedures your program registers, called from queries with `CALL`.
* No `unsafe` code in the `rhizodb` crate. The few unsafe calls for shared memory and file locks live in the small `rhizodb-shm` crate.

## Benchmarks

RhizoDB against [LadybugDB](https://ladybugdb.com/), an embedded graph database written in C++, on a generated social graph, both file-backed with default durability. Every run checks that the two return the same rows, and bulk load uses each engine's fastest path. The workloads are in [`crates/bench`](https://github.com/mathbook3948/rhizodb/tree/main/crates/bench), and `mise run bench-readme` measures again and rewrites the table.

<!-- bench-table:start -->
Measured on 2026-12-01 on 8 CPUs (Apple M1), Darwin 27.2.0, at the `medium` scale (20000 persons, 200000 `KNOWS` edges, 100 cities), with 5 repetitions per workload. Times are medians in milliseconds for the whole workload, lower is better, and a row is marked similar when its ranges of runs overlap, or, for the file size, when the sizes differ by less than 5 percent.

| Workload | RhizoDB | LadybugDB | Faster |
| --- | ---: | ---: | --- |
| Point lookup by id | 0.401 | 0.703 | RhizoDB 1.8x |
| Filtered scan | 0.349 | 0.390 | similar |
| `ORDER BY ... LIMIT` | 0.561 | 0.963 | similar |
| 1-hop neighbours | 0.229 | 0.369 | RhizoDB 1.6x |
| 1-hop with a relationship property | 0.318 | 0.400 | RhizoDB 1.3x |
| Sum of a relationship property | 0.470 | 0.766 | RhizoDB 1.6x |
| 2-hop distinct | 0.593 | 4.20 | RhizoDB 7.1x |
| 3-hop distinct | 3.90 | 20.5 | RhizoDB 5.3x |
| Variable length `*1..3` | 4.24 | 15.4 | RhizoDB 3.6x |
| Group by city | 1.38 | 1.84 | RhizoDB 1.3x |
| Substring scan of a text property | 10.9 | 20.9 | RhizoDB 1.9x |
| Keyword search | 43.2 | 173 | RhizoDB 4.0x |
| Vector search | 164 | 291 | RhizoDB 1.8x |
| Small commits | 1977 | 2204 | RhizoDB 1.1x |
| Bulk update | 23.5 | 52.7 | RhizoDB 2.2x |
| Detach delete | 217 | 357 | RhizoDB 1.6x |
| Bulk load | 408 | 945 | RhizoDB 2.3x |
| File size after bulk load | 12.9 MiB | 13.0 MiB | similar |
<!-- bench-table:end -->

Each row times a whole batch, such as 100 point lookups or 500 small commits, so compare within a row rather than reading a time as one query's latency.
RhizoDB's vector index is exact and LadybugDB's is an HNSW graph, and both found every true nearest neighbour here.
[`crates/bench/ENGINES.md`](https://github.com/mathbook3948/rhizodb/blob/main/crates/bench/ENGINES.md) compares RhizoDB with SQLite, DuckDB, CozoDB, Neo4j, Memgraph, and FalkorDB on the same workloads.

## Development

RhizoDB uses [mise](https://mise.jdx.dev) to pin the Rust toolchain and the check tools.

```bash
mise install
mise run check
```

`mise run check` runs what CI runs on every pull request: formatting, lints, the tests (including the openCypher TCK), the examples, and the repository guards. Slower randomized, crash, and stress tests run with `mise run random`.
Design decisions are in [`docs/`](https://github.com/mathbook3948/rhizodb/blob/main/docs/README.md).
Read [CONTRIBUTING](https://github.com/mathbook3948/rhizodb/blob/main/.github/CONTRIBUTING.md) before contributing, and report security problems as the [security policy](https://github.com/mathbook3948/rhizodb/blob/main/.github/SECURITY.md) describes.

## License

Licensed under either of

 * Apache License, Version 2.0
   ([LICENSE-APACHE](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license
   ([LICENSE-MIT](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally
submitted for inclusion in the work by you, as defined in the Apache-2.0
license, shall be dual licensed as above, without any additional terms or
conditions.
