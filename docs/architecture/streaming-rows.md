# Streaming rows

Decides how rows pass from one read clause to the next, so that `LIMIT` and `EXISTS` stop reading once they have their rows and an aggregate holds its groups instead of its input.

## Background

The executor applied each clause to every row before the next clause began, so `MATCH ... LIMIT 1` found every match first and `UNWIND range(1, n) AS i RETURN count(*)` held one row per item. The results and errors of that order are the contract, so any other order must give exactly the same ones.

## Decisions

- A run of read clauses streams, passing each row on as it comes, and one engine serves both a host's cursor and a run that collects every row.
- A streamed run gives exactly the results and errors of applying each clause to every row in turn.
- A clause that might still fail on a row it has not read keeps reading its input to the end, so an early stop never hides an error.
- A streamed run whose error might differ from that order starts over with the clauses applied in turn and gives that run's error.
- Streaming stops at any updating clause, so a write before a `LIMIT` applies to every row it would have applied to.
- A union other than `UNION ALL` runs whole before giving its first row, since it compares rows across its parts.
- A cursor prepared on a database takes a snapshot as each run starts and drops it as the run ends, so an idle statement holds no committed state back from compaction.
- The query code holds a value beside a borrow of it, and a header beside text of any length, through the `self_cell` and `triomphe` crates rather than unsafe code of its own.
- A query counts the bytes of the rows it holds against a per-query budget, and not the rows it already gave, which belong to the host.
- A long string is shared rather than copied when a query reads it, and counts once per query however many rows hold it.
- A run that stays within the budget gives exactly the results and errors of applying the clauses in turn, and the budget error comes in that order too.
- A query stops on `Database::interrupt` or when its time runs out, and looks every few thousand steps of work, including inside long sorts and long list and string operations.
- An interrupt reaches only queries that started before it, so nothing has to reset it.
- A stopped query raises its error at once and never starts over or runs again on one thread, since stopping is not an error of the query.
- A stopped query hands what it held to a detached thread that frees it, so the error returns without waiting for the frees, while a query that ends on its own frees its memory before it returns.
- The commit of a query that updates comes after its last look at the clock and is never stopped.

## Open

- A `DISTINCT` projection without a `LIMIT` holds every row its input gives before it drops duplicates, so a match that finds many paths to few nodes passes the budget instead of streaming.
- A token that stops one query of many, which needs a way to pass options with each query.
- Stopping `Database::import`, `Database::export`, `Database::check`, and backups.
- Lists are compared and measured for the row budget in one go, so a stop can wait for one such pass over a list as large as the value limits allow.
- The check for expressions that cannot fail does not know the type of a property, so arithmetic such as `a.k % 7`, which fails on a string, keeps a `LIMIT` reading to the end.
- Which clauses cannot fail is decided again on every run, since it depends on the parameters and on what the statement deleted.
