# Replication

Decides how an embedded database follows the changes of a writer elsewhere and how writers hand over.

## Background

A host that runs RhizoDB on several machines needs copies of one graph that serve reads and can take over writes. Replication stays inside the embedded library, and the host owns leases, transport, and the routing of writes.

## Decisions

- Replication is embedded, with no server, no consensus protocol, and no async runtime in the library.
- One writer changes a database at a time, and any number of replicas follow it.
- The host owns leases, transport, routing of writes to the writer, and who wins a split, and the engine never picks a winner between two writers of one term.
- Replication is asynchronous, and a host builds semi-synchronous commits from positions and acknowledgements.
- A host waits for a replica to reach the writer's position read right after a commit, instead of a position returned by the commit.
- A position carries a chain hash over every change up to it, so two histories that reused a term, a writer id, and an LSN are told apart.
- A position carries the id of the database its history belongs to, so a wiring mistake is told from a divergence, whose answer of installing a snapshot would replace an unrelated database's data.
- Each term begins with a durable configuration record, and a writer's step down is one too, so the history of terms travels in the log and in every checkpoint, copy, and snapshot, and is never trimmed.
- Every new file and installed copy gets a random incarnation, so a copy of a file never passes as the file that began a term.
- A file's role follows from its history and header, so it survives a restart, and a writer that a promotion made opens fenced after every restart until the host promotes it again.
- A writer that hears of a higher term from a peer's position fences itself, so a host passes only positions of authenticated peers.
- Changes decoded from untrusted bytes fail only as corrupt data.
- `apply` syncs each record on its own, since one sync for several records would let a crash leave damage before a synced record, which recovery reports as corruption.
- Applying the same changes twice is safe.
- An old writer rejoins as a replica without a snapshot only when it holds a prefix of the new writer's history and has heard of no term past the next one.
- A graph format upgrade is a write, so only the writer makes it, and a replica of an older format serves no graph reads until it applies its writer's upgrade, never a half-migrated graph.
- A rolling upgrade restarts the replicas on the new build first, hands writing over to one of them, whose promotion upgrades the graph, and restarts the old writer last, which rejoins as a replica.
- Data that belongs to one node lives in a database file of its own, beside its replica.

## Open

None
