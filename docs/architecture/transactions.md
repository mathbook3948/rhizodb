# Transactions

Decides how queries group into transactions and what each transaction sees.

## Background

A host often needs several queries to read one state of the graph or to take effect together. The storage engine gives snapshot reads and one writer at a time, so the public transactions follow its model.

## Decisions

- `Database::execute` runs each query in its own transaction, which commits when the query succeeds.
- A query with `CALL { ... } IN TRANSACTIONS` is the exception, and commits each batch of that call and each stretch of clauses around it in a transaction of its own.
- The host can also begin a read transaction or a write transaction and run several queries in it.
- A read transaction sees the graph as it was committed when the transaction began, whatever commits after.
- A write transaction sees its own writes, and other transactions see them only once it commits.
- One write transaction is open at a time, and beginning another waits until the open one ends.
- Beginning a write on the thread that holds the open write transaction fails with its own error kind instead of waiting for itself.
- A write transaction cannot move to another thread, so the thread that holds it is always the one that began it.
- A write transaction that is dropped without a commit is rolled back.
- An updating query in a read transaction fails with its own error kind before it reads data.
- A query that fails in a read transaction leaves the transaction usable.
- A query that fails while it runs, or panics, in a write transaction rolls back the whole transaction.
- A query that fails before it runs, while it is parsed or bound or its parameters are read, leaves the write transaction as it was, since it has changed nothing.
- A write transaction that a failed query rolled back refuses every later query and its commit with its own error kind.
- A transaction borrows the `Database` it began on, so a host that shares one runs each transaction within the scope of its reference, such as an `Arc<Database>` it holds.
- Owned transactions, if they come, are types of their own beside the borrowing ones.
- The `transaction` clock reads the instant the transaction began, for every query in it.
- The `statement` clock reads the instant each query began.
- Under multi-process access, beginning a write transaction waits without a bound while a write in another process is open, as it waits for one on another thread, so a stopped process that holds the write lock holds back every writer of the session.
- No time limit on that wait is part of the API yet, and one that fails with its own error kind may come once a host asks for it.

## Open

None
