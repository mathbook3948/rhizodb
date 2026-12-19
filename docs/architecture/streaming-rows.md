# Streaming rows

Decides how rows pass from one read clause to the next, so that `LIMIT` and `EXISTS` stop reading once they have their rows and an aggregate holds its groups instead of its input.

## Background

The executor applied each clause to every row before the next clause began, so `MATCH ... LIMIT 1` found every match first and `UNWIND range(1, n) AS i RETURN count(*)` held one row per item. The results and errors of that order are the contract, so any other order must give exactly the same ones.

## Decisions

- A run of read clauses that ends at the last projection with a `LIMIT` or an aggregate before a table-wise `CALL` streams, passing each row on to the next clause as it comes.
- A streamed run is a state machine that gives the rows past its last stage one at a time when asked, and a run that passes its rows to a callback asks for them in a loop, so one engine serves both.
- A host's cursor reads through the transaction it was prepared in, or, prepared on a database, takes a snapshot as each run starts that the run's rows own beside the run reading it, so the snapshot ends as the run ends or its rows drop and an idle statement holds no committed state back from compaction.
- The rows of a run on a database keep their snapshot and the run that borrows it in one value built by the `self_cell` crate, since safe code alone cannot hold a value beside a borrow of it, and a snapshot kept by the statement between runs would hold back the space every later commit frees.
- The cursors of a streamed run take the query's environment with each call rather than keep a reference to it, so a run can live beside its environment in a host's cursor.
- A host's cursor applies the clauses of each part up to the last one that holds every row it reads, or the last table-wise `CALL`, as `execute` does, and streams the clauses after it into the rows it gives, so it holds only what those holding clauses hold.
- A host's cursor whose streamed clauses are a match that seeks its start and the plain projection that ends the pipeline projects each match as it is found, as `execute` does, and its search stops at each match it gives, so a hub node's last hop projects and holds only the rows the host reads.
- `execute` passes each match of that fused match and projection straight to its outputs and tests a last hop's matches together, since it takes every one.
- A union other than `UNION ALL` runs whole before the cursor gives its first row, since it compares rows across its parts.
- A cursor whose stream fails with an error that applying the clauses in turn might raise differently applies the part's clauses in turn and gives that run's error, or, when that run succeeds, the rows past those it already gave, so its errors are those of `execute`, and it then holds the rest of that run's rows, as `execute` holds every row.
- A cursor counts the rows it holds toward the budget and not the rows it gave, which belong to the host.
- A match that seeks its start and the plain projection without `DISTINCT`, `ORDER BY`, `SKIP`, `LIMIT`, or a filter that ends the pipeline after it project each match as it comes and keep only the output values, so a short traversal neither copies each matched row whole nor holds it until the projection reads it.
- Such a projection reads an item that is a variable, or a property of a variable that no item sets, straight from the match with the property key looked up once, and copies the match into one reused row only when it has another kind of item.
- A search gives the matches of the last single hop of its last pattern part together when the part binds no path, the hop's node pattern is not bound and names no properties, and its relationship pattern names no properties or only ones no row decides.
- Such a hop reads its node's relationships, tests each one's type, properties, and end labels in order with the end's label looked up once, and stops at the first error, which it raises only after it gave the matches before it.
- The plain projection above and an aggregate over a match take such a hop's matches at once, tested together and completed each in one reused row.
- Every other reader of a match takes such a hop's matches one at a time, and the hop tests a relationship only once the reader asks for its next match, so a `LIMIT` or `EXISTS` that needs one match does not test the rest of a node with many relationships.
- Such a match and projection start over with each clause applied in turn on any error but a stop, as a streamed run does, since projecting each match as it comes may raise an item error before a later match fails.
- Such a match and projection count the output values of each match against the budget, which is what they hold, and not the matched rows, which they never keep.
- The output values of a pipeline's rows reuse each row's own buffer, cut down to the values, so the result counts exactly what its rows hold.
- The run stops at any updating clause, so a write before a `LIMIT` applies to every row it would have applied to, and only the read clauses after it stream.
- An `UNWIND` followed by matches that are ID lookups alone, each of one node pattern with no labels or properties, not optional, and with no condition but the equality of the node's ID, looks up every item's nodes in one pass and keeps only the item and the nodes it found, then builds one row for each item whose lookups all found a live node.
- A `CREATE` right after such lookups creates from the kept items and nodes in one reused row, so the rows between the lookups and the `CREATE` are never built, and it builds the rows it gives only when a clause after it reads them.
- Such a pass starts over with each clause applied in turn when a lookup's value fails, since that match then searches, and on any error but a stop, so its errors are those of applying the clauses in turn.
- Such a pass counts the items and nodes it keeps against the budget instead of whole rows.
- A projection with `ORDER BY` or an aggregate holds what it needs until its input ends and then passes its rows on, and an aggregate holds one state per group.
- A projection with `ORDER BY` evaluates the sort keys of each row as it arrives and, under a `LIMIT`, holds only the `SKIP` plus `LIMIT` rows that rank first so far in a bounded heap.
- Rows that tie on every sort key rank by arrival, as in the stable full sort, so the heap keeps the same rows in the same order.
- A sort, `DISTINCT`, and grouping hold the rows, sort keys, and group keys of one projection end to end in one buffer, with no allocation per row, so a query that stops while it holds many rows frees a few buffers rather than one allocation per row.
- An aggregate's state beyond its counts, its total, and its best value is made only once it keeps a value, so a group of aggregates that keep none stays small.
- An item error of a sorted projection is raised as its row arrives, and its first sort key error only once the input ends, since applying the clauses in turn evaluates the items of every row before any sort key.
- A plain projection with a `LIMIT` stops the clauses before it once it has its rows only when no clause since the last holding projection can fail on a row it has not read, and none of its own items can fail.
- A clause that might still fail on a later row keeps reading its input to the end, evaluating every item that might fail, and only the rows past the limit are dropped.
- An error raised where some earlier clause might still have failed on a later row makes the run start over with its first clause applied to every row and the clauses after it streamed again, which then gives the exact error.
- An aggregate right after a match folds each match into its groups as the match gives it, and when the match might fail, an error the fold raises makes the pair start over with the match applied to every row first, so the match's own error on a later row comes before an aggregate error on an earlier one.
- Whether an expression cannot fail is decided from the plan and the parameters alone: literals, parameters, variables, properties of a variable that only ever holds a node or relationship, `id` and `elementId` of such a variable, comparisons, null tests, label tests, boolean operators, string predicates, `IN` over a fixed list, pattern predicates over such patterns, and arithmetic that cannot fail.
- Arithmetic cannot fail when each operand is a number of a known kind or null: float arithmetic and `^` always qualify, integer `+`, `-`, and `*` never do since they can overflow, integer negation only of a literal or parameter, and integer `/` and `%` qualify only by a literal or parameter divisor that is not zero, and for `/` not -1.
- `id` of a variable that only ever holds a node or relationship gives an integer or null.
- A variable only ever holds an integer or null when `UNWIND` binds it from `range()` or a list literal of integers, `count()` gives it, or a projection or `LET` copies such a variable.
- A variable only ever holds a node or relationship when a pattern binds it as a node or a single relationship, or a projection or `LET` copies such a variable, since every binding has a slot of its own.
- What each variable only ever holds is decided once per plan, when the query binds, and each run decides which clauses cannot fail from that and its parameters.
- After a deletion in the same query, reading a property counts as able to fail, since the element may be gone.
- An expression that reads nothing that varies by row counts as unable to fail once one row evaluated it.
- `EXISTS`, `COUNT`, `COLLECT`, and value subqueries stream their inner clauses from the outer row, and `EXISTS` stops at the first inner row when no unread row could fail.
- A `CALL` subquery that extends each row streams its inner clauses from that row, each `UNION ALL` branch after the one before and only the branch a conditional query chooses, when no branch holds rows of its own for `ORDER BY`, an aggregate, `DISTINCT`, or a table-wise `CALL`.
- A streamed `CALL` subquery gives each inner row as it comes, so a `LIMIT` or `EXISTS` after it reads only the inner rows it needs.
- A streamed `CALL` subquery counts as unable to fail on rows it has not read only when it has one branch whose clauses cannot fail once one row passed them.
- A `CALL` subquery whose branch cannot stream, or whose streamed errors might differ from those of applying its clauses in turn, runs each branch whole for the row.
- A match reads its start nodes one row group at a time, as a column scan or as the row-at-a-time matcher, so a match that stops early reads only the groups it reached.
- `UNWIND range(...)` gives its integers one at a time instead of building the list, while still checking its arguments and the value limits as `range()` does.
- A run that stops early at the projection right after its match may split across threads by row group, as parallel reads decide, and any other run that stops early stays on one thread.
- A query counts the bytes of the rows it holds at once against `OpenOptions::max_query_bytes`: the rows a clause reads, the rows it gives as it gives each one, so a match fails while it expands, the sets of `DISTINCT`, the rows and keys of a sort, and the groups of an aggregate with the values its aggregates keep.
- A held row counts its slots and the bytes of its copied strings and its paths, and a list or map in it counts as one slot, since rows share lists and maps and each one is bounded on its own, so rows that each hold a list or map of their own can take more memory than the count.
- A string longer than 8 KiB and every byte string are shared rather than copied when a query reads them, so a read costs the same whatever the length, and a shorter string is copied, since the header a shared string carries makes its allocation slower than such a copy for a string read once.
- A held row and what an aggregate keeps count a shared string or byte string in them once for the whole query rather than once per row: the first time a row or an aggregate that holds it is counted, the string records the query's ledger and adds its bytes there, so rows that share one long string count it once and a long string read again in each row counts once per read.
- A shared string takes its bytes back from the ledger that counts it as it drops, so the ledger always holds exactly the strings still held, and a string a query reads and drops without holding a row of it is never counted.
- A shared string read from the store keeps its text in one allocation with the header that records its ledger, built by the `triomphe` crate, since safe code alone cannot put a header and text of any length in one allocation, and a ledger that marks strings from outside them keeps a dropped string's memory until it looks for it.
- A property read hands the stored bytes to the query in place, so a long string is copied once, straight into its shared allocation.
- A shared string is a kind of value of its own beside the copied string, so the branch on a value's kind that every match takes already tells the two apart, and a short string costs no more to compare, hash or count than a plain `String`.
- A row counted on a thread that runs no query counts each shared string in full, so a new path that forgets to enter the ledger counts more rather than less.
- The rows of the result count every list and map and every shared string and byte string in them in full, since the result copies them or takes them over, and it counts a string it takes over from a held row only once it has taken it, since the ledger counts the string until then.
- A query records the shared strings and byte strings of its parameters as counted elsewhere, so no row counts them, since the caller holds each parameter already.
- A run that stays within the budget gives exactly the results and errors of applying the clauses in turn, and the budget error is raised in the run's own order, after any error that order raises first.
- A streamed run whose budget error is not one applying the clauses in turn would raise starts over, as for any other such error, and gives the budget error that applying the clauses in turn raises.
- A run that starts over counts the rows its first clause reads once, as for a clause applied alone.
- A worker of a parallel read counts its own morsel, and a budget error on a worker, or a split whose workers together counted more than the budget, makes the clause run again on the calling thread.
- A query split across threads that raises the budget error runs again on one thread and gives that run's outcome, since a split may hold rows that one thread streams.
- A split that holds fewer rows than one thread can give the outcome of applying the clauses in turn where one thread raises the budget error first.
- A query stops once `Database::interrupt` is called after it started or once `OpenOptions::max_query_time` passes, and it looks every few thousand steps of work: each clause it applies, each row of every pass over rows it holds, each node and relationship a `DELETE` removes, the steps of a match, the rows of a scan, the relationships of a fold, the items of `UNWIND` and of list expressions, the rows a procedure returns, and each value of a host procedure's rows as the query reads them in, so a stop while it reads them in skips the rest.
- A pass over held rows, whether it projects, filters, drops duplicates, computes sort keys, combines branches, merges the groups or the kept values of a split, writes, or turns rows into the result, counts each row as it takes it rather than all of them before it starts, so the clock is looked at during the pass and not only before it.
- A streamed run counts a step for each clause each row reaches, as applying the clauses in turn counts each row each clause reads, so a run of any length stops within a step of an interrupt.
- A streamed run takes any number of clauses, so a long run still stops at its `LIMIT` and an aggregate at its end holds its groups rather than its input.
- A function or operator that builds or reads a long list or string, such as `range`, `tail`, a slice, `+`, `IN`, `split`, `replace`, or `toLower`, does it a few thousand items or a few hundred KiB at a time and looks between the parts, and a short one runs in one go.
- `+` and `||` on strings count the length of both operands toward that choice, since a long string that is shared must be copied whole to join it, and `+` of a long string and a number builds the same way.
- A function whose string result is the whole of its string argument, such as `trim` of a string with nothing to trim, gives that string rather than a copy.
- `toLower` cuts a long string only between two ASCII characters that a final sigma does not look past, unless the string holds no capital sigma, so each part lowers as the whole string would.
- A query compares a count of interrupts that it read when it started, so an interrupt never reaches a later query and nothing resets it.
- Held rows, packed buffers, and the edits of a stopped updating query in its own transaction that a stopped query drops go to one detached reaper thread that frees them, so the error returns without waiting for the frees.
- Only a stop reaps: a query that ends or fails on its own frees what it held where it is, so memory is back before it returns and nothing crosses threads.
- Held rows live in `Rows`, a vector of rows that a drop while reaping hands over whole, so the check costs one branch per vector, not per row.
- Every vector of rows a query builds, outputs included, is a `Rows`, and a guard rejects a plain `Vec<Row>` in the query code, so no buffer a stop leaves behind is freed in place.
- Result rows are converted into a buffer that a stop also hands to the reaper, sized up front so the conversion copies no row twice.
- The reaper channel is unbounded, so many stops at once queue their frees behind each other and memory comes back later than the errors do.
- A stopped query raises its error at once, never starts over with each clause applied in turn, and never runs again on one thread, since stopping is not an error of the query.
- A sort counts each row it places in each of its passes, and picking the first rows of a sort for a `LIMIT` counts each row each round looks at, so a query stops within a step while it sorts.
- A sort splits its rows into a power of two of equal runs of 4096 to 8191 rows, about as many as the steps between two looks at the clock, and leaves each run unchecked while it sorts, since each merge pass costs more than the part of the sort it replaces, and runs cut at a fixed 4096 rows take one pass more.
- Merging into a spare buffer starts in whichever buffer makes the last pass end in the rows' own, so a sort copies its rows at most once beyond the merges.
- A sort requires a comparison that tells apart any two rows that are not the same, which ties broken by position give, so a run sorts without the cost of stability and the result is still the one a stable sort gives.
- A merge gallops, copying a stretch from one run after a search, once that run wins several times in a row, so keys with few distinct values merge in about one pass of copies.
- Picking rows gathers the rows equal to its pivot in one range, so a percentile over few distinct values ends after a pass or two.
- The body of a host procedure runs to its end before the query looks again, and the query looks once more before it turns its rows into the result and as it turns each, so a stop during the body or the conversion still fails the query, while the commit of a query that updates comes after that last look and is never stopped.
- Tests stop queries after a set number of steps instead of a time, so where a query stops is the same on every run.
- Tests compare streamed runs with every clause applied in turn, on one thread and split across threads, over random graphs and queries that include failing expressions, and count the matches a run produces to check where it stops.

## Open

- A `DISTINCT` projection without a `LIMIT` holds every row its input gives before it drops duplicates, so a match that finds many paths to few nodes passes the budget instead of streaming.
- A token that stops one query of many, which needs a way to pass options with each query.
- Stopping `Database::import`, `Database::export`, `Database::check`, and backups.
- Lists are compared and measured for the row budget in one go, so a stop can wait for one such pass over a list as large as the value limits allow.
- The check for expressions that cannot fail does not know the type of a property, so arithmetic such as `a.k % 7`, which fails on a string, keeps a `LIMIT` reading to the end.
- Which clauses cannot fail is decided again on every run, since it depends on the parameters and on what the statement deleted.
