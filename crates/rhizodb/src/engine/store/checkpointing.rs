use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use crate::engine::block_file::BlockFile;
use crate::engine::block_file::FileSystem;
use crate::engine::catalog::Root;
use crate::engine::checkpoint::Checkpointer;
use crate::engine::checkpoint::Finished;
use crate::engine::checkpoint::LongValues;
use crate::engine::crash_point;
use crate::engine::error::EngineError;
use crate::engine::extent::Blocks;
use crate::engine::extent::ExtentTable;
use crate::engine::header;
use crate::engine::header::FORMAT_MINOR;
use crate::engine::header::Header;
use crate::engine::header::Replication;
use crate::engine::header::Retained;
use crate::engine::header::WalIdentity;
use crate::engine::layout::BLOCK;
use crate::engine::layout::EXTENT_BLOCKS;
use crate::engine::layout::ExtentId;
use crate::engine::layout::TableId;
use crate::engine::memtable::Bytes;
use crate::engine::memtable::Memtable;
use crate::engine::memtable::Slot;
use crate::engine::session::Session;
use crate::engine::session::Tail;
use crate::engine::tree::Tree;
use crate::engine::view::Layers;
use crate::engine::wal::Wal;

use super::AdoptionWait;
use super::Durable;
use super::Job;
use super::RETIRED_POLL;
use super::Retention;
use super::Shared;
use super::Task;
use super::Writer;
use super::lock;
use super::read_header;

#[derive(Clone, Copy, Debug)]
enum Stage {
    Partial,
    Whole { clean: bool },
}

const STAGE_SHARE: u64 = 8;

fn parts(changes: &[(Bytes, Slot)], blocks: u64) -> Vec<&[(Bytes, Slot)]> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut held = 0;
    for (index, (key, slot)) in changes.iter().enumerate() {
        held += (key.len() + slot.as_ref().map_or(0, |value| value.len())) as u64;
        if held >= blocks.saturating_mul(BLOCK as u64) || (index + 1 - start) as u64 >= blocks {
            parts.push(&changes[start..=index]);
            start = index + 1;
            held = 0;
        }
    }
    if start < changes.len() {
        parts.push(&changes[start..]);
    }
    parts
}

pub(super) fn checkpoint_worker<F: FileSystem + 'static>(
    shared: &Shared<F>,
    receiver: &mpsc::Receiver<Task>,
) {
    let mut retired: Vec<Arc<Memtable>> = Vec::new();
    loop {
        let task = if retired.is_empty() && !shared.compaction_due.load(Ordering::Acquire) {
            receiver.recv().ok()
        } else {
            match receiver.recv_timeout(RETIRED_POLL) {
                Ok(task) => Some(task),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    free_retired(shared, &mut retired);
                    shared.compact_when_due();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => None,
            }
        };
        let Some(task) = task else {
            return;
        };
        match task {
            Task::Checkpoint(job) => {
                retired.push(Arc::clone(&job.frozen));
                shared.run_checkpoint(job, false);
            }
            Task::RemoveAside => shared.remove_segments_set_aside(),
        }
        free_retired(shared, &mut retired);
    }
}

fn free_retired<F: FileSystem>(shared: &Shared<F>, retired: &mut Vec<Arc<Memtable>>) {
    #[cfg(test)]
    if shared.keeping_retired.load(Ordering::Acquire) {
        return;
    }
    #[cfg(not(test))]
    let _ = shared;
    retired.retain(|memtable| Arc::strong_count(memtable) > 1);
}

// ast-grep-ignore
// At least the blocks that `changes` take once written: the memory a memtable of `bytes` holds, which counts each version beyond what a page keeps of it, and each long value's run whole, rounded up to blocks.
fn blocks_of(bytes: u64, changes: &BTreeMap<TableId, Vec<(Bytes, Slot)>>) -> u64 {
    let runs: u64 = changes
        .values()
        .flatten()
        .filter_map(|(_, slot)| slot.as_ref())
        .filter(|value| value.len() > crate::engine::node::INLINE_VALUE)
        .map(|value| (value.len() as u64).div_ceil(BLOCK as u64))
        .sum();
    bytes.div_ceil(BLOCK as u64) + runs
}

fn live_blocks(extents: &ExtentTable) -> u64 {
    extents
        .entries
        .values()
        .map(|entry| u64::from(entry.live()))
        .sum()
}

pub(super) struct EndCheckpointOnDrop<'a, F: FileSystem + 'static> {
    pub(super) shared: &'a Shared<F>,
    pub(super) completed: bool,
}

impl<F: FileSystem + 'static> Drop for EndCheckpointOnDrop<'_, F> {
    fn drop(&mut self) {
        if !self.completed {
            self.shared.poison();
        }
        self.shared.end_checkpoint();
    }
}

impl<F: FileSystem + 'static> Shared<F> {
    // ast-grep-ignore
    // A commit far past the memtable limit waits for the checkpoint another process runs, and adopts it, rather than growing its memtable without bound.
    pub(super) fn wait_for_another_checkpoint(&self) {
        match self.begin_checkpoint(true) {
            Ok(true) => self.end_checkpoint(),
            Ok(false) => {}
            Err(error) => self.poison_with(&error),
        }
    }

    pub(super) fn wait_for_checkpoint(&self) {
        let mut running = lock(&self.running);
        while *running {
            running = self
                .finished
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    // ast-grep-ignore
    // Publishes the new tail so the other processes of the session follow the log to the empty segment, as they do after a segment that a commit starts.
    pub(super) fn start_empty_segment(&self, writer: &mut Writer<F>) -> Result<(), EngineError> {
        let Some(wal) = writer.wal.as_mut() else {
            return Ok(());
        };
        if !wal.start_empty_segment(writer.last_hlc)? {
            return Ok(());
        }
        self.wal_bytes.store(wal.size(), Ordering::Relaxed);
        if let Some(session) = &self.session {
            let _cursor = lock(&self.follow);
            let (segment, end_block, next_lsn) = wal.tail()?;
            session.publish_tail(Tail {
                segment,
                end_block,
                next_lsn,
                chain: writer.chain,
                hlc: writer.last_hlc,
            });
        }
        Ok(())
    }

    pub(super) fn drop_segments(&self, writer: &mut Writer<F>) {
        let Some(sequence) = self.take_droppable() else {
            return;
        };
        if let Some(wal) = writer.wal.as_mut() {
            wal.drop_before(self.releasable_from(wal, sequence));
            self.wal_bytes.store(wal.size(), Ordering::Relaxed);
            self.log_first
                .store(wal.first_sequence(), Ordering::Relaxed);
        }
    }

    // ast-grep-ignore
    // The lock outlasts the removal, so a compaction, which holds the write lock that every commit sets segments aside under, returns from here only once no file of them is left, whichever thread was removing them.
    pub(super) fn remove_segments_set_aside(&self) {
        let _removing = lock(&self.removing_aside);
        let aside = std::mem::take(&mut *lock(&self.aside));
        for detached in aside {
            detached.remove();
        }
    }

    // ast-grep-ignore
    // Never past the log that a peer kept now needs from the position the newest durable header records for it, since recovery keeps each peer at that position and forgets one whose log is gone; the next header records the newer position and lets the log go.
    pub(super) fn releasable_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let from = self.recorded_releasable_from(wal, needed);
        self.release_held.store(from < needed, Ordering::SeqCst);
        from
    }

    fn recorded_releasable_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let keep = self.retained_from(wal, needed);
        let Some(recorded) = self.durable_recorded_peers() else {
            return 0;
        };
        let first = wal.first_lsn();
        let retention = lock(&self.retention);
        recorded
            .iter()
            .filter(|(peer, lsn)| {
                lsn.saturating_add(1) >= first && retention.peers.contains_key(peer)
            })
            .map(|(_, lsn)| wal.first_needed(*lsn))
            .fold(keep, u64::min)
    }

    // ast-grep-ignore
    // The peers that the newest header slot known to be durable records: no newer than the newest header this process synced or loaded, or the newest the session published, which is published only after its sync, since a slot written past both may not survive a crash. It takes no lock a checkpoint holds, so a commit that releases the log never waits on one. None when the slots cannot be read.
    fn durable_recorded_peers(&self) -> Option<Vec<(Vec<u8>, u64)>> {
        let own = self.pages.synced_generation();
        let published = self
            .session
            .as_ref()
            .and_then(|session| session.published_header().ok().flatten())
            .map_or(0, |header| header.generation);
        let known = own.max(published);
        let mut newest: Option<(u64, Retained)> = None;
        for slot in 0..2 {
            let mut block = vec![0; BLOCK];
            self.pages.file().read(slot, &mut block).ok()?;
            let Ok(header) = header::decode_slot(&block, slot) else {
                continue;
            };
            if header.generation > known
                || newest
                    .as_ref()
                    .is_some_and(|(generation, _)| *generation >= header.generation)
            {
                continue;
            }
            newest = Some((header.generation, header::decode_retained(&block).ok()?));
        }
        newest.map(|(_, retained)| retained.peers)
    }

    pub(super) fn retained_from(&self, wal: &Wal<F>, needed: u64) -> u64 {
        let mut retention = lock(&self.retention);
        retention.expire(self.now());
        let first = wal.first_lsn();
        let others = self.session.as_ref().and_then(Session::oldest_other_pin);
        let pinned = retention
            .oldest_pin()
            .into_iter()
            .chain(others)
            .min()
            .map_or(needed, |lsn| wal.first_needed(lsn).min(needed));
        let limit = self.options.max_retained_bytes;
        let changed = self.change_peers(&mut retention, |peers| {
            peers.retain(|_, lsn| lsn.saturating_add(1) >= first);
            while let Some(oldest) = peers.values().min().copied() {
                let from = wal.first_needed(oldest);
                if from >= needed {
                    break;
                }
                if wal.size_between(from, needed) <= limit {
                    return from.min(pinned);
                }
                peers.retain(|_, lsn| *lsn != oldest);
            }
            pinned
        });
        changed.unwrap_or(pinned)
    }

    // ast-grep-ignore
    // The process's retention mutex, then the session's peers lock, which no holder waits behind another lock with, so the table changes as one in every process.
    pub(super) fn change_peers<R>(
        &self,
        retention: &mut Retention,
        change: impl FnOnce(&mut BTreeMap<Vec<u8>, u64>) -> R,
    ) -> Result<R, EngineError> {
        let Some(session) = self.session.as_ref().filter(|_| !self.read_only) else {
            return Ok(change(&mut retention.peers));
        };
        session.lock_peers()?;
        if let Some(published) = session.published_peers() {
            retention.peers = published.into_iter().collect();
        }
        let before = retention.peers.clone();
        let result = change(&mut retention.peers);
        if retention.peers != before {
            let peers: Vec<(Vec<u8>, u64)> = retention
                .peers
                .iter()
                .map(|(peer, lsn)| (peer.clone(), *lsn))
                .collect();
            session.publish_peers(&peers);
        }
        session.unlock_peers()?;
        Ok(result)
    }

    // ast-grep-ignore
    // The acknowledged peers of every process, as the session last published them.
    pub(super) fn refresh_peers(&self, retention: &mut Retention) {
        if let Some(published) = self.session.as_ref().and_then(Session::published_peers) {
            retention.peers = published.into_iter().collect();
        }
    }

    pub(super) fn held_blocks(&self) -> u64 {
        let oldest = self.oldest_tree();
        let blocks: u64 = lock(&self.freed)
            .iter()
            .filter(|(generation, _)| **generation > oldest)
            .flat_map(|(_, freed)| freed.iter())
            .map(|(_, blocks)| u64::from(blocks.count()))
            .sum();
        let slots = lock(&self.quarantine)
            .values()
            .filter(|dropped| **dropped > oldest)
            .count() as u64;
        blocks + slots * u64::from(EXTENT_BLOCKS)
    }

    pub(super) fn retained_area(&self, header: &Header) -> Retained {
        let mut retention = lock(&self.retention);
        self.refresh_peers(&mut retention);
        let peers: Vec<(Vec<u8>, u64)> = retention
            .peers
            .iter()
            .map(|(peer, lsn)| (peer.clone(), *lsn))
            .collect();
        let first = self.log_first.load(Ordering::Relaxed);
        Retained {
            from: if peers.is_empty() && first >= header.wal.first_segment {
                0
            } else {
                first
            },
            peers,
        }
    }

    pub(super) fn reconsider_retention(&self) {
        let needed = self.needed.load(Ordering::Relaxed);
        lock(&self.droppable).get_or_insert(needed);
        if let Some(session) = &self.session {
            session.note_release();
        }
    }

    // ast-grep-ignore
    // The segment before which this process may release the log, after a checkpoint or a change of what this process holds, or after any process of the session let go of log while the last release here was held back. A pin that another process drops after this reads the count raises it again, so a release that the pin held back is tried at the next commit.
    pub(super) fn take_droppable(&self) -> Option<u64> {
        let mut droppable = lock(&self.droppable);
        if let Some(session) = &self.session {
            let releases = session.releases();
            if self.releases_seen.swap(releases, Ordering::SeqCst) != releases
                && self.release_held.load(Ordering::SeqCst)
            {
                droppable.get_or_insert(self.needed.load(Ordering::Relaxed));
            }
        }
        droppable.take()
    }

    // ast-grep-ignore
    // Keeps the log that this process may release now, until the next checkpoint or change of what a process of the session holds.
    pub(super) fn keep_droppable(&self) {
        let mut droppable = lock(&self.droppable);
        if let Some(session) = &self.session {
            self.releases_seen
                .store(session.releases(), Ordering::SeqCst);
        }
        droppable.take();
    }

    // ast-grep-ignore
    // The in-process checkpoint mutex, then the session's checkpoint lock, then every newer header, so a checkpoint builds on the newest tree of the session.
    pub(super) fn begin_checkpoint(&self, wait: bool) -> Result<bool, EngineError> {
        {
            let mut running = lock(&self.running);
            while wait && *running {
                running = self
                    .finished
                    .wait(running)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if *running || self.is_poisoned() {
                return Ok(false);
            }
            *running = true;
        }
        let Some(session) = self.session.as_ref().filter(|_| !self.read_only) else {
            return Ok(true);
        };
        let ready = (|| {
            if !session.holds_checkpoint() {
                if !session.lock_checkpoint(wait)? {
                    return Ok(false);
                }
                self.took_checkpoint_lock.store(true, Ordering::SeqCst);
            }
            self.adopt_newest(session)
        })();
        if !matches!(ready, Ok(true)) {
            self.end_checkpoint();
        } else {
            crash_point::reached("checkpoint-lock-taken");
        }
        ready
    }

    fn end_checkpoint(&self) {
        if self.took_checkpoint_lock.swap(false, Ordering::SeqCst)
            && let Some(session) = &self.session
            && let Err(error) = session.unlock_checkpoint()
        {
            self.poison_with(&error);
        }
        *lock(&self.running) = false;
        self.finished.notify_all();
    }

    // ast-grep-ignore
    // A whole header in the file that the session never published was written by a process that died before it published it; a staged one is never adopted, and this process's header outranks it at once.
    fn adopt_newest(&self, session: &Session) -> Result<bool, EngineError> {
        self.catch_up_holding(lock(&self.follow), true)?;
        let (found, _) = read_header(self.pages.file())?;
        if found.generation > lock(&self.durable).header.generation && found.staged_lsn == 0 {
            self.pages.sync()?;
            session.publish_header(&found);
            self.catch_up_holding(lock(&self.follow), true)?;
        }
        let published = session
            .published_header()?
            .map_or(0, |header| header.generation);
        let mut durable = lock(&self.durable);
        if durable.header.generation < published {
            return Ok(false);
        }
        if found.generation > durable.header.generation {
            self.outrank(&mut durable, found.generation)?;
        }
        Ok(true)
    }

    // ast-grep-ignore
    // Writes this process's durable header again above `found`, a staged header of a process that died, before this checkpoint trims or reuses the blocks only that header reaches, so an open after every process died loads this tree; a torn write leaves that header, whose blocks are still whole.
    fn outrank(&self, durable: &mut Durable, found: u64) -> Result<(), EngineError> {
        let header = Header {
            generation: found + 1,
            ..durable.header
        };
        self.pages
            .write_header(&header, &self.retained_area(&header))?;
        durable.header = header;
        self.publish_header(&header);
        Ok(())
    }

    pub(super) fn freeze(&self, writer: &mut Writer<F>, wait: bool) -> Option<Job> {
        match self.begin_checkpoint(wait) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                self.poison_with(&error);
                return None;
            }
        }
        let Some(wal) = writer.wal.as_ref() else {
            self.end_checkpoint();
            return None;
        };
        let mut published = lock(&self.published);
        let layers = &published.view.layers;
        let frozen = Arc::clone(&layers.active);
        let tree = Arc::clone(&layers.tree);
        published.view.layers = Arc::new(Layers {
            active: Arc::new(Memtable::default()),
            frozen: Some(Arc::clone(&frozen)),
            tree,
        });
        Some(Job {
            frozen,
            lsn: writer.last_lsn,
            hlc: writer.last_hlc,
            chain: writer.chain,
            first_segment: wal.first_needed(writer.last_lsn),
        })
    }

    pub(super) fn run_checkpoint(&self, job: Job, clean: bool) {
        #[cfg(test)]
        drop(lock(&self.checkpoint_gate));
        let mut finish = EndCheckpointOnDrop {
            shared: self,
            completed: false,
        };
        let result = self.write_checkpoint(&job, clean);
        match result {
            Ok(tree) => {
                self.publish_checkpoint(&job, tree);
                let trimmed = self.trim(&mut lock(&self.durable));
                if let Err(error) = trimmed {
                    self.poison_with(&error);
                } else if !self.keeping_free_space.load(Ordering::Acquire)
                    && self.holds_too_much_free_space()
                {
                    self.compact_unless_held();
                }
            }
            Err(error) => self.poison_with(&error),
        }
        finish.completed = true;
    }

    // ast-grep-ignore
    // Readers take the tree that holds the job's commits in place of the frozen memtable, and the log before the segment the job needs may go.
    fn publish_checkpoint(&self, job: &Job, tree: Arc<Tree>) {
        let mut published = lock(&self.published);
        let active = Arc::clone(&published.view.layers.active);
        published.view.layers = Arc::new(Layers {
            active,
            frozen: None,
            tree,
        });
        drop(published);
        self.needed.store(job.first_segment, Ordering::Relaxed);
        *lock(&self.droppable) = Some(job.first_segment);
    }

    pub(super) fn compact_unless_held(&self) {
        let durable = lock(&self.durable).tree.generation;
        if self.oldest_tree() < durable {
            self.compaction_due.store(true, Ordering::Release);
        } else {
            self.compaction_due.store(false, Ordering::Release);
            if let Err(error) = self.compact(None) {
                self.poison_with(&error);
            }
        }
    }

    fn compact_when_due(&self) {
        if !self.compaction_due.load(Ordering::Acquire) {
            return;
        }
        if self.is_poisoned() {
            self.compaction_due.store(false, Ordering::Release);
            return;
        }
        match self.begin_checkpoint(false) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => return self.poison_with(&error),
        }
        let mut finish = EndCheckpointOnDrop {
            shared: self,
            completed: false,
        };
        if self.holds_too_much_free_space() {
            self.compact_unless_held();
        } else {
            self.compaction_due.store(false, Ordering::Release);
        }
        finish.completed = true;
    }

    pub(super) fn holds_too_much_free_space(&self) -> bool {
        let Ok(file) = self.pages.file_bytes() else {
            return false;
        };
        let live = lock(&self.durable)
            .extents
            .entries
            .values()
            .map(|entry| u64::from(entry.live()))
            .sum::<u64>()
            * BLOCK as u64;
        let slack = self.options.reclaim_slack;
        let open_extent = u64::from(EXTENT_BLOCKS) * BLOCK as u64;
        let compacted = self.compacted_bytes.load(Ordering::Relaxed);
        file > live
            .saturating_mul(2)
            .saturating_add(slack)
            .saturating_add(open_extent)
            && file > compacted.saturating_add(live.max(slack))
    }

    fn write_checkpoint(&self, job: &Job, clean: bool) -> Result<Arc<Tree>, EngineError> {
        let mut durable = lock(&self.durable);
        self.trim(&mut durable)?;
        crash_point::reached("checkpoint-trimmed");
        let changes = job.frozen.newest();
        if changes.is_empty() && !durable.header.catalog.is_null() && !self.can_move_down(&durable)
        {
            let header = Header {
                generation: durable.header.generation + 1,
                checkpoint_lsn: job.lsn,
                checkpoint_hlc: job.hlc,
                wal: WalIdentity {
                    first_segment: job.first_segment,
                    ..durable.header.wal
                },
                clean,
                staged_lsn: 0,
                replication: Replication {
                    checkpoint_chain: job.chain,
                    ..durable.header.replication
                },
                ..durable.header
            };
            self.pages
                .write_header(&header, &self.retained_area(&header))?;
            crash_point::reached("header-written");
            self.publish_header(&header);
            crash_point::reached("header-published");
            durable.header = header;
            return Ok(Arc::clone(&durable.tree));
        }
        let stage = self.stage_blocks(&durable.extents);
        let mut checkpointer = Checkpointer::new(
            &self.pages,
            self.extents_to_place(&durable.extents),
            job.lsn,
            durable.header.generation + 1,
        );
        let mut roots = durable.tree.roots.clone();
        for (table, changes) in &changes {
            let parts = match roots.get(table) {
                Some(_) => parts(changes, stage),
                None => vec![changes.as_slice()],
            };
            for part in parts {
                match checkpointer.merge_table(*table, roots.get(table).copied(), part)? {
                    Some(root) => roots.insert(*table, root),
                    None => roots.remove(table),
                };
                if checkpointer.freed() >= stage {
                    let finished = checkpointer.finish(roots.clone(), &durable.catalog)?;
                    let tree =
                        self.install(&mut durable, roots.clone(), finished, job, Stage::Partial)?;
                    self.publish_tree(tree);
                    checkpointer = Checkpointer::new(
                        &self.pages,
                        self.extents_to_place(&durable.extents),
                        job.lsn,
                        durable.header.generation + 1,
                    );
                    #[cfg(test)]
                    let _ = super::STAGE_PLACED
                        .try_with(|hook| hook.borrow_mut().take().map(|run| run()));
                }
            }
        }
        let finished = checkpointer.finish(roots.clone(), &durable.catalog)?;
        self.install(&mut durable, roots, finished, job, Stage::Whole { clean })
    }

    fn stage_blocks(&self, extents: &ExtentTable) -> u64 {
        let live: u64 = extents
            .entries
            .values()
            .map(|entry| u64::from(entry.live()))
            .sum();
        (live / STAGE_SHARE).max(self.options.stage_floor)
    }

    fn publish_tree(&self, tree: Arc<Tree>) {
        let mut published = lock(&self.published);
        let layers = &published.view.layers;
        published.view.layers = Arc::new(Layers {
            active: Arc::clone(&layers.active),
            frozen: layers.frozen.clone(),
            tree,
        });
    }

    fn install(
        &self,
        durable: &mut Durable,
        roots: BTreeMap<TableId, Root>,
        finished: Finished,
        job: &Job,
        stage: Stage,
    ) -> Result<Arc<Tree>, EngineError> {
        self.pages.sync()?;
        let generation = durable.header.generation + 1;
        let first = finished
            .catalog
            .first()
            .ok_or_else(|| EngineError::corrupt("a checkpoint wrote no catalog"))?;
        let previous = durable.header;
        let header = Header {
            generation,
            catalog: first.at,
            catalog_lsn: first.lsn,
            next_extent: finished.extents.next_extent,
            open: finished.extents.open_extents()?,
            minor: FORMAT_MINOR,
            ..match stage {
                Stage::Partial => Header {
                    clean: false,
                    staged_lsn: job.lsn,
                    ..previous
                },
                Stage::Whole { clean } => Header {
                    checkpoint_lsn: job.lsn,
                    checkpoint_hlc: job.hlc,
                    wal: WalIdentity {
                        first_segment: job.first_segment,
                        ..previous.wal
                    },
                    clean,
                    staged_lsn: 0,
                    replication: Replication {
                        checkpoint_chain: job.chain,
                        ..previous.replication
                    },
                    ..previous
                },
            }
        };
        self.pages
            .write_header(&header, &self.retained_area(&header))?;
        crash_point::reached(match stage {
            Stage::Partial => "stage-written",
            Stage::Whole { .. } => "header-written",
        });
        self.publish_header(&header);
        crash_point::reached("header-published");
        let tree = Arc::new(Tree::new(
            generation,
            roots,
            Arc::clone(&durable.tree.source),
        ));
        lock(&self.trees).push(Arc::downgrade(&tree));
        let mut quarantine = lock(&self.quarantine);
        for slot in finished.dropped {
            quarantine.insert(slot, generation);
        }
        drop(quarantine);
        let freed: Vec<(ExtentId, Blocks)> = durable
            .extents
            .entries
            .iter()
            .filter_map(|(id, before)| {
                let after = finished.extents.entries.get(id)?;
                let freed = before.used.without(&after.used);
                (!freed.is_empty()).then_some((*id, freed))
            })
            .collect();
        if !freed.is_empty() {
            lock(&self.freed).insert(generation, freed);
        }
        *durable = Durable {
            header,
            extents: finished.extents,
            catalog: finished.catalog,
            tree: Arc::clone(&tree),
        };
        Ok(tree)
    }

    fn own_oldest_tree(&self) -> u64 {
        let mut trees = lock(&self.trees);
        trees.retain(|tree| tree.strong_count() > 0);
        trees
            .iter()
            .filter_map(|tree| tree.upgrade().map(|tree| tree.generation))
            .min()
            .unwrap_or(u64::MAX)
    }

    // ast-grep-ignore
    // The slot names the oldest tree of this process, so no checkpoint in another process reuses a block it reaches.
    pub(super) fn hold_own_trees(&self) {
        if let Some(session) = &self.session {
            let adopted = lock(&self.durable).header.generation;
            let oldest = self.own_oldest_tree();
            if oldest != u64::MAX {
                session.hold_generation(oldest);
            }
            session.record_adoption(adopted);
        }
    }

    fn oldest_tree(&self) -> u64 {
        if lock(&self.retention).expire(self.now()) {
            self.reconsider_retention();
        }
        let own = self.own_oldest_tree();
        match &self.session {
            Some(session) if !self.read_only => own.min(session.oldest_other_generation()),
            _ => own,
        }
    }

    fn reusable_slots(&self, extents: &ExtentTable, oldest: u64) -> BTreeSet<u64> {
        let mut quarantine = lock(&self.quarantine);
        quarantine.retain(|_, dropped| *dropped > oldest);
        extents
            .free_slots()
            .into_iter()
            .filter(|slot| !quarantine.contains_key(slot))
            .collect()
    }

    fn reusable_holes(&self, extents: &ExtentTable, oldest: u64) -> Vec<(ExtentId, Blocks)> {
        let mut freed = lock(&self.freed);
        freed.retain(|generation, _| *generation > oldest);
        let mut held: BTreeMap<ExtentId, Blocks> = BTreeMap::new();
        for (id, blocks) in freed.values().flatten() {
            let all = held.entry(*id).or_default();
            *all = all.with(blocks);
        }
        drop(freed);
        let mut holes: Vec<(u64, ExtentId, Blocks)> = extents
            .entries
            .iter()
            .filter_map(|(id, entry)| {
                let free = entry
                    .free()
                    .without(&held.get(id).copied().unwrap_or_default());
                (!free.is_empty()).then_some((entry.slot, *id, free))
            })
            .collect();
        holes.sort_unstable_by_key(|(slot, _, _)| *slot);
        holes.into_iter().map(|(_, id, free)| (id, free)).collect()
    }

    pub(super) fn can_move_down(&self, durable: &Durable) -> bool {
        let mut extents = self.extents_to_place(&durable.extents);
        let open = extents.open;
        extents.move_down();
        extents.open != open
    }

    fn extents_to_place(&self, extents: &ExtentTable) -> ExtentTable {
        let oldest = self.oldest_tree();
        let mut extents = extents.clone();
        if self.keeping_free_space.load(Ordering::Acquire) {
            extents.reusable = BTreeSet::new();
            extents.holes = Vec::new();
            extents.fresh = Vec::new();
            return extents;
        }
        extents.reusable = self.reusable_slots(&extents, oldest);
        extents.holes = self.reusable_holes(&extents, oldest);
        extents.fresh = Vec::new();
        extents
    }

    fn trim(&self, durable: &mut Durable) -> Result<(), EngineError> {
        if self.keeping_free_space.load(Ordering::Acquire) {
            return Ok(());
        }
        let removable = self.reusable_slots(&durable.extents, self.oldest_tree());
        if let Some((slot, written)) = durable.extents.trim(&removable) {
            self.pages.truncate_after(slot, written)?;
            let top = durable.extents.next_slot;
            lock(&self.quarantine).retain(|slot, _| *slot < top);
        }
        Ok(())
    }

    // ast-grep-ignore
    // A copy writes only the blocks its tree uses, so the rest of the file keeps what older trees wrote: the tail of each extent past what it wrote, which in a reused slot is the older extent's, its holes, and the free slots the file could not be cut at. Those are the blocks a checkpoint may write next, so no held tree reaches one, and the sync makes the cut and the zeros outlast a power loss.
    fn erase_free_blocks(&self, durable: &Durable) -> Result<(), EngineError> {
        if self.keeping_free_space.load(Ordering::Acquire) {
            return Ok(());
        }
        let placeable = self.extents_to_place(&durable.extents);
        let mut free: BTreeMap<u64, Blocks> = placeable
            .reusable
            .iter()
            .map(|slot| (*slot, Blocks::range(0, EXTENT_BLOCKS)))
            .collect();
        let holes: BTreeMap<ExtentId, Blocks> = placeable.holes.into_iter().collect();
        for (id, entry) in &durable.extents.entries {
            let tail = Blocks::range(entry.written, EXTENT_BLOCKS - entry.written);
            let hole = holes.get(id).copied().unwrap_or_default();
            free.insert(entry.slot, tail.with(&hole));
        }
        for (slot, blocks) in free {
            for (start, length) in blocks.ranges() {
                self.pages.erase(slot, start, length)?;
            }
        }
        self.pages.sync()
    }

    // ast-grep-ignore
    // The other processes of a session adopt a new checkpoint from a thread of their own within a poll, and until each has, the slots that checkpoint freed stay out of reuse, so a copy waits for them rather than land only in new space. It stops once each has adopted it or waits for the checkpoint lock this process holds, since a process that still holds an older tree then holds it for a read of its own, and one that waits for the lock adopts nothing before it takes it, which waiting does not end either, and a bounded time lets a stalled process hold up no compaction for long.
    fn wait_for_others_to_adopt(&self) {
        let Some(session) = &self.session else {
            return;
        };
        let generation = lock(&self.durable).tree.generation;
        let mut wait = AdoptionWait::start();
        while session.oldest_other_generation() < generation
            && !session.others_adopted(generation)
            && !wait.is_over()
        {
            self.pause_for_adoption();
            wait.paused();
        }
    }

    // ast-grep-ignore
    // A copy of every table while this process or another holds a tree older than the durable one frees no slot until that tree goes, so it only grows the file when the slots it may reuse cannot hold the live data.
    fn copy_would_only_grow(&self) -> bool {
        let (generation, extents) = {
            let durable = lock(&self.durable);
            (durable.tree.generation, durable.extents.clone())
        };
        if self.oldest_tree() >= generation {
            return false;
        }
        let live = live_blocks(&extents);
        let reusable = self.extents_to_place(&extents).reusable.len() as u64;
        reusable * u64::from(crate::engine::layout::EXTENT_BLOCKS) < live
    }

    // ast-grep-ignore
    // The first copy writes the commits of `frozen`, a job that froze the memtable for this compaction, together with the tree, so they are written once rather than merged into the tree first and copied after. It does so only when it lands above every slot in use, starting far enough up that the live data and those commits fit below it for the second copy; otherwise an ordinary checkpoint writes them first.
    pub(super) fn compact(&self, mut frozen: Option<Job>) -> Result<(), EngineError> {
        let mut copied = 0;
        let mut copy: Option<(Arc<Tree>, BTreeMap<TableId, LongValues>)> = None;
        let mut pass = 0;
        while pass < 2 {
            self.wait_for_others_to_adopt();
            if self.copy_would_only_grow() {
                self.compaction_due.store(true, Ordering::Release);
                break;
            }
            let alone = self.session.as_ref().is_none_or(|session| session.alone());
            let mut durable = lock(&self.durable);
            self.trim(&mut durable)?;
            let above = pass == 0 && alone && self.own_oldest_tree() >= durable.tree.generation;
            if !above && let Some(job) = frozen.take() {
                drop(durable);
                let tree = self.write_checkpoint(&job, false)?;
                self.publish_checkpoint(&job, tree);
                continue;
            }
            copied += 1;
            let generation = durable.header.generation + 1;
            let froze = frozen.is_some();
            let job = frozen.take().unwrap_or_else(|| Job {
                frozen: Arc::new(Memtable::default()),
                lsn: durable.header.checkpoint_lsn,
                hlc: durable.header.checkpoint_hlc,
                chain: durable.header.replication.checkpoint_chain,
                first_segment: durable.header.wal.first_segment,
            });
            let mut extents = self.extents_to_place(&durable.extents);
            if above {
                extents.reusable.clear();
            }
            let mut changes = job.frozen.newest();
            if froze {
                let blocks =
                    live_blocks(&durable.extents) + blocks_of(job.frozen.bytes(), &changes);
                let room = blocks.div_ceil(u64::from(crate::engine::layout::EXTENT_BLOCKS))
                    + crate::engine::header::OPEN_EXTENTS as u64;
                extents.next_slot = extents.next_slot.max(room);
            }
            let mut checkpointer = Checkpointer::new(&self.pages, extents, job.lsn, generation);
            checkpointer.evacuate();
            let old = Arc::clone(&durable.tree);
            let mut known = copy
                .take()
                .filter(|(tree, _)| Arc::ptr_eq(tree, &old))
                .map(|(_, long)| long);
            let mut roots = BTreeMap::new();
            let mut written = BTreeMap::new();
            let tables: BTreeSet<TableId> =
                old.roots.keys().chain(changes.keys()).copied().collect();
            for table in tables {
                let long = known
                    .as_mut()
                    .map(|known| known.remove(&table).unwrap_or_default());
                let table_changes = changes.remove(&table).unwrap_or_default();
                let mut wrote = Vec::new();
                if let Some(root) =
                    checkpointer.rebuild(table, &old, &table_changes, long, &mut wrote)?
                {
                    roots.insert(table, root);
                }
                written.insert(table, wrote);
                crash_point::reached("table-copied");
            }
            let finished = checkpointer.finish(roots.clone(), &[])?;
            let tree = self.install(
                &mut durable,
                roots,
                finished,
                &job,
                Stage::Whole { clean: false },
            )?;
            copy = Some((Arc::clone(&tree), written));
            drop(durable);
            drop(old);
            if froze {
                self.publish_checkpoint(&job, tree);
            } else {
                self.publish_tree(tree);
            }
            crash_point::reached("compacted");
            pass += 1;
        }
        if let Some(job) = frozen {
            let tree = self.write_checkpoint(&job, false)?;
            self.publish_checkpoint(&job, tree);
        }
        if copied > 0 {
            self.wait_for_others_to_adopt();
        }
        let mut durable = lock(&self.durable);
        self.trim(&mut durable)?;
        self.erase_free_blocks(&durable)?;
        drop(durable);
        if copied == 2 {
            self.compacted_bytes
                .store(self.pages.file_bytes()?, Ordering::Relaxed);
        }
        Ok(())
    }
}
