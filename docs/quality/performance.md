# Performance

Decides how RhizoDB's speed is measured and compared.

## Background

RhizoDB's speed is only known relative to something, and the numbers will decide which optimizations come next. A benchmark that favors one side or hides a wrong answer would send that work in the wrong direction.

## Decisions

- Embedded engines always run, and server engines run only when given a URL, never in CI.
- Every engine builds from pinned sources, and LadybugDB's extensions are built from source, never downloaded.
- Every engine gets one seeded generated graph that is neutral to any query language.
- Embedded engines store their databases as files, never in memory, and keep their default commit durability.
- Each engine is measured on its own best path, and the path every engine shares is reported beside it.
- Each engine uses its own prepared and parameterised form of a query where it has one.
- Every input and extension is prepared before the clock starts, and every returned row is walked inside it.
- A workload with no form in an engine's language is reported as unsupported for that engine, never as a failure.
- Each workload is warmed up, repetitions alternate which engine goes first, and each reported run follows an unreported run of the same workload, so no engine inherits another's CPU caches.
- A workload reports the median and the range, not the mean.
- Every engine's result is fingerprinted and must agree with RhizoDB's, and a disagreement fails the run.
- A difference that comes from an engine's semantics is removed with a per-engine query override, not by loosening the comparison.
- Index search results are compared with the exact answer computed from the dataset, and an engine that searches exactly must have full recall.
- Write workloads time closing the database too, and mutating workloads start from a fresh copy flushed to disk.
- Reopening is measured with a warm page cache.
- A claim about a speedup needs its limiter named from a profile.
- The README's table compares RhizoDB with LadybugDB alone and shows every chosen workload whichever engine wins, with the machine and the date.
- Every other engine goes to a table of its own in the benchmark crate.
- The benchmark builds with one codegen unit, so a change to unrelated code cannot move a measurement through how the compiler splits the crate.

## Open

None
