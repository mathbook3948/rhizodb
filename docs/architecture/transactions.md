# Transactions

Decides how queries group into transactions and what each transaction sees.

## Background

A host often needs several queries to read one state of the graph or to take effect together. The storage engine gives snapshot reads and one writer at a time, so the public transactions follow its model.

## Decisions

- A read transaction reads one snapshot of the graph as committed when it began, whatever commits after.
- One write transaction is open at a time, across threads and processes, and beginning another waits until it ends, rather than running writers optimistically and failing them at commit.
- A write transaction stays on the thread that began it, so a second write begun on that thread fails instead of waiting for itself.
- A query that fails while it runs rolls back the whole write transaction, not only its own changes, while one that fails before it runs leaves the transaction as it was.
- A transaction borrows the `Database` it began on, and owned transactions, if they come, are types of their own beside the borrowing ones.
- The `transaction` clock reads the instant the transaction began, and the `statement` clock the instant each query began.
- Beginning a write transaction waits without a bound while a write in another process is open, so a stopped process that holds the write lock holds back every writer of the session, and a time limit on that wait comes only once a host asks for one.

## Open

None
