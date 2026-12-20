# Parallel reads

Decides how one read query runs on several threads and how it stays identical to running on one.

## Background

A read transaction sees one snapshot, so threads can share it without coordination. Scans, aggregates, and traversals that start from every node of a label spend their time per start node, which splits across cores.

## Decisions

- Only a match fed by one row whose start no ID or index lookup serves splits, into morsels of consecutive start nodes, or ranges of relationship chunks, that threads take from a shared counter.
- A split gives exactly the serial result: workers use the serial operators, and their rows and groups merge in morsel order.
- Aggregates whose result depends on order, such as float sums, keep their values per worker and fold them in scan order at the merge.
- When any worker or the merge fails, the clause runs again on the calling thread, which gives the serial result or error.
- Updating queries, write transactions, and queries that call a host procedure never split.
- Each database keeps its own pool of helper threads, and a clause takes only threads that no other query of the database is using.

## Open

- A worker keeps every value of `sum`, `avg`, and the distinct aggregates other than `min` and `max`, so their memory grows with the rows instead of the groups.
- A traversal from a single start node, such as a seek followed by several hops, does not split yet.
