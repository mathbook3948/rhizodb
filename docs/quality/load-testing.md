# Load testing

Decides how RhizoDB is measured under concurrent and sustained load, beside the single-client workload suite.

## Background

The workload suite times one client at a time, which hides lock contention, latency spikes, and growth that only shows over minutes of writes. A host that serves many requests needs those numbers before it trusts RhizoDB in production.

## Decisions

- Load scenarios run in the benchmark crate on the same seeded graph as the workload suite: readers alone, readers beside one writer, and a writer alone for minutes.
- Every reader draws its reads from its own seeded sequence, so a run is repeatable.
- Writes never change an answer that a read checks, so every read is compared with the answer computed from the dataset while the writer runs.
- After a run the writer's commits are read back and checked, and the sustained run checks them again after a reopen.
- A wrong answer or an error fails the run.
- Each run starts from a fresh copy of the loaded graph after a warm-up, and repetitions alternate which engine goes first and report medians.
- A run reports tail latency and stalls of reads and commits, not throughput alone, and tracks file sizes and memory over time with checkpoints marked.
- RhizoDB and LadybugDB run by default, each through its own sessions, one per thread.

## Open

- How to measure a graph larger than the machine's memory, which takes longer to load than a session allows.
