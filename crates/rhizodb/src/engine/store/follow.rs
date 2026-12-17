use std::sync::Arc;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use crate::engine::block_file::FileSystem;
use crate::engine::crash_point;
use crate::engine::error::EngineError;
use crate::engine::extent::Blocks;
use crate::engine::extent::ExtentTable;
use crate::engine::header::Header;
use crate::engine::header::Retained;
use crate::engine::layout::BLOCK;
use crate::engine::layout::ExtentId;
use crate::engine::session::ReplicationRecord;
use crate::engine::session::RoleWord;
use crate::engine::session::Session;
use crate::engine::session::Tail;
use crate::engine::staged::Staged;
use crate::engine::view::Layers;
use crate::engine::view::View;
use crate::engine::wal_format::chain_after;
use crate::engine::wal_format::encode_record;

use super::Durable;
use super::Identity;
use super::JOIN_TRIES;
use super::ReadingHeld;
use super::Shared;
use super::Writer;
use super::held_free_space;
use super::lock;
use super::open::load_pages;
use super::open::outrun;
use super::replica;
use super::replica::Role;
use super::stage_record;

impl<F: FileSystem + 'static> Shared<F> {
    // ast-grep-ignore
    // Takes the hook out while it runs, so a hook that reaches into this process again finds none.
    pub(super) fn role_step(&self, _step: &str) {
        #[cfg(test)]
        {
            let taken = lock(&self.role_steps).take();
            if let Some(mut step) = taken {
                (step.0)(_step);
                lock(&self.role_steps).get_or_insert(step);
            }
        }
    }

    /// The replication role and the count of fences, which the session shares and a process
    /// alone keeps in its own memory.
    pub(crate) fn role_word(&self) -> RoleWord {
        match &self.session {
            Some(session) => session.role_word(),
            None => RoleWord::from_bits(self.local_role.load(Ordering::SeqCst)),
        }
    }

    /// Replaces the role word `current` with `new`, or returns the word a fence or another
    /// process left there since it was read.
    pub(crate) fn change_role(&self, current: RoleWord, new: RoleWord) -> Result<(), RoleWord> {
        match &self.session {
            Some(session) => session.change_role(current, new),
            None => self
                .local_role
                .compare_exchange(
                    current.bits(),
                    new.bits(),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .map(drop)
                .map_err(RoleWord::from_bits),
        }
    }

    /// Sets the role to `role` whatever fences came before, which only a holder of the write
    /// lock that decided from the newest state does.
    pub(crate) fn set_role(&self, role: Role) {
        let mut current = self.role_word();
        while let Err(found) = self.change_role(current, current.with_role(role)) {
            current = found;
        }
    }

    /// Raises the count of fences and turns a writer fenced, without a lock.
    pub(crate) fn fence(&self) -> RoleWord {
        let mut current = self.role_word();
        loop {
            let fenced = current.fenced();
            match self.change_role(current, fenced) {
                Ok(()) => return fenced,
                Err(found) => current = found,
            }
        }
    }

    /// Raises the highest term any process heard of to at least `term`, and returns the one
    /// before.
    pub(crate) fn raise_observed_term(&self, term: u64) -> u64 {
        match &self.session {
            Some(session) => session.observe_term(term),
            None => self.local_observed.fetch_max(term, Ordering::SeqCst),
        }
    }

    /// The highest term any process heard of.
    pub(crate) fn observed_term(&self) -> u64 {
        match &self.session {
            Some(session) => session.observed_term(),
            None => self.local_observed.load(Ordering::SeqCst),
        }
    }

    /// Whether the calling thread holds this process's write transaction or other write.
    pub(crate) fn writes_on_this_thread(&self) -> bool {
        *lock(&self.writing_thread) == Some(thread::current().id())
    }

    /// Whether a commit may append now: this process writes and the role is the writer.
    pub(crate) fn accepts_writes(&self) -> bool {
        !self.read_only && self.role_word().role() == Some(Role::Writer)
    }

    /// Records in this process's slot the oldest LSN its pins need the log after, so every
    /// writer of the session keeps that log.
    pub(crate) fn publish_pins(&self) {
        if let Some(session) = &self.session {
            let mut retention = lock(&self.retention);
            retention.expire(self.now());
            session.hold_pin(retention.oldest_pin());
        }
    }

    pub(super) fn needs_follow(&self) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        self.follow_failed.load(Ordering::SeqCst)
            || session.log_end() > lock(&self.published).view.snapshot
            || session.published_header().map_or(true, |header| {
                header
                    .is_some_and(|header| header.generation > lock(&self.durable).header.generation)
            })
    }

    pub(super) fn catch_up(&self) -> Result<(), EngineError> {
        let cursor = lock(&self.follow);
        if !self.needs_follow() {
            return Ok(());
        }
        let outcome = self.catch_up_holding(cursor, false);
        self.follow_failed.store(outcome.is_err(), Ordering::SeqCst);
        outcome
    }

    // ast-grep-ignore
    // Under the write lock nothing moves the tail, so this process holds every commit once caught up.
    pub(super) fn catch_up_writer(&self, writer: &mut Writer<F>) -> Result<(), EngineError> {
        let Some(session) = self.session.as_ref() else {
            return Ok(());
        };
        session.repair_log_end();
        let cursor = lock(&self.follow);
        if self.needs_follow() {
            let outcome = self.catch_up_holding(cursor, false);
            self.follow_failed.store(outcome.is_err(), Ordering::SeqCst);
            outcome?;
        } else {
            drop(cursor);
        }
        let Some(tail) = session.published_tail() else {
            return Ok(());
        };
        let (snapshot, chain) = {
            let published = lock(&self.published);
            (published.view.snapshot, published.chain)
        };
        if tail.next_lsn != snapshot + 1 || tail.chain != chain {
            return Err(EngineError::corrupt(format!(
                "the session's log ends before LSN {} but this process caught up to LSN {snapshot}",
                tail.next_lsn
            )));
        }
        writer.last_lsn = snapshot;
        writer.chain = chain;
        writer.last_hlc = writer.last_hlc.max(tail.hlc);
        if let Some(newest) = lock(&self.epochs).last()
            && newest.term > writer.term
        {
            writer.term = newest.term;
        }
        if let Some(wal) = writer.wal.as_mut() {
            let moved = wal.tail()? != (tail.segment, tail.end_block, tail.next_lsn);
            if let Err(error) = wal.follow((tail.segment, tail.end_block, tail.next_lsn)) {
                self.poison_with(&error);
                return Err(error);
            }
            let first = lock(&self.durable).header.wal.first_segment;
            wal.forget_removed_before(first)?;
            if moved {
                crash_point::reached("tail-taken-over");
            }
            self.wal_bytes.store(wal.size(), Ordering::Relaxed);
            self.log_first
                .store(wal.first_sequence(), Ordering::Relaxed);
        }
        Ok(())
    }

    pub(super) fn catch_up_holding(
        &self,
        mut cursor: MutexGuard<'_, replica::Cursor>,
        checkpointing: bool,
    ) -> Result<(), EngineError> {
        let shared = self;
        let Some(session) = shared.session.as_ref() else {
            return Ok(());
        };
        let _changing = shared
            .follow_gate
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let mut changed = false;
        let followed = self.follow_holding(session, &mut cursor, checkpointing, &mut changed);
        if changed || followed.is_err() {
            shared.follow_epoch.fetch_add(1, Ordering::SeqCst);
        }
        followed
    }

    fn follow_holding(
        &self,
        session: &Session,
        cursor: &mut MutexGuard<'_, replica::Cursor>,
        checkpointing: bool,
        changed: &mut bool,
    ) -> Result<(), EngineError> {
        let shared = self;
        let _reading = self.hold_reading();
        let mut applied = false;
        for _ in 0..JOIN_TRIES {
            let until = session.log_end();
            crash_point::reached("bound-read");
            let last_segment = session
                .published_tail()
                .map_or(u64::MAX, |tail| tail.segment);
            let next = lock(&shared.published).view.snapshot + 1;
            let header = lock(&shared.durable).header;
            let complete = replica::follow_published(
                &*shared.fs,
                &shared.name,
                &header,
                cursor,
                next,
                (until, last_segment),
                &mut |record| {
                    applied = true;
                    *changed = true;
                    self.follow_record(record)
                },
            )?;
            let adopted = self.adopt(session, !complete, checkpointing)?;
            *changed |= adopted;
            applied |= adopted;
            if complete {
                if applied {
                    *lock(&shared.epochs) =
                        replica::load_epochs(&lock(&shared.published).view.layers)?;
                }
                shared.hold_own_trees();
                return Ok(());
            }
            if !adopted {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Err(outrun(
            "the log that a multi-process session published kept being released while it was read",
        ))
    }

    // ast-grep-ignore
    // Held in the slot before the catch-up reads the log's bounds or a header, so every checkpoint whose release begins after that keeps the log after this process's snapshot, and only one already under way can make the catch-up adopt a newer header and read again.
    fn hold_reading(&self) -> ReadingHeld<'_, F> {
        let snapshot = lock(&self.published).view.snapshot;
        lock(&self.retention).reading = Some(snapshot);
        self.publish_pins();
        ReadingHeld { shared: self }
    }

    fn follow_record(&self, record: crate::engine::wal_format::Record) -> Result<(), EngineError> {
        let shared = self;
        let (layers, horizon, snapshot, chain) = {
            let published = lock(&shared.published);
            let snapshot = published.view.snapshot;
            let oldest = published.readers.keys().next().copied().unwrap_or(snapshot);
            (
                Arc::clone(&published.view.layers),
                oldest.min(snapshot),
                snapshot,
                published.chain,
            )
        };
        if record.prev.is_some_and(|prev| prev != chain) {
            return Err(EngineError::corrupt(format!(
                "the published log record at LSN {} does not follow the record before it",
                record.lsn
            )));
        }
        let chain = chain_after(chain, &encode_record(&record)?);
        let lsn = record.lsn;
        let mut staged = Staged::new(View::new(snapshot, Arc::clone(&layers)));
        stage_record(&mut staged, record.lsn, record.term, record.body)?;
        layers.active.apply(lsn, staged.into_changes(), horizon);
        let mut published = lock(&shared.published);
        published.view.snapshot = lsn;
        published.chain = chain;
        Ok(())
    }

    /// Adopts the newest whole checkpoint the session published, when it is newer than this
    /// process's and this process holds every commit it does or `released` says the log before
    /// it is gone, and returns whether it did. A writer adopts none while a checkpoint of its own
    /// runs, unless `checkpointing` says that checkpoint is the caller, before it freezes.
    pub(crate) fn adopt(
        &self,
        session: &Session,
        released: bool,
        checkpointing: bool,
    ) -> Result<bool, EngineError> {
        let shared = self;
        let Some(header) = session.published_header()? else {
            return Ok(false);
        };
        if header.generation <= lock(&shared.durable).header.generation {
            return Ok(false);
        }
        let snapshot = lock(&shared.published).view.snapshot;
        if !released && snapshot < header.checkpoint_lsn {
            return Ok(false);
        }
        let running = (!shared.read_only && !checkpointing).then(|| lock(&shared.running));
        if running.as_ref().is_some_and(|running| **running) {
            return Ok(false);
        }
        shared.pages.forget_cached();
        let mut loaded = load_pages(Arc::clone(&shared.pages), header, Retained::default())?;
        lock(&shared.trees).push(Arc::downgrade(&loaded.tree));
        if !shared.read_only {
            loaded
                .extents
                .cover_file(shared.pages.file_bytes()? / BLOCK as u64);
            let durable = lock(&shared.durable);
            shared.hold_adopted_free_space(&durable, &loaded.extents, header.generation);
        }
        {
            let mut published = lock(&shared.published);
            let active = Arc::new(published.view.layers.active.after(header.checkpoint_lsn));
            published.view.layers = Arc::new(Layers {
                active,
                frozen: None,
                tree: Arc::clone(&loaded.tree),
            });
            if published.view.snapshot < header.checkpoint_lsn {
                published.view.snapshot = header.checkpoint_lsn;
                published.chain = header.replication.checkpoint_chain;
            }
        }
        *lock(&shared.identity) = Identity {
            database_id: header.database_id,
            replication: header.replication,
        };
        shared
            .needed
            .store(header.wal.first_segment, Ordering::Relaxed);
        shared.pages.note_synced(header.generation);
        *lock(&shared.durable) = Durable {
            header,
            extents: loaded.extents,
            catalog: loaded.catalog,
            tree: loaded.tree,
        };
        drop(running);
        #[cfg(test)]
        let _ = super::ADOPTED.try_with(|hook| hook.borrow_mut().take().map(|run| run()));
        Ok(true)
    }

    // ast-grep-ignore
    // Rules 118 to 120 of the design: what the adopted generation freed stays held as long as a tree of that generation's parent may reach it.
    fn hold_adopted_free_space(&self, durable: &Durable, adopted: &ExtentTable, generation: u64) {
        if generation != durable.header.generation + 1 {
            let (quarantine, freed) = held_free_space(adopted, generation);
            lock(&self.quarantine).extend(quarantine);
            lock(&self.freed).extend(freed);
            return;
        }
        let before = &durable.extents.entries;
        let mut quarantine = lock(&self.quarantine);
        for (id, entry) in before {
            if !adopted.entries.contains_key(id) {
                quarantine.insert(entry.slot, generation);
            }
        }
        drop(quarantine);
        let freed: Vec<(ExtentId, Blocks)> = before
            .iter()
            .filter_map(|(id, before)| {
                let after = adopted.entries.get(id)?;
                let freed = before.used.without(&after.used);
                (!freed.is_empty()).then_some((*id, freed))
            })
            .collect();
        if !freed.is_empty() {
            lock(&self.freed).insert(generation, freed);
        }
    }

    // ast-grep-ignore
    // What an open tells its session once its writes are made: its header and log tail when it writes, and the replication record and peers when it writes or gets the session ready.
    pub(super) fn publish_open(&self, read_only: bool, published: bool) -> Result<(), EngineError> {
        let Some(session) = &self.session else {
            return Ok(());
        };
        if read_only && session.is_getting_ready() {
            session.publish_header(&lock(&self.durable).header);
            session.publish_replayed_end(lock(&self.writer).last_lsn);
        } else if !read_only && !published {
            session.publish_header(&lock(&self.durable).header);
            let writer = lock(&self.writer);
            if let Some(wal) = &writer.wal {
                let (segment, end_block, next_lsn) = wal.tail()?;
                session.publish_tail(Tail {
                    segment,
                    end_block,
                    next_lsn,
                    chain: writer.chain,
                    hlc: writer.last_hlc,
                });
            }
        }
        if session.is_getting_ready() || (!read_only && !published) {
            let replication = lock(&self.durable).header.replication;
            session.publish_replication(ReplicationRecord {
                seen_term: replication.seen_term,
                replica: replication.replica,
                incarnation: replication.incarnation,
            });
            let peers: Vec<(Vec<u8>, u64)> = lock(&self.retention)
                .peers
                .iter()
                .map(|(peer, lsn)| (peer.clone(), *lsn))
                .collect();
            let held = session.is_getting_ready() || session.lock_peers().is_ok();
            if held {
                session.publish_peers(&peers);
                if !session.is_getting_ready() {
                    session.unlock_peers()?;
                }
            }
        }
        Ok(())
    }

    /// Publishes `header`, once durable, to the other processes of the session, unless it holds
    /// only some stages of a checkpoint, which no other process adopts.
    pub(crate) fn publish_header(&self, header: &Header) {
        if let Some(session) = &self.session
            && header.staged_lsn == 0
        {
            session.publish_header(header);
        }
    }
}
