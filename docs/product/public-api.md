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
- Streaming results will come as a separate cursor type returned by new methods, whose rows can fail one by one, while `execute` keeps returning `QueryResult`.
- New database settings go on `OpenOptions`, and `Database::open` stays the same as opening with the default options.
- A query fails with `ErrorKind::QueryMemoryExceeded` instead of aborting the host once it would hold more bytes of rows at once than `OpenOptions::max_query_bytes` allows, so a hostile or mistaken query cannot take the host down by memory.
- A host stops queries with `OpenOptions::max_query_time`, off by default, and `Database::interrupt`, which stops every query of that handle running when it is called, and each has an error kind of its own.
- Procedures register through a shared reference at any time, so a database inside an `Arc` can still gain them.
- `WriteTransaction::create_node` and `WriteTransaction::create_relationship` create one element per call without a query, so a host loads a graph in a loop without a batch type of its own and without building one large parameter.
- Those two methods take properties as pairs of a name and a `Value`, so a host passes an array, a vector, or an iterator, and a null leaves the property out as it does in a query.
- `NodeId` and `RelationshipId` convert to and from `u64`, so a host can store an ID and compare it later.
- `NodeId` and `RelationshipId` convert into the `Value::Integer` that `id()` returns, so a host passes an ID to `WHERE id(n) = $id` as it is.
- `Value` has an `as_` method per variant that reads that variant alone, so an integer never reads as a float or the other way around.
- `Value` converts from `Option`, `Vec` and slices, maps with string keys, `f32`, and the temporal types with `From`.
- `Value` converts from no integer type but `i64`, and not from `Vec<u8>` or `&[u8]`, so an integer literal in a parameter, alone or in a list, infers `i64` rather than falling back to `i32`, and a byte string is always `Value::Bytes` spelled out, never a list by accident.
- `QueryResult` reads a value by row and column name and the one value of a one-row, one-column result, and gives up its rows by value.
- `Snapshot::reader` returns a `SnapshotReader` that implements `Read` and `Seek`, so a stream goes to `std::io::copy` or `Database::install_snapshot` without an offset loop.
- Functions that only the fuzz targets call exist only under `cfg(fuzzing)`, which cargo-fuzz sets, so no cargo feature exposes them and they are not part of the API.
- A storage failure that a host handles differently from the rest, such as a file already open elsewhere, a backup target that exists, or a write transaction too large for one log record, has an error kind of its own, and every other storage failure stays `ErrorKind::Storage`.
- `Value`, `Node`, `Relationship`, and `Path` implement `Display` as GQL text without element IDs, so a host prints a result without writing a formatter and reads typed accessors when it needs data.
- The `Display` text of null, booleans, integers, finite floats, strings, temporals, and lists and maps of them is a GQL expression that evaluates back to an equal value in every later release, while the text of bytes, non-finite floats, and elements is for reading only.
- A datetime in a named zone reads back from its `Display` text through the zone rules of the reading build, so a changed rule can move it to another instant.
- `Error` implements `std::error::Error` and is `Send`, `Sync`, and `'static`.
- `Error` states each cause once: a cause the host can name, such as a procedure body's error or an I/O error, is its `source` and stays out of its message, and a failure inside the database has no `source` and its message holds the whole account.
- `Error::byte_offset` returns the position of a syntax error in the query text and is `Some` exactly when the kind is `ErrorKind::Syntax`.
- Every public type is `Send` and `Sync`, except that `WriteTransaction` is neither, and tests assert both.
- No public signature names a type that hosts cannot name.

## Open

- The shape of the streaming cursor and whether rows become a type of their own.
