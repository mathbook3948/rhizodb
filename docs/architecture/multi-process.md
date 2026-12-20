# Multi-process access

Decides how several processes on one machine open one database file at once, so that any number of them read it and one write transaction at a time, from any of them, writes it.

## Background

The engine locks its file exclusively, keeps the commits since the last checkpoint in the memtable of the process that made them, and decides alone which blocks and log segments a checkpoint may reuse or remove. Hosts that run several processes over one file need each process to read the newest commits and to write in turn, as SQLite in WAL mode and LMDB allow.

## Decisions

- Any number of processes on one machine read a database file at once, and one write transaction at a time, in any of them, writes it, rather than one process owning writes for the others.
- A read-write open takes part only when it asks to, and one that does not keeps the exclusive lock and runs no session code, so a single-process host pays nothing.
- The processes that have a file open together form a session, which keeps its shared state in a side file beside the database that every process maps and reads and writes with atomic operations, as SQLite maps its wal-index and LMDB its lock file.
- The side file is never synced and never trusted across sessions, since the first process of each session rebuilds it from the database file and the log.
- A record of several words in the side file keeps two copies behind sequence numbers, so a process that dies mid-write leaves the other copy whole instead of wedging every reader.
- Every lock of a session is an OS byte-range lock, which the OS releases when its holder dies, and none is a mutex in shared memory, since macOS has no robust mutexes and a robust mutex leaves its protected state for the next holder to repair.
- A process of another build or format fails to join a session, so every process of a session reads the side file and the file alike.
- A graph format upgrade runs only in the first process of a session, before another joins.
- Multi-process access is refused on remote and FUSE file systems and on any file system not known to be local, since processes on other machines share no memory and a FUSE file system need not keep a shared mapping coherent.
- The side file grows with its blocks reserved, never by setting its length or writing zeros, so a full disk fails the growth instead of a later store into a mapped page, which would kill the process.
- A process opens a file at most once, through a process-wide registry keyed by file identity, since a byte-range lock never conflicts with another lock of its own process.
- A child forked from a process that has the file open must not touch the database, as SQLite and LMDB forbid it.
- Locks are taken in one order, so no two processes deadlock within one database, while a host that makes two processes each wait for the other's write transaction across two databases hangs, as it would in one process.
- Writers waiting for the write lock are served in whatever order the OS grants it, with no queue of the session's own.
- A commit is durable before it is published, and every process catches up with the published log before each transaction begins, so every transaction starts from the newest commit of every process.
- Any process may checkpoint, one at a time, and the others adopt only the checkpoints the session publishes.
- A checkpoint reuses no block that a tree of any live process still reaches, and a stopped process counts as live, so a read that never ends in any process holds space as one in a single process does.
- Freed space is held until every process has moved past the checkpoint that freed it, with no side-file journal of freed ranges, which would grow without bound.
- Each process keeps its own memtable and block cache, so a session's memory grows with its processes, and a process drops its whole block cache when it adopts a checkpoint.
- The last process of a session to close checkpoints and removes the side file, and a stale side file left by a crash is reset or removed by the next open, so no person needs to remove it.
- A read-only last closer cannot checkpoint, so it leaves the log for the next writer to fold in.
- A read-only open that cannot create the side file, as on a read-only file system, reads alone under a shared lock and refuses the file while a session holds it.
- The replication role and acknowledged peers live in the side file, so a promotion, a demotion, or an acknowledgement in any process holds for the whole session.
- Fencing a writer is one atomic step that needs no lock, since it only takes write rights away.
- The side file's mapping and locks live in a small crate that allows audited unsafe code, so `rhizodb` itself forbids unsafe code, and that crate hands out a mapping only as atomic words, since another process may store into it at any time.

## Open

- How a read-only open joins a session whose side file it may only read, as another user's, or whether it reads a private copy of the shared state, as SQLite falls back to on read-only media.
- Whether the number of slots the side file holds and how often an idle process looks for a new checkpoint need retuning, which tests with many processes and frequent checkpoints decide.
- Whether a journal of the extents each generation reused lets a process keep the rest of its block cache when it adopts a header, which a benchmark of reads after adoption under write load decides.
- Whether a checkpoint may ignore a slot older than a time limit, as a snapshot pin expires, so a stopped process cannot keep the file from reusing space forever, at the cost of that process failing its reads as expired.
- How the block cache budget is shared among the processes of a session, since each takes the default for itself.
- Whether a copy-on-write file system such as ZFS or btrfs is refused for multi-process access, since it may allocate a new block for each store into a mapped page whatever the growth reserved, so a full disk can still kill a process.
- Whether a writer whose release a process held back when that process died looks for the dead slot before its next checkpoint, since a dead process raises no release count.
