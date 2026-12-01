# Parallel reads

Decides how one read query runs on several threads and how it stays identical to running on one.

## Background

A read transaction sees one snapshot, so threads can share it without coordination. Scans, aggregates, and traversals that start from every node of a label spend their time per start node, which splits across cores.

## Decisions

- A clause splits only when it is a non-optional `MATCH` fed by exactly one row, whose first pattern starts from an unbound node that no property index or ID lookup can serve.
- A clause that a scan of relationship chunks answers splits the chunk keys into four ranges for each thread up to the available cores, once the next relationship ID reaches four times the threshold, since a chunk costs a scan less for each relationship than a start node costs a match, and a scan that stops hands the clause to the node split as if it had not run.
- The first range starts below every key and the last one reaches past every key, so the ranges visit each entry of the chunk table exactly once, a key that is not a chunk's among them.
- The ranges fold into partial counts, sums, minimums, and maximums that merge in chunk order, and a sum whose magnitudes add up past the bound of an exact fold leaves the clause to the row path as the serial scan does.
- A range that fails or meets a value only the row path folds makes the whole scan run again on the calling thread, which returns the serial result or error exactly.
- A transaction that holds relationship edits of its own scans its chunks on the calling thread.
- The unit of work is a morsel, a contiguous run of the start nodes in ID order, and each thread takes the next morsel from a shared counter until none are left.
- A morsel holds whole row groups, so each worker reads a group's columns once, unless there are fewer groups than the morsels the threads take, four for each thread up to the available cores and at least one for each thread.
- A row group is then cut into equal parts, as many for each group as those morsels need, so a few uneven groups no longer leave one thread with the largest.
- An aggregation with grouping keys and a projection with `ORDER BY` count only one morsel for each thread there, since every morsel adds groups or a sorted run for the calling thread to merge.
- A part of a cut row group reads only the column segments and deltas of its own slots, so cutting a group adds no reads of the rest of it.
- A morsel restricts the start nodes of that one pattern part, found by identity, so later patterns, subqueries, and pattern predicates read the whole graph as before.
- Each worker evaluates its morsels with the operators the serial path uses, the column scan, the hop aggregate, and the row-at-a-time matcher, through one environment of its own that shares only the transaction, the parameters, and the clocks, and keeps its caches across its morsels.
- An aggregating projection after the match merges per-morsel groups in morsel order, so groups keep the order of their first row and every aggregate sees its values in scan order.
- A worker keeps the values of `sum`, `avg`, and the distinct aggregates other than `min` and `max` instead of folding them, and the merge folds them in scan order, so float sums, integer overflow, and `DISTINCT` give exactly the serial result.
- A worker hands on one value for each `min` and `max` and its collected list for `collect`, and the merge keeps the value or appends the list as if the worker's rows followed the rows merged before them.
- A plain projection runs per morsel without `SKIP` or its trailing filter and with a `LIMIT` of `SKIP` plus `LIMIT`, and the joined rows then go through the full projection once, which keeps ties in scan order.
- A worker keeps the sort keys of the last row an ordered `LIMIT` kept on its earlier morsels, and skips a row of a later morsel that is not ahead of them, since a worker takes its morsels in order and ties rank by morsel.
- That bar is not kept for a `DISTINCT` projection.
- With `LIMIT` and neither `ORDER BY` nor `DISTINCT`, when the match and the items cannot fail on a row past the `LIMIT`, no morsel starts once the finished morsels before it hold the rows the projection keeps.
- A match whose streamed run stops early at a constant `LIMIT` in a projection right after it without `DISTINCT` splits by row group, with morsel `n` being row group `n`, so no start node is listed before the split and no row group past the ones the `LIMIT` needs starts, though a helper finishes one it took before.
- Such a split happens only when some node ID reaches the threshold, and it reads row groups on the calling thread alone until it has read the threshold's start nodes, taking helpers only if the `LIMIT` is not met by then.
- A worker that takes a row group without start nodes moves the shared counter on to the next group that has some, so a run of empty groups is read about once.
- A match whose streamed run stops early in any other way, as at a later `LIMIT`, a `DISTINCT` one, or one that is not a constant, does not split, since the serial run then reads only the start nodes it needs.
- A `DISTINCT` projection without `LIMIT` stays on the calling thread, since joining the morsels would repeat its whole deduplication there.
- A match that feeds any other clause returns its rows per morsel, joined in morsel order.
- A table-wise `CALL`, which heads each block of a `NEXT` chain, never runs per morsel, since it reads all its input rows at once.
- A worker evaluates at least what the serial path would on its morsel, so any error the serial path raises also fails some worker.
- When any worker or the merge fails, the clause runs again on the calling thread, which then returns the serial result or error exactly.
- The calling thread works on morsels too, and a database whose helper threads cannot be started runs every clause on the calling thread.
- Helper threads get a 2 MiB stack.
- A worker that panics re-raises its panic on the calling thread.
- A query that calls a host procedure, any updating query including an updating `CALL` or `NEXT` block, any query in a write transaction, and `MATCH (n) RETURN count(n)` answered from node counts stay on the calling thread.
- `OpenOptions::threads` sets the threads per query, defaulting to the available parallelism, and one or zero keeps every query on the calling thread.
- `OpenOptions::parallel_threshold` sets the start nodes a match needs before it splits, or that a split by row group reads alone before it takes helpers, defaulting to 8192, which is two row groups.
- A threshold below two acts as two, since one start node cannot split.
- Consecutive row groups join one morsel up to a quarter of a thread's share of the start nodes.
- Each database keeps a pool of one thread fewer than `threads` for the helpers of its splits, started by its first split and stopped when it drops, so a split wakes waiting threads instead of spawning them.
- Those threads stay parked with their 2 MiB stacks for the life of the database, so a host that keeps many databases open lowers `threads`.
- A split runs on the calling thread and hands only its helpers to the pool, and it ends once every helper has finished.
- Each database counts the threads running its read queries that may split, callers and helpers alike, but not those of a write transaction or a query that calls a host procedure, and a clause splits only when that count leaves some of `threads` idle, taking at most the idle ones as helpers.
- A clause that finds no idle thread runs on the calling thread without collecting its start nodes for morsels.
- The listed start nodes of a split are collected into a list made for the label's node count up front, so the list is allocated once.
- Tests compare every split query with the serial path on random graphs, and the whole integration suite, the reference evaluator among it, also runs with splitting forced at a threshold of two in `mise run random-deep`.

## Open

- A worker keeps every value of `sum`, `avg`, and the distinct aggregates other than `min` and `max`, so their memory grows with the rows instead of the groups.
- A traversal from a single start node, such as a seek followed by several hops, does not split yet.
