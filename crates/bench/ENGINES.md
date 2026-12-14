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
| Point lookup by id | 0.374 | 1.00 | 0.289 | 44.1 | 4.00 | 76.2 | 37.8 | 18.8 | similar |
| Filtered scan | 0.449 | 0.625 | 3.57 | 0.941 | 22.7 | 6.19 | 5.57 | 2.12 | similar |
| `ORDER BY ... LIMIT` | 0.642 | 1.20 | 3.73 | 1.19 | 33.4 | 9.29 | 24.6 | 5.96 | RhizoDB 1.9x |
| 1-hop neighbours | 0.324 | 0.798 | 0.100 | 11.1 | 1.65 | 26.6 | 9.63 | 6.66 | similar |
| 1-hop with a relationship property | 0.634 | 0.888 | 0.479 | 11.6 | 1.52 | 24.8 | 9.40 | 5.44 | similar |
| Sum of a relationship property | 1.12 | 1.62 | 6.30 | 0.989 | 55.1 | 123 | 76.3 | 128 | similar |
| 2-hop distinct | 0.650 | 14.2 | 0.846 | 33.9 | 3.92 | 24.8 | 9.45 | 7.13 | similar |
| 3-hop distinct | 3.64 | 45.0 | 5.69 | 59.3 | 34.6 | 38.1 | 15.3 | 13.5 | RhizoDB 1.6x |
| Variable length `*1..3` | 4.72 | 39.4 | 9.61 | 158 | 35.8 | 39.1 | 17.3 | 13.4 | RhizoDB 2.0x |
| Group by city | 2.68 | 4.50 | 12.4 | 6.80 | 88.9 | 15.6 | 19.5 | 9.52 | RhizoDB 1.7x |
| Substring scan of a text property | 18.6 | 49.5 | 142 | 71.3 | 525 | 278 | 120 | 74.1 | RhizoDB 2.7x |
| Keyword search | 62.3 | 502 | 223 | 993 | 7224 | 218 | 174 | 101 | RhizoDB 1.6x |
| Small commits | 50.5 | 218 | 67.6 | 693 | 40.0 | 764 | 222 | 178 | CozoDB 1.3x |
| Bulk update | 8.65 | 9.73 | 29.5 | 7.26 | 60.5 | 68.7 | 11.6 | 9.34 | similar |
| Detach delete | 268 | 395 | 137 | 96.1 | 654 | 741 | 96.1 | 88.0 | similar |
| Bulk load | 740 | 972 | 392 | 726 | 4067 | 6507 | 4099 | 11672 | similar |
| File size after bulk load | 12.9 MiB | 13.0 MiB | 16.4 MiB | 16.3 MiB | 25.5 MiB | n/a | n/a | n/a | similar |
<!-- engines-table:end -->

A row times a whole batch of operations, so compare engines within a row.
A server answers over a local socket, so its times include a round trip that an embedded engine does not pay.
An engine whose language has no form of a workload shows `unsupported`, and a server reports no file size.
