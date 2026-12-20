# Snapshots and log retention

Decides how a database is copied whole to another node and how long its log is kept for peers that read it.

## Background

A replica starts from a copy of the database file and then follows the log from the position that copy holds. The copy must be consistent while the source keeps writing, and the log after that position must still exist when the replica asks for it.

## Decisions

- A snapshot is the last durable checkpoint of the file, never a forced one, so taking one does not stall the writer.
- A snapshot pins its checkpoint's tree only up to a time limit, so a forgotten snapshot cannot stop the file from reusing space forever.
- A snapshot reads blocks past the block cache, so an export does not evict the pages readers use.
- The snapshot stream gives the same bytes at every offset each time it is read, so a cut transfer resumes where it stopped.
- An install leaves the existing database and its log as they were until one rename replaces the file, so a crash or a failure leaves the old database or the new one.
- An installed database is a replica with a fresh incarnation that has seen the snapshot's term, so the changes of any writer older than the snapshot are fenced.
- Install refuses, unless the host forces it, a snapshot older than the term the replaced database has seen, one of another database, and a replaced database whose history or log is damaged, so a forced install is how a damaged or rolled-back node resyncs.
- A node rolled back by a forced install forgets the newer terms it had seen, so the host promotes it only with a term higher than any writer has used.
- The log keeps every segment after the oldest position an acknowledged peer or a snapshot in progress pins.
- The log kept only for peers is capped, and past the cap the peers furthest behind are released and need a new snapshot, while a snapshot in progress keeps its log until its time limit.
- Acknowledged peers are recorded in each header, written with the next checkpoint or clean open or close rather than synced on their own, and the log a recorded peer needs is never released before a newer header records it, so a crash never forgets a peer.
- Snapshot pins live in memory and end with the process that holds them.
- In a multi-process session, a snapshot or an acknowledgement in any process keeps the log and the blocks it needs for every process.

## Open

None
