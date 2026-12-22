# Storage

Decides how RhizoDB keeps data on disk.

## Background

The graph layer needs ordered key-value tables that survive a crash. An off-the-shelf B-tree store sets a floor under the cost of a put and the growth of the file that no change to the graph layout removes, so RhizoDB has its own engine, and leaves room for replication and for spreading data over several disks and servers.

## Decisions

- RhizoDB's own engine is the only storage backend, on disk and in memory, and the graph layer reaches it only through a storage trait so it can be swapped.
- A database at rest is one file, beside the log segments it keeps for its peers.
- An open holds an exclusive lock on the file, so a second open fails in any process until the first closes, unless both ask for the multi-process access that `multi-process.md` decides.
- Read-only opens share the file and never create, write, rename, or remove a file other than their session's side file, so they refuse a file that needs an upgrade or, where only a writable handle can flush, a recovery.
- Opening an existing file that the engine cannot read never rewrites it, since it may be a damaged database: an open writes nothing until it has read and replayed everything.
- A new database is written under a staging name, synced, and moved into place, so a power loss during creation leaves no database or a whole empty one, and opens that race to create one take turns on the staging file's lock.
- An open resolves the path to the file it reaches and names the log after the name the directory stores, so every path to one file finds the same log, and it refuses a file with more than one hard link.
- An open moves a log that an older release named after the symlink it was given to the file's name, and refuses when the two logs do not continue each other.
- The stored format carries a version, each version holds everything older ones hold, and a build refuses a newer version.
- Adding a stored value type or a kind of index changes the format version, so an older build refuses the database instead of failing on an unknown tag.
- The writer upgrades an older format on open, before anything else reads it, in resumable steps of bounded size, so a file of any size upgrades in bounded memory, a crash resumes the upgrade, and no build reads a half-upgraded graph.
- An upgrade does not rebuild keyword indexes unless another tokenizer built them.
- The write-ahead log holds the logical key-value operations of each commit, and each segment carries the database id and its first LSN, so a segment can be shipped to another node and replayed there on its own.
- A commit returns only after its log record is durable, and after a crash the database holds a prefix of the commits that includes every acknowledged one.
- A failed fsync makes the engine refuse every later commit until the database is reopened, since the operating system may have dropped the unsynced pages.
- An open after an unclean shutdown checkpoints the replayed commits under a new header before it accepts a commit, so no commit rests on log records or a header that only the page cache held.
- All I/O goes through a file-access trait of whole fixed-size blocks, so a mirror, stripe, or parity layer over several files or devices fits below the engine unnoticed.
- Every page and log record carries a checksum seeded with the database id and the place it was written for, and a mismatch is reported as corruption, never returned as data.
- The database file is copy-on-write: a checkpoint never overwrites a block that a durable header or an open snapshot reaches, and two header slots are written in turn.
- Each reader reads a registered snapshot of LSN-versioned memtables over the last checkpoint's tree, so commits and checkpoints go on while it reads.
- Checkpoints run on a background thread, and an inline mode runs them on the committing thread for deterministic tests.
- A checkpoint makes a large rewrite durable in stages, so rewriting most of the file does not double it.
- The engine compacts the file on its own once it holds much more than its live data, so a file that lost most of its data gives the space back by the time it closes.
- Once `compact` returns, no file of the database holds a value that an earlier commit removed or replaced, except token names, the log kept for a peer, and pages a live snapshot holds.
- The engine maps no file into memory and reads through its own block cache, and a long scan cannot push the hot working set out of that cache.
- `OpenOptions` exposes few engine settings, so the rest of the engine's tuning stays internal.
- Fault tests run on a deterministic simulated file system that keeps only synced writes across a crash, tears unsynced sectors, loses unsynced names, and treats a failed fsync as Linux does.
- `Database::backup_to` copies one read snapshot into a new database file, so restoring a backup is opening it, and it takes no write lock and holds bounded memory.
- A backup never replaces an existing file, and lands with a rename that fails when the target exists, so the target holds nothing or the whole copy.
- A backup refuses a target that its source would take for one of the files it keeps beside its own, or that would take the source's file for one of its own, since an open removes such a file whatever it holds.
- An open refuses a path that a database beside it takes for one of the files it keeps, and a path whose own side file or log segment name holds a database, telling a database by what the file holds, so a file that merely has such a name refuses nothing.
- A file at the name a creation is staged under never refuses the database it was staged for, since an interrupted creation leaves a whole database file there, and no database is created under such a name instead.
- A crashed backup leaves its staging files for the host to delete, since no backup can tell a crashed backup's staging file from a live one's.

## Open

- How the engine's reader registration, commit, freeze, checkpoint, and slot reuse are explored across thread interleavings, beyond the randomized tests that run them on real threads.
- How a cleaner moves the live blocks of partly live extents without copying the whole file, so an automatic compaction does not stall writers of a large database.
- How a write set larger than the memtable is ingested.
- How a scan warms a block cache full of entries nobody reads any more, since a scan read past its first MiB evicts nothing, not even an entry whose used flag is clear.
- How the extent table is written when rewriting it whole at every checkpoint costs too much.
- How a point read that overlaps a background checkpoint keeps its speed, since the checkpoint's memory traffic slows it.
- Where extents are placed across files, disks, and servers.
- How data is replicated, erasure-coded, and partitioned across servers.
- How an open makes a header that only the page cache held durable without risking the one durable header, since the open's clean header goes to that header's slot, and a torn write there falls back to an older header and loses acknowledged commits without an error.
