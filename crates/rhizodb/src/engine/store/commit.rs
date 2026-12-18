use std::io;
use std::sync::Arc;
use std::sync::MutexGuard;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;

use crate::engine::block_file::FileSystem;
use crate::engine::crash_point;
use crate::engine::error::EngineError;
use crate::engine::layout::TableId;
use crate::engine::memtable::Bytes;
use crate::engine::memtable::Slot;
use crate::engine::session::Tail;
use crate::engine::staged::Staged;
use crate::engine::staged::StagedOp;
use crate::engine::wal::Wal;
use crate::engine::wal_format::chain_after;
use crate::engine::wal_format::term_batch_record;

use super::Engine;
use super::Task;
use super::Writer;
use super::Writing;
use super::hybrid_clock_after;
use super::lock;
use super::replica;

impl<F: FileSystem + 'static> Engine<F> {
    // ast-grep-ignore
    // In a session it waits for the write lock and catches up, so a write begins on the newest commit of every process.
    pub(super) fn lock_writer(&self) -> Result<Writing<'_, F>, EngineError> {
        let shared = &*self.shared;
        if lock(&shared.opening).is_some() {
            return Err(io::Error::other(
                "the database is still being opened, so it takes no write yet",
            )
            .into());
        }
        let mut writing = Writing {
            writer: lock(&shared.writer),
            session: None,
            thread: Some(&shared.writing_thread),
        };
        *lock(&shared.writing_thread) = Some(thread::current().id());
        if let Some(session) = shared.session.as_ref().filter(|_| !shared.read_only) {
            session.lock_write()?;
            writing.session = Some(session);
            shared.catch_up_writer(&mut writing.writer)?;
        }
        Ok(writing)
    }

    // ast-grep-ignore
    // As lock_writer, but `None` while another process writes, for a demotion that polls until its deadline.
    pub(super) fn try_lock_session_writer<'a>(
        &'a self,
        writer: MutexGuard<'a, Writer<F>>,
    ) -> Result<Option<Writing<'a, F>>, EngineError> {
        let shared = &*self.shared;
        let mut writing = Writing {
            writer,
            session: None,
            thread: Some(&shared.writing_thread),
        };
        *lock(&shared.writing_thread) = Some(thread::current().id());
        if let Some(session) = shared.session.as_ref().filter(|_| !shared.read_only) {
            if !session.try_lock_write()? {
                return Ok(None);
            }
            writing.session = Some(session);
            shared.catch_up_writer(&mut writing.writer)?;
        }
        Ok(Some(writing))
    }

    pub(super) fn commit(
        &self,
        writer: &mut Writer<F>,
        staged: Staged,
    ) -> Result<u64, EngineError> {
        let shared = &*self.shared;
        if shared.is_poisoned() {
            return Err(shared.refusal());
        }
        if !shared.accepts_writes() {
            return Err(replica::not_writer());
        }
        if staged.ops.is_empty() {
            return Ok(lock(&shared.published).view.snapshot);
        }
        self.drop_segments_aside(writer);
        let lsn = writer.last_lsn + 1;
        let hlc = hybrid_clock_after(writer.last_hlc);
        let record = term_batch_record(
            lsn,
            writer.term,
            hlc,
            u128::from(lsn),
            writer.chain,
            staged.ops.iter().map(StagedOp::borrowed),
            shared.options.record_limit,
        )?;
        self.append(writer, record, lsn, hlc)?;
        crash_point::reached("commit-durable");
        self.publish(writer, lsn, staged);
        Ok(lsn)
    }

    pub(super) fn append(
        &self,
        writer: &mut Writer<F>,
        record: Vec<u8>,
        lsn: u64,
        hlc: u64,
    ) -> Result<(), EngineError> {
        let chain = chain_after(writer.chain, &record);
        let wal = writer.wal.as_mut().ok_or(EngineError::Poisoned)?;
        if let Err(error) = wal.append(record, hlc) {
            self.shared.poison_with(&error);
            return Err(error);
        }
        writer.chain = chain;
        writer.last_lsn = lsn;
        writer.last_hlc = writer.last_hlc.max(hlc);
        Ok(())
    }

    // ast-grep-ignore
    // The follow cursor keeps this process's own readers from replaying the record from the log.
    pub(super) fn publish(&self, writer: &mut Writer<F>, lsn: u64, staged: Staged) {
        let shared = &*self.shared;
        let following = shared.session.as_ref().map(|session| {
            let cursor = lock(&shared.follow);
            if let Some(Ok((segment, end_block, next_lsn))) = writer.wal.as_ref().map(Wal::tail) {
                session.publish_tail(Tail {
                    segment,
                    end_block,
                    next_lsn,
                    chain: writer.chain,
                    hlc: writer.last_hlc,
                });
                crash_point::reached("tail-published");
            }
            cursor
        });
        let (layers, horizon) = {
            let published = lock(&shared.published);
            let snapshot = published.view.snapshot;
            let oldest = published.readers.keys().next().copied().unwrap_or(snapshot);
            (Arc::clone(&published.view.layers), oldest.min(snapshot))
        };
        let graves = if shared.session.is_none() {
            staged.graves(&layers)
        } else {
            Vec::new()
        };
        let changes: Vec<(TableId, Bytes, Slot)> = staged.into_changes().collect();
        layers.active.apply(lsn, changes, horizon);
        layers.active.bury(lsn, graves);
        {
            let mut published = lock(&shared.published);
            published.view.snapshot = lsn;
            published.chain = writer.chain;
        }
        drop(following);
        let (wal_bytes, wal_size) = writer.wal.as_ref().map_or((0, 0), |wal| {
            (
                wal.size(),
                wal.size_from(shared.needed.load(Ordering::Relaxed)),
            )
        });
        shared.wal_bytes.store(wal_bytes, Ordering::Relaxed);
        let memtable = layers.active.bytes();
        drop(layers);
        if memtable > shared.options.memtable_limit || wal_size > shared.options.wal_limit {
            let started = self.start_checkpoint(writer);
            if memtable > shared.options.memtable_limit.saturating_mul(2) {
                if !started && shared.session.is_some() {
                    shared.wait_for_another_checkpoint();
                }
                shared.wait_for_checkpoint();
            }
        }
    }

    pub(super) fn drop_segments_aside(&self, writer: &mut Writer<F>) {
        let Some(sequence) = self.shared.take_droppable() else {
            return;
        };
        let Some(wal) = writer.wal.as_mut() else {
            return;
        };
        let detached = wal.detach_before(self.shared.releasable_from(wal, sequence));
        self.shared.wal_bytes.store(wal.size(), Ordering::Relaxed);
        self.shared
            .log_first
            .store(wal.first_sequence(), Ordering::Relaxed);
        if detached.is_empty() {
            return;
        }
        let unsent = match &self.jobs {
            Some(jobs) => match jobs.send(Task::Remove(detached)) {
                Ok(()) => None,
                Err(mpsc::SendError(Task::Remove(detached))) => Some(detached),
                Err(mpsc::SendError(Task::Checkpoint(_))) => None,
            },
            None => Some(detached),
        };
        if let Some(detached) = unsent {
            detached.remove();
        }
    }
}
