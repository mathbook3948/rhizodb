An embedded, schemaless property graph database for Rust.

RhizoDB runs inside the host program, with no server. A [`Database`] is one file and its log,
or memory, that holds nodes with labels, relationships with a type, and properties on both. Queries are GQL,
and Cypher's `CREATE` is accepted as GQL `INSERT`.

```
use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

let db = Database::in_memory()?;
db.execute(
    "INSERT (:Person {name: 'Ada'})-[:KNOWS]->(:Person {name: 'Grace'})",
    &Parameters::new(),
)?;

let mut parameters = Parameters::new();
parameters.insert("name".to_owned(), Value::String("Ada".to_owned()));
let result = db.execute(
    "MATCH (a:Person {name: $name})-[:KNOWS]->(b) RETURN b.name AS friend",
    &parameters,
)?;
assert_eq!(result.columns(), ["friend"]);
assert_eq!(result.rows(), [vec![Value::String("Grace".to_owned())]]);
# Ok::<(), rhizodb::Error>(())
```

# Opening a database

[`Database::open`] opens a file and creates it when there is none. A new file is written under a
staging name beside it, synced, and renamed into place, so a power loss during creation leaves
either no file or a whole empty database. A file that is already open, in this process or another,
fails to open with [`ErrorKind::DatabaseAlreadyOpen`], and a process holds one open of a file at a
time, so share that one `Database` across its threads. Every path to a file, through symlinks, `..`,
or another letter case where names ignore it, finds the same file and its log, and a file with more
than one hard link fails to open with [`ErrorKind::Storage`], since each of its names would find a
log of its own, so copy a database file rather than link it. Processes of one machine that each open
the file with [`OpenOptions::multi_process`] write it in turn, which needs a local file system with
byte-range locks and shared mappings and fails with [`ErrorKind::Storage`] elsewhere. The check
between processes needs file locks, so on a file system without them, such as some network mounts,
an open from another process succeeds and the host must keep to one `Database` per file.
[`OpenOptions`] opens with other settings, such as failing with
[`ErrorKind::DatabaseNotFound`] instead of creating a missing file.
[`Database::in_memory`] makes a database that is gone when dropped.

[`OpenOptions::read_only`] opens an existing file for reading without writing the database or
its log, so any number of processes read one file at once. Where the directory allows, it
creates and maps a side file named after the database file with `-shm`, through which the
readers share the file. A
read-only open fails with [`ErrorKind::DatabaseAlreadyOpen`] while a `Database` that writes
without [`OpenOptions::multi_process`] holds the file, and such an open that writes fails the
same way while a read-only one holds it, while a read-only open of a file that processes with
[`OpenOptions::multi_process`] write joins their session and reads every commit they make.
Every call that would change the file fails with [`ErrorKind::ReadOnly`].

A damaged file fails with [`ErrorKind::CorruptData`] when it is opened or when an operation
reads the damage, since every page of the file carries a checksum.

# Queries and parameters

[`Database::execute`] runs one query in its own transaction and returns a [`QueryResult`] that
holds every row. Pass values as parameters, written `$name` in the query, rather than building
query text, so a value is never read as syntax and a query text is bound once and reused for
other values. A [`Value::Node`] or [`Value::Relationship`] passed as a parameter refers to the
stored element by its ID. A label or relationship type that the data decides is a parameter too:
`MERGE (n:$($label) {id: $id})` and `CREATE (a)-[:$($type)]->(b)` take it as a string, and
`$all($labels)` and `$any($labels)` in a match take a list. Rust values convert into
parameters with `From`, such as an `Option`, a `Vec` or slice, a map, or a temporal value, and a
result's values read back with [`Value::as_str`], [`Value::as_i64`], and the other `as_` methods,
by row and column name with [`QueryResult::get`], or as one value with [`QueryResult::single`].

To read a large result without holding it whole, prepare the query with
[`ReadTransaction::prepare`], [`WriteTransaction::prepare`], or [`Database::prepare`] and read
its rows one at a time from [`Statement::rows`], which stops reading whenever the host stops
asking.

```
use rhizodb::Database;
use rhizodb::Parameters;

let db = Database::in_memory()?;
db.execute("UNWIND range(1, 3) AS n INSERT (:Item {n: n})", &Parameters::new())?;
let tx = db.begin_read()?;
let mut statement = tx.prepare("MATCH (i:Item) RETURN i.n ORDER BY i.n", &Parameters::new())?;
let first = statement.rows().next().transpose()?;
assert_eq!(first.and_then(|row| row[0].as_i64()), Some(1));
# Ok::<(), rhizodb::Error>(())
```

Node and relationship IDs, [`NodeId`] and [`RelationshipId`], only grow and are never reused
after a delete, so a host may keep them as references. `id(n)` reads an ID in a query, and
`MATCH (n) WHERE id(n) = $id` reads one node by ID without a scan, with the ID passed as is.

`MATCH p = ANY SHORTEST (a)-[:KNOWS*]-(b)` keeps one shortest path between each two nodes the
pattern matches, and `ALL SHORTEST` keeps every path of that length, by a breadth-first search
from each start. Cypher's `shortestPath(...)` and `allShortestPaths(...)` mean the same. A
`WHERE` after the pattern filters the paths the selector kept, so a condition the path must meet
on the way belongs in the pattern, such as a property map on the relationship.

A map projection returns some properties of an element as a map:
`MATCH (p:Person)-[:KNOWS]->(f) RETURN p {.name, .age, friends: collect(f.name)}` gives one map
per person, with `.*` for every property.

`EXPLAIN` before a query returns how it would run instead of its rows, one row per step with the
columns `depth`, `operator`, and `details`, and runs nothing. A `Match` whose details say
`label scan` reads every node of the label, and one that says `index seek` starts from a
property index, so `EXPLAIN` shows whether an index a host created serves the query.

Stored property values are booleans, integers, floats, strings, byte strings, the temporal
values of [`Temporal`], [`Point`]s, [`Uuid`]s, lists of those, and [`Vector`]s. Setting a property to null removes it, and maps,
nodes, relationships, and paths cannot be stored.

# Transactions and threads

A `Database` is `Send` and `Sync`. Share one, for example in an `Arc`, across every thread of
the host, and open each file once.

```
fn shared<T: Send + Sync>() {}
shared::<rhizodb::Database>();
```

Each `execute` call on a `Database` is its own transaction. A query without updating clauses
reads a snapshot, and one with updating clauses commits when it succeeds and leaves no trace
when it fails. A query with `CALL { ... } IN TRANSACTIONS` instead commits each batch of the call
in a transaction of its own, so a failure keeps the batches committed before it.

[`Database::begin_read`] begins a [`ReadTransaction`], a snapshot that sees the graph as it was
committed when it began, whatever commits after. Read transactions run alongside each other and
alongside the writer, and a query that fails in one leaves it usable.

[`Database::begin_write`] begins a [`WriteTransaction`], whose queries take effect together when
it commits. Its queries see its own writes, and other transactions see them only after
[`WriteTransaction::commit`]. Dropping it without a commit rolls it back. A query that fails
while it runs rolls the whole transaction back, and every later call on it fails with
[`ErrorKind::TransactionAborted`]. A query that fails before it runs, with a syntax or binding
error or a missing parameter, leaves the transaction as it was.

```
use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

let db = Database::in_memory()?;
db.execute("INSERT (:Person {name: 'Ada'})", &Parameters::new())?;

let mut tx = db.begin_write()?;
tx.execute("INSERT (:Person {name: 'Alan'})", &Parameters::new())?;
tx.execute(
    "MATCH (a:Person {name: 'Alan'}), (b:Person {name: 'Ada'}) INSERT (a)-[:KNOWS]->(b)",
    &Parameters::new(),
)?;
tx.commit()?;

let snapshot = db.begin_read()?;
let result = snapshot.execute(
    "MATCH (:Person)-[k:KNOWS]->(:Person) RETURN count(k) AS friendships",
    &Parameters::new(),
)?;
assert_eq!(result.rows(), [vec![Value::Integer(1)]]);
# Ok::<(), rhizodb::Error>(())
```

To load many elements, [`WriteTransaction::create_node`] and
[`WriteTransaction::create_relationship`] create one element each without a query to parse and
plan, which is the fastest way to fill a graph. They return the new element's ID for the
relationships that follow.

```
use rhizodb::Database;
use rhizodb::Parameters;
use rhizodb::Value;

let db = Database::in_memory()?;
let mut tx = db.begin_write()?;
let people: Vec<_> = ["Ada", "Alan", "Grace"]
    .into_iter()
    .map(|name| tx.create_node(&["Person"], [("name", Value::from(name))]))
    .collect::<Result<_, _>>()?;
for pair in people.windows(2) {
    tx.create_relationship(pair[0], "KNOWS", pair[1], [])?;
}
tx.commit()?;

let result = db.execute("MATCH (:Person)-[k:KNOWS]->() RETURN count(k)", &Parameters::new())?;
assert_eq!(result.rows(), [vec![Value::Integer(2)]]);
# Ok::<(), rhizodb::Error>(())
```

One write transaction is open at a time, and a writing `execute` holds it for its query. Beginning
another waits until the open one ends. On the thread that holds the open write transaction, a
second write fails with [`ErrorKind::WriteTransactionOnThisThread`] instead of waiting for
itself. A `WriteTransaction` is not `Send`, so it stays on the thread that began it. An async
host runs a write transaction on one thread, for example inside `spawn_blocking`, rather than
holding it across an `.await`. Keep write transactions short, since every other writer waits for
them, and readers never wait.

# Errors

Every failure is an [`Error`], and [`Error::kind`] gives its [`ErrorKind`]. Branch on the kind,
never on the message, which may change. `ErrorKind` is `#[non_exhaustive]`, so a match on it
needs a catch-all arm.

Every method that reads or writes the database can fail with [`ErrorKind::Storage`] or
[`ErrorKind::CorruptData`], described below, every call that creates data, such as a writing
query, an index creation, or an import, can fail with [`ErrorKind::IdSpaceExhausted`], every call
that commits a write transaction can fail with [`ErrorKind::TransactionTooLarge`], and every
call that reads the graph of a replica, or of a writer that reopened fenced, can fail with
[`ErrorKind::FormatUpgradePending`] until the upgrade that the section on upgrades describes has
reached it. A method's
own docs leave these out and name only the kinds it adds, and a method whose docs name none fails
only with these.

Most kinds are decided by the query and the data, and running the same query on the same data fails
the same way, so retrying does not help. These are the syntax and binding errors, type errors, value
errors such as [`ErrorKind::IntegerOverflow`], and misuse such as [`ErrorKind::ReadOnlyTransaction`]
or [`ErrorKind::WriteTransactionOnThisThread`], which succeeds from another thread or once that
thread's write transaction ends. [`ErrorKind::QueryTimedOut`] and [`ErrorKind::QueryInterrupted`]
are decided by the host instead, through [`OpenOptions::max_query_time`] or [`Database::interrupt`],
and a write query they stop rolls back, so running it again is safe and is the host's choice,
except that the batches a `CALL { ... } IN TRANSACTIONS` committed before it stopped stay.
[`ErrorKind::TransactionTooLarge`] is decided by the size of a write transaction's changes: its
commit writes nothing and leaves the database writable, and the host splits the transaction, which
`CALL { ... } IN TRANSACTIONS` does within one query.

A few kinds also clear once another open has run. [`ErrorKind::ReadOnly`] from a read-only open or
from [`Database::snapshot`] can mean the file needs a recovery or an upgrade that only an open that
writes performs, and clears once any open that writes, in this process or another, has opened the
file. [`ErrorKind::DatabaseNotFound`] from a read-only open, or one that may not create the file,
clears once another process creates it.

The kinds a host may retry are these.

- [`ErrorKind::Storage`]: the file system failed, such as a full disk or an I/O error. After a write
  or sync of the database fails, that `Database` keeps serving reads but refuses every later write
  until the file is opened again. Once the cause is gone, drop it, open the file again, and retry
  the whole transaction. A failed commit may or may not have taken effect, so retry only a
  transaction that is safe to run twice, such as one built with `MERGE`, or read the graph first to
  find out. Some causes never clear by retrying, and the message names them: a database or backup
  path that names no file, passes through too many symlinks, or reaches a file with more than one
  hard link, permissions that refuse the file or its directory, log segments the message says to
  move or remove by hand, and a file system that lacks what the call needs, as [`ErrorKind`]
  describes.
- [`ErrorKind::TransactionAborted`]: a query failed while it ran earlier in the same write
  transaction. Begin a new transaction and run all of its queries again, after fixing what made the
  first query fail. The first query's error decides whether that can succeed: retry only when the query was at fault or
  its kind is itself one to retry, and open the file again first after [`ErrorKind::Storage`].
- [`ErrorKind::Io`]: the reader or writer of an export, an import, or a snapshot install failed. An
  import that failed leaves its file holding part of the dump, so import into a new file again, as
  [`Database::import`] describes.
- [`ErrorKind::DatabaseAlreadyOpen`]: another `Database` holds the file, in this process or another,
  or processes of another build share it, or processes still hold a file that this path named before
  the file was replaced, or another open or snapshot install is creating the file. Open it again
  once that one is dropped, or, for another process of this build, open every `Database` that writes
  the file with [`OpenOptions::multi_process`] to share it. On Windows a read or write of an open
  `Database` that another process's lock holds up for seconds fails this way too: drop that
  `Database`, open the file again, and retry the transaction, as for [`ErrorKind::Storage`]. Some
  causes never clear by retrying: a `-shm` side file that another user's process left beside the
  file and whose permissions refuse this user, which that user or an administrator removes, a `-shm`
  side file beside a file on a file system that cannot share a session, such as a network mount,
  even one a crashed process left, which is removed once no process of any machine has the file
  open, and an open with [`OpenOptions::multi_process`] in a directory that refuses this user a new
  file, which clears once that user may create the `-shm` side file there.
- [`ErrorKind::TooManyProcesses`]: every slot of the file's multi-process session is taken by a
  process that has it open. Open it again once one of them closes it.
- [`ErrorKind::WriterBusy`]: a demotion waited past its limit for an open write transaction, in this
  process or another of its multi-process session, or another call changed the role during a
  promotion. Call it again.
- [`ErrorKind::ImportIncomplete`] on a replica, or in a multi-process session, while the import of
  another process is still running: call it again once that import has finished, or the replica has
  applied its last batch.

[`ErrorKind::CorruptData`] means a page of the file fails its checksum or breaks an invariant the
file records. Restore from a backup when opening the file again does not clear it. In a
multi-process session an open, a read, or a snapshot that keeps losing a race with the checkpoints
of other processes fails with it too, so call it again before taking the file for damaged.
[`ErrorKind::UnsupportedFormatVersion`] means a newer build wrote the file, or a pre-release
build wrote it in a format older than any this build upgrades.

# Indexes

Every index lives in the database and changes in the same transaction as the data it covers,
so a search never disagrees with committed data. An index covers the nodes of one label or the
relationships of one type, named by an [`IndexTarget`]. Creating an index fills it from the data
already there, and creating one that exists with the same definition changes nothing. A
[`WriteTransaction`] creates indexes too, with methods of the same names, so a host that sets up
its schema commits the indexes and its first data in one commit. Queries create and drop them
with Neo4j's commands as well, such as `CREATE INDEX person_id IF NOT EXISTS FOR (p:Person) ON
(p.id)` and `DROP INDEX person_id`.

- [`Database::create_property_index`] indexes one property for lookups by value. Queries never
  name it: `MATCH (p:Person {id: $id})` and `WHERE p.age >= 18` use it whenever they can.
- [`Database::create_unique_index`] is a property index that also holds each value for at most
  one element, so a statement that would leave two elements with one value fails with
  [`ErrorKind::UniqueViolation`] and rolls back its transaction.
- [`Database::create_keyword_index`] indexes the words of string properties, searched with
  `CALL db.index.keyword.queryNodes(name, text, limit)` or `queryRelationships`, ranked by BM25.
- [`Database::create_vector_index`] indexes a list of numbers of a fixed dimension, searched with
  `CALL db.index.vector.queryNodes(name, vector, limit)` or `queryRelationships`. Vector search
  is exact and reads every vector of the index on each query. To keep only some elements, filter
  inside the search, so it still finds as many as its limit:
  `MATCH (d:Doc) SEARCH d IN (VECTOR INDEX docs FOR $vector WHERE d.owner = $owner LIMIT 10)
  SCORE AS score`. A `WHERE` after the procedure filters only the results it already chose.

[`Database::indexes`] lists every index with its kind, target, properties, and settings, so a
host that sets up its schema on startup sees what already exists. Queries list them with
`CALL db.indexes()`, or with Neo4j's `SHOW INDEXES` and `SHOW CONSTRAINTS`. The graph has no
schema to declare, and `CALL db.labels()`,
`CALL db.relationshipTypes()`, and `CALL db.propertyKeys()` list the names it holds: the labels
some node carries, the types some relationship has, and every property key ever stored, each in
order of its name.

```
use rhizodb::Database;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::VectorMetric;

let db = Database::in_memory()?;
db.create_keyword_index("bios", IndexTarget::Label("Person"), &["bio"])?;
db.create_vector_index("faces", IndexTarget::Label("Person"), "face", 2, VectorMetric::Cosine)?;
db.execute(
    "INSERT (:Person {name: 'Ada', bio: 'wrote the first program', face: [1.0, 0.0]}), \
            (:Person {name: 'Grace', bio: 'wrote a compiler', face: [0.0, 1.0]})",
    &Parameters::new(),
)?;
let words = db.execute(
    "CALL db.index.keyword.queryNodes('bios', 'compiler', 10) YIELD node RETURN node.name",
    &Parameters::new(),
)?;
assert_eq!(words.rows().len(), 1);
let nearest = db.execute(
    "CALL db.index.vector.queryNodes('faces', [0.9, 0.1], 1) YIELD node RETURN node.name",
    &Parameters::new(),
)?;
assert_eq!(nearest.rows(), [vec![rhizodb::Value::String("Ada".to_owned())]]);
assert_eq!(db.indexes()?.len(), 2);
assert!(db.drop_index("faces")?);
# Ok::<(), rhizodb::Error>(())
```

# Backup and restore

[`Database::backup_to`] copies the committed database into a new file while readers and writers
carry on, from one snapshot, so the copy holds exactly the commits that finished before it
began. The file is written under a staging name and moved into place without replacing a file,
so its path holds either nothing or the whole copy, and an existing file is never replaced. Restoring a backup is opening
the copy with [`Database::open`]. A backup opens only in a build that reads its storage format,
which is the format of the build that wrote it or a newer one.

```
use rhizodb::Database;
use rhizodb::Parameters;

let directory = tempfile::tempdir()?;
let db = Database::open(directory.path().join("live.rhizodb"))?;
db.execute("INSERT (:Note {text: 'keep me'})", &Parameters::new())?;
db.backup_to(directory.path().join("nightly.rhizodb"))?;
drop(db);

let restored = Database::open(directory.path().join("nightly.rhizodb"))?;
let result = restored.execute("MATCH (n:Note) RETURN count(n)", &Parameters::new())?;
assert_eq!(result.rows(), [vec![rhizodb::Value::Integer(1)]]);
# Ok::<(), Box<dyn std::error::Error>>(())
```

# Dumps

[`Database::export`] writes a dump, UTF-8 text with one JSON object per line, and
[`Database::import`] reads it into a new database. A dump does not depend on the storage format,
so it moves data across versions and into other tools. It keeps node and relationship IDs, the
next ID of each, labels, index definitions, and the exact type of every value.

The first line is a header that names the format and its version, then come index lines, node
lines in ID order, relationship lines in ID order, and an end line that counts them, so a cut
dump fails to import.

```text
{"type":"header","format":"rhizodb-dump","version":1,"next_node_id":2,"next_relationship_id":1}
{"type":"index","name":"by_name","index":"property","label":"Person","property":"name"}
{"type":"node","id":0,"labels":["Person"],"properties":{"born":1815,"height":1.65,"name":"Ada"}}
{"type":"node","id":1,"labels":["Person"],"properties":{"name":"Grace"}}
{"type":"relationship","id":0,"relationship_type":"KNOWS","start":0,"end":1,"properties":{}}
{"type":"end","nodes":2,"relationships":1}
```

Booleans, strings, and lists are plain JSON. An integer is a JSON number without a fraction or
exponent, and a finite float always has one, so `1` and `1.0` stay apart and `-0.0` keeps its
sign. Every other value is an object with one tagged field.

| Value | Form |
| --- | --- |
| NaN or an infinity | `{"$float":"7ff8000000000000"}`, the bits in hex |
| Byte string | `{"$bytes":"00ff"}` |
| Date | `{"$date":"2024-03-15"}`, with a `-` before a negative year |
| Local time | `{"$localtime":"12:30:00.000000000"}` |
| Time | `{"$time":"12:30:00.000000000+01:00:00"}` |
| Local datetime | `{"$localdatetime":"2024-03-15T12:30:00.000000000"}` |
| Datetime | `{"$datetime":"2024-03-15T12:30:00.000000000+01:00:00[Europe/Paris]"}`, the zone only for a named zone |
| Duration | `{"$duration":{"months":1,"days":2,"seconds":3,"nanoseconds":4}}` |
| Point | `{"$point":{"srid":4979,"x":1.5,"y":2.0,"z":3.0}}`, `z` only for a 3D point |
| UUID | `{"$uuid":"550e8400-e29b-41d4-a716-446655440000"}` |
| Vector | `{"$vector":{"type":"FLOAT32","coordinates":[0.5,-1.0]}}`, integers for an integer type |

An import needs a database that holds no index and has never held a node or relationship, and
fails with [`ErrorKind::DatabaseNotEmpty`] otherwise. It commits a batch of lines at a time, so
its memory is bounded by its batches and its longest line, which
[`OpenOptions::max_dump_line_bytes`] bounds in turn, and a failed import leaves the batches before
the failure behind.
Import into a new file and delete it when the import fails. The first batch marks the file and
the last clears the mark, so a file whose import committed a batch and never finished, because it
failed or because its process died, fails every later open and import with
[`ErrorKind::ImportIncomplete`], so a host that restarts finds out and imports again. A file whose
import stopped in its first batch holds nothing, so a host that finds it empty imports again too.
A replica, and a process that joins the session of the process still importing, open it as usual.

The version counts up when the format changes. A build reads every version up to its own,
refuses a newer one with [`ErrorKind::UnsupportedDumpVersion`], and writes the oldest version
that holds the dump. A new
version only adds, such as a value tag, so an older dump keeps its meaning.

# Replication

One database is the writer and any number of replicas follow it. The host moves changes between
them and decides which node writes.

- A replica opens with [`OpenOptions::replica`] and refuses every local write.
- [`Database::position`] names the last change a database holds. A replica sends its position to
  another node, which answers with [`Database::changes_since`]. The replica then hands the
  [`Changes`] to [`Database::apply`]. A replica serves changes too, so they can be relayed.
- [`Database::promote`] makes a node the writer of a term the host chose, higher than every term
  before it. [`Database::demote`] stops a writer and returns its final position, which the next
  writer applies before it promotes, so a planned handover loses no write.
- A writer that a promotion made reopens fenced after every restart, as [`Database::role`]
  reports, and refuses writes until the host promotes it again with its own newest term and
  writer id, which writes nothing, or demotes it. Once it has heard of a higher term, which it
  remembers across restarts, only a promotion with a higher term or a demotion remains. A
  database that never took part in replication reopens as a writer.
- A writer that lost its lease to a failover, once it has heard of the new term from
  [`Database::changes_since`] or [`Database::acknowledge`] with the new writer's position,
  steps aside when demoted and reopens as a replica. It then applies the new writer's changes
  without a snapshot, unless it holds changes the new writer lacks, which fail with
  [`ErrorKind::Diverged`].
- Changes of an older term fail with [`ErrorKind::Fenced`], and changes of an unrelated database
  fail with [`ErrorKind::DifferentDatabase`]. Two databases with other changes at one place fail
  with [`ErrorKind::Diverged`], and the host keeps only the side of the node that holds its lease.
  [`Database::compare_lineage`] takes the [`History`] and the [`Position`] of another node and
  tells whether the two are the same, which side is behind, whether they diverged, or whether
  they belong to different databases. [`Error::replication_failure`] gives the terms, positions,
  LSNs, or database ids behind each of these errors.
- A new replica, or one that fails with [`ErrorKind::TooFarBehind`] or
  [`ErrorKind::Diverged`], installs a copy of another node. [`Database::snapshot`] pins one, the
  host streams its bytes with [`Snapshot::reader`] or [`Snapshot::read_at`], and
  [`Database::install_snapshot`] writes them to a file and opens it as a replica, which then
  follows the log from [`Snapshot::position`]. Before the source drops the snapshot, the host
  passes that position to [`Database::acknowledge`] for the receiver, or a checkpoint can remove
  the log after it and the new replica fails with [`ErrorKind::TooFarBehind`].
- A node that installs over its own path drops its `Database` first, or the install fails with
  [`ErrorKind::DatabaseAlreadyOpen`]. Unless [`OpenOptions::force_install`] is set, an install
  refuses to replace a file that has seen a newer term than the snapshot holds, with
  [`ErrorKind::Fenced`], one that holds another database's changes, with
  [`ErrorKind::DifferentDatabase`], and one whose history of terms cannot be read, with
  [`ErrorKind::CorruptData`].
- Checkpoints remove the log a node no longer needs for itself. The host passes each peer's
  position to [`Database::acknowledge`], and the node then keeps the log after it, up to
  [`OpenOptions::max_retained_bytes`], so a peer that falls behind or restarts catches up from
  the log instead of a snapshot.

The host routes every write to the current writer and keeps data that belongs to one node in a
database file of its own. Replication is asynchronous, so a write that no replica applied yet can
be lost with its writer. A host that must not lose one waits until a replica reports a position
at or past the write before it answers.

```
use rhizodb::Database;
use rhizodb::OpenOptions;
use rhizodb::Parameters;

let writer = Database::in_memory()?;
writer.promote(1, b"node-a")?;
writer.execute("INSERT (:Order {id: 1})", &Parameters::new())?;
let replica = OpenOptions::new().replica(true).in_memory()?;
let changes = writer.changes_since(&replica.position(), 1 << 20)?;
replica.apply(&changes)?;
let last = writer.demote(std::time::Duration::from_secs(1))?;
let rest = writer.changes_since(&replica.position(), 1 << 20)?;
assert_eq!(replica.apply(&rest)?, last);
replica.promote(2, b"node-b")?;
replica.execute("INSERT (:Order {id: 2})", &Parameters::new())?;
# Ok::<(), rhizodb::Error>(())
```

# Upgrades

The file records a format version. Opening a file written by an older version of RhizoDB as
its writer upgrades it in place before anything else reads it, in commits of bounded size that
resume where they stopped after a crash, and the open returns once the upgrade has finished. A
writer that reopens fenced upgrades in its next [`Database::promote`] instead. A read-only open
upgrades nothing, so it fails with
[`ErrorKind::ReadOnly`] on such a file, and a replica waits with
[`ErrorKind::FormatUpgradePending`] until its writer's upgrade reaches it. Opening a file
written by a newer version, or by a pre-release build in a format older than any this build
upgrades, fails with [`ErrorKind::UnsupportedFormatVersion`]. An upgraded file cannot be
opened by the older build again, so take a backup before upgrading the crate. The processes that
have one file open at once, read-only ones included, run one build, since an open by a build with
another format fails with [`ErrorKind::DatabaseAlreadyOpen`] while they hold the file, so upgrade
them together. Below
1.0, a release that changes the API or the format raises the minor version, and the changelog
lists the change.

# Durability

A commit returns once its writes are synced to the write-ahead log, a series of files beside the
database file named after it with `-wal-` and a number, and a crash or power loss after that
keeps them. A crash while it runs leaves the database as it was either before or after the
transaction, never with part of it. These guarantees hold for a file system that keeps synced
writes, and no database can keep them on a disk that lies about syncing. A backup is synced
before it is moved into place.

Checkpoints write the log into the database file in the background and remove the log files
they no longer need, and dropping the `Database` checkpoints the rest, which leaves the file
alone, unless another process still has the file open, to which it leaves its log. Until then the file holds only part of the commits, so copy a database that is open, or
that closed without dropping its `Database`, with [`Database::backup_to`] rather than by
copying its file.

# Disk space

Writes go to new places in the file, never over the data they replace, and the space they free is
reused by later checkpoints. When the file holds more than twice its live data and another 4 MiB,
and has grown by its live data since this open last compacted it, a checkpoint, or closing the
database, also compacts it, unless a snapshot, a read transaction, or another process of its session
still holds an older state, which leaves it until that state is released: it moves the live data to
the start of the file and shortens the file. Reads and writes go on meanwhile, and a writer waits
only when its commits outrun the compaction. [`Database::compact`] compacts at once,
[`Database::stats`] reports the file's size, its live bytes, and its log's size, and
[`Database::check`] reads every page and checks what the graph records against itself. It fails with
[`ErrorKind::CorruptData`] at the first page or chunk that does not hold, or naming how many of the
graph's invariants do not hold and the first.

# Limits

A query runs within 1 MiB of thread stack, whatever its input, so a host thread with that much,
such as the 2 MiB a spawned Rust thread has by default, runs any query. A list or map value
nests at most 128 levels inside a query and 64 levels in a stored property, a value a query
builds holds at most the list items and bytes of strings and byte strings that
[`OpenOptions::max_value_items`] and
[`OpenOptions::max_value_bytes`] set, and a regular expression has a size cap, each failing
with an error kind of its own instead of exhausting the host. A query holds at most the bytes
of rows at once that [`OpenOptions::max_query_bytes`] sets, 1 GiB by default, and fails with
[`ErrorKind::QueryMemoryExceeded`] once it would hold more, rolling back a write query. A
query that runs past the time [`OpenOptions::max_query_time`] sets fails with
[`ErrorKind::QueryTimedOut`] at its next look at the clock, and [`Database::interrupt`] stops the
queries running on a handle with [`ErrorKind::QueryInterrupted`], rolling back a write query
either way, while a write query whose commit has begun commits.
