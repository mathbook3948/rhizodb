# Engines

RhizoDB against every engine the benchmark crate drives, on the same generated social graph and the same workloads as the README's table.
The embedded engines, LadybugDB, SQLite, DuckDB, and CozoDB, keep their files in a temporary directory with their default durability.
The servers, Neo4j, Memgraph, and FalkorDB, run from pinned images on the same machine, and Memgraph and FalkorDB keep their data in memory.
Every run checks that all engines return the same rows, and each engine loads through its own fastest path.

`mise run bench-servers start` starts the servers and prints the variables that name them, and `mise run bench-engines` measures again and rewrites this table.
Without those variables the table holds the embedded engines only.
The vector index workloads are left out by default, since CozoDB's HNSW index build takes longer than every other workload together, and `BENCH_ENGINES_SKIP=` runs them too.
`mise run bench-servers stop` removes the servers.
This table comes from its own run, apart from the README's, so a row the two share can differ between them.

<!-- engines-table:start -->
Measured on 2026-12-14 on 4 CPUs (Intel(R) Xeon(R) Processor @ 2.30GHz), Linux 6.18.44-fc-v1607, at the `medium` scale (20000 persons, 200000 `KNOWS` edges, 100 cities), with 5 repetitions per workload. Times are medians in milliseconds for the whole workload, lower is better, and a row is marked similar when its ranges of runs overlap, or, for the file size, when the sizes differ by less than 5 percent.

| Workload | RhizoDB | LadybugDB | SQLite | DuckDB | CozoDB | Neo4j | Memgraph | FalkorDB | Fastest |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| Point lookup by id | 0.244 | 0.826 | 0.203 | 43.0 | 3.47 | 65.9 | 34.4 | 17.5 | similar |
| Filtered scan | 0.227 | 0.375 | 3.10 | 0.641 | 19.1 | 6.36 | 4.86 | 1.63 | RhizoDB 1.7x |
| `ORDER BY ... LIMIT` | 0.394 | 0.909 | 3.49 | 0.987 | 32.7 | 8.62 | 20.6 | 5.78 | RhizoDB 2.3x |
| 1-hop neighbours | 0.133 | 0.670 | 0.053 | 11.6 | 1.03 | 23.1 | 8.71 | 5.43 | SQLite 2.5x |
| 1-hop with a relationship property | 0.248 | 0.772 | 0.345 | 13.4 | 1.03 | 29.4 | 9.69 | 5.61 | similar |
| Sum of a relationship property | 0.888 | 1.73 | 6.28 | 0.858 | 56.0 | 143 | 64.7 | 124 | similar |
| 2-hop distinct | 0.407 | 14.8 | 0.664 | 35.6 | 2.74 | 17.8 | 9.01 | 6.14 | RhizoDB 1.6x |
| 3-hop distinct | 3.07 | 39.5 | 5.22 | 54.3 | 33.3 | 28.5 | 12.9 | 11.6 | RhizoDB 1.7x |
| Variable length `*1..3` | 3.96 | 32.2 | 9.42 | 134 | 31.5 | 25.2 | 13.4 | 10.3 | RhizoDB 2.4x |
| Group by city | 2.00 | 2.86 | 10.2 | 5.20 | 67.4 | 11.5 | 15.6 | 7.17 | RhizoDB 1.4x |
| Substring scan of a text property | 13.9 | 33.6 | 86.6 | 63.2 | 459 | 286 | 126 | 75.0 | RhizoDB 2.4x |
| Keyword search | 60.1 | 481 | 195 | 952 | 7031 | 208 | 192 | 110 | RhizoDB 1.8x |
| Small commits | 47.4 | 187 | 67.6 | 655 | 39.5 | 721 | 222 | 154 | similar |
| Bulk update | 9.38 | 10.2 | 31.2 | 7.37 | 62.2 | 66.7 | 10.8 | 9.68 | similar |
| Detach delete | 219 | 390 | 123 | 89.2 | 606 | 668 | 113 | 78.9 | similar |
| Bulk load | 604 | 1132 | 353 | 738 | 3698 | 7545 | 4113 | 11900 | SQLite 1.7x |
| File size after bulk load | 12.9 MiB | 13.0 MiB | 16.4 MiB | 16.3 MiB | 25.5 MiB | n/a | n/a | n/a | similar |
<!-- engines-table:end -->

A row times a whole batch of operations, so compare engines within a row.
A server answers over a local socket, so its times include a round trip that an embedded engine does not pay.
An engine whose language has no form of a workload shows `unsupported`, and a server reports no file size.
