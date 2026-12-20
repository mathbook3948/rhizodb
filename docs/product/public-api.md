# Public API

Decides how the public API of `rhizodb` is shaped so later releases can grow it without breaking hosts.

## Background

Hosts embed `rhizodb` as a library, so every public type, field, and signature is a promise. Before the first release the API is shaped so that the changes already planned, such as streaming results and new settings, add to it instead of breaking it.

## Decisions

- Every public enum is `#[non_exhaustive]`, and so is every struct with public fields.
- Result types keep their fields private and expose accessor methods, so a field can be added or stored differently.
- `Node` returns its labels as a `BTreeSet`, and `Node` and `Relationship` return their properties as a `BTreeMap`, like `Value::Map`, so hosts look up and iterate them in sorted order, and storing them as other types is a breaking change.
- `Parameters` and `ProcedureOutput` are types of their own instead of aliases of standard types.
- A procedure body fails with the standard `Box<dyn Error + Send + Sync>`, named `ProcedureError`, so any error converts with `?` and the query keeps it as the source of its error.
- `QueryResult` holds every row in memory by contract, and its slice of rows stays.
- A host reads rows one at a time by preparing a query with `prepare` on a `ReadTransaction`, a `WriteTransaction`, or a `Database`, which gives a `Statement`, and iterating the `Rows` that `Statement::rows` gives, while `execute` keeps returning `QueryResult`.
- A statement prepared in a transaction reads what that transaction sees, its own writes included, and one prepared on a `Database` takes a fresh snapshot for each run, which that run's `Rows` owns and lets go of as the run ends or drops, so a statement prepared once reads the latest committed graph each time it runs and holds nothing while idle.
- A write transaction prepares with a shared borrow, so it takes no other query until its statements are dropped, and a run that fails there leaves the transaction as it was, since it wrote nothing.
- The statement owns the bound plan, the parameters, and what one run reads with, and its `Rows` borrows it, since a cursor that owned them and the run reading from them would borrow itself, which safe Rust cannot express.
- `Rows` is an `Iterator` of `Result<Vec<Value>, Error>`, so a row is a vector, as in `QueryResult::into_rows`, an error comes in place of the next row, and the iterator ends after an error.
- Within the same limits, `Rows` gives exactly the rows `execute` returns, in the same order, and fails with the same error, after the rows it gave before the failure.
- `Statement::rows` runs the query again from the start each time it is called.
- A cursor reads only a query that does not update, so a write still applies whole before its result, as `execute` does, and `prepare` refuses a query that updates with `ErrorKind::UpdatingStatement` wherever it runs.
- New database settings go on `OpenOptions`, and `Database::open` stays the same as opening with the default options.
- A query fails with `ErrorKind::QueryMemoryExceeded` instead of aborting the host once it would hold more bytes of rows at once than `OpenOptions::max_query_bytes` allows, so a hostile or mistaken query cannot take the host down by memory.
- A host stops queries with `OpenOptions::max_query_time`, off by default, and `Database::interrupt`, which stops every query of that handle running when it is called, and each has an error kind of its own.
- Procedures register through a shared reference at any time, so a database inside an `Arc` can still gain them.
- `WriteTransaction::create_node` and `WriteTransaction::create_relationship` create one element per call without a query, so a host loads a graph in a loop without a batch type of its own and without building one large parameter.
- Those two methods take properties as pairs of a name and a `Value`, so a host passes an array, a vector, or an iterator, and a null leaves the property out as it does in a query.
- `NodeId` and `RelationshipId` convert to and from `u64`, so a host can store an ID and compare it later.
- `NodeId` and `RelationshipId` convert into the `Value::Integer` that `id()` returns, so a host passes an ID to `WHERE id(n) = $id` as it is.
- `Value` has an `as_` method per variant that reads that variant alone, so an integer never reads as a float or the other way around.
- `Value` converts from `Option`, `Vec` and slices, maps with string keys, `f32`, the temporal types, `Point`, `Uuid`, and `Vector` with `From`.
- `Value` converts from no integer type but `i64`, and not from `Vec<u8>` or `&[u8]`, so an integer literal in a parameter, alone or in a list, infers `i64` rather than falling back to `i32`, and a byte string is always `Value::Bytes` spelled out, never a list by accident.
- `QueryResult` reads a value by row and column name and the one value of a one-row, one-column result, and gives up its rows by value.
- `Snapshot::reader` returns a `SnapshotReader` that implements `Read` and `Seek`, so a stream goes to `std::io::copy` or `Database::install_snapshot` without an offset loop.
- Functions that only the fuzz targets call exist only under `cfg(fuzzing)`, which cargo-fuzz sets, so no cargo feature exposes them and they are not part of the API.
- A storage failure that a host handles differently from the rest, such as a file already open elsewhere, a backup target that exists, or a write transaction too large for one log record, has an error kind of its own, and every other storage failure stays `ErrorKind::Storage`.
- `Value`, `Node`, `Relationship`, and `Path` implement `Display` as GQL text without element IDs, so a host prints a result without writing a formatter and reads typed accessors when it needs data.
- The `Display` text of null, booleans, integers, finite floats, strings, temporals, points, UUIDs, and lists and maps of them is a GQL expression that evaluates back to an equal value in every later release, while the text of bytes, non-finite floats, and elements is for reading only.
- A datetime in a named zone reads back from its `Display` text through the zone rules of the reading build, so a changed rule can move it to another instant.
- `Error` implements `std::error::Error` and is `Send`, `Sync`, and `'static`.
- `Error` states each cause once: a cause the host can name, such as a procedure body's error or an I/O error, is its `source` and stays out of its message, and a failure inside the database has no `source` and its message holds the whole account.
- `Error::byte_offset` returns the position of a syntax error in the query text and is `Some` exactly when the kind is `ErrorKind::Syntax`.
- Every public type is `Send` and `Sync`, except that `WriteTransaction` and `Rows` are neither and `Statement` is only `Send`, since a run holds state of one thread, and tests assert both.
- No public signature names a type that hosts cannot name.

## Open

None
