# Public API

Decides how the public API of `rhizodb` is shaped so later releases can grow it without breaking hosts.

## Background

Hosts embed `rhizodb` as a library, so every public type, field, and signature is a promise. The API is shaped so that planned changes add to it instead of breaking it.

## Decisions

- Every public enum is `#[non_exhaustive]`, and so is every struct with public fields.
- Result types keep their fields private behind accessors, so a field can be added or stored differently.
- `QueryResult` holds every row in memory by contract, and streaming is a separate prepared-statement cursor rather than a change to `execute`.
- A cursor gives exactly the rows `execute` returns, in the same order, and fails with the same error after the rows it gave before the failure.
- A cursor reads only queries that do not update, so a write still applies whole before its result.
- A statement prepared on a `Database` takes a fresh snapshot for each run and holds nothing while idle, so it reads the latest committed graph each time.
- The statement owns the bound plan and parameters and its cursor borrows them, since a cursor that owned them would borrow itself, which safe Rust cannot express.
- New database settings go on `OpenOptions`, and `Database::open` stays the same as opening with the default options.
- A query that would exceed a resource limit fails with an error instead of aborting the host, so a hostile or mistaken query cannot take the host down.
- Procedures register through a shared reference, so a database inside an `Arc` can still gain them.
- Hosts load a graph by creating one element per call without a query, not through a batch type or one large parameter.
- `Value` converts from no integer type but `i64`, and not from byte vectors or slices, so an integer literal in a parameter infers `i64` and a byte string is never a list by accident.
- The `Display` text of null, booleans, integers, finite floats, strings, temporals, points, UUIDs, vectors, and lists and maps of them is GQL that evaluates back to an equal value in every later release, while the text of bytes, non-finite floats, and elements is for reading only.
- `Error` states each cause once: a cause the host can name is its `source` and stays out of its message, and a failure inside the database has no `source` and its message holds the whole account.
- A storage failure that a host handles differently from the rest, such as a file already open elsewhere, has an error kind of its own, and every other storage failure stays `ErrorKind::Storage`.
- Functions only the fuzz targets call exist under `cfg(fuzzing)`, not behind a cargo feature, so they are not part of the API.
- No public signature names a type that hosts cannot name.

## Open

None
