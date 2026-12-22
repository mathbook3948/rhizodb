use std::io;
use std::sync::Arc;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::error::EngineError;
use super::header::FORMAT_MINOR;
use super::header::Header;
use super::layout::WAL_BLOCK;
use super::wal_format::NotRecord;
use super::wal_format::RECORD_LIMIT;
use super::wal_format::RECORD_UNIT;
use super::wal_format::Record;
use super::wal_format::SegmentHeader;
use super::wal_format::decode_record;
use super::wal_format::padded;
use super::wal_format::seal_record;

/// Which log the segments of one database file belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LogIdentity {
    pub(crate) database_id: u128,
    pub(crate) shard_id: u64,
    pub(crate) salt: u64,
}

const HEADER_BLOCKS: u64 = (RECORD_UNIT / WAL_BLOCK) as u64;

const PREALLOCATED: u64 = (1 << 20) / WAL_BLOCK as u64;

fn wal_block() -> Result<BlockSize, EngineError> {
    BlockSize::new(WAL_BLOCK).ok_or(EngineError::TooLarge)
}

/// The name of segment `sequence` of the log of database file `base`.
pub(crate) fn segment_name(base: &str, sequence: u64) -> String {
    format!("{base}-wal-{sequence:016x}")
}

/// The sequence number of a file named as a segment of `base`'s log, or `None` for any other.
pub(crate) fn segment_sequence(base: &str, name: &str) -> Option<u64> {
    let digits = name.strip_prefix(base)?.strip_prefix("-wal-")?;
    if digits.len() != 16 || !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

/// The sequence numbers of every segment file of `base`'s log, ascending.
pub(crate) fn segment_files<F: FileSystem>(fs: &F, base: &str) -> io::Result<Vec<u64>> {
    let mut sequences: Vec<u64> = fs
        .names()?
        .iter()
        .filter_map(|name| segment_sequence(base, name))
        .collect();
    sequences.sort_unstable();
    Ok(sequences)
}

/// A segment of the log: its number, the LSN of its first record, and its length.
#[derive(Debug)]
pub(crate) struct Segment {
    sequence: u64,
    first_lsn: u64,
    blocks: u64,
    allocated: u64,
}

impl Segment {
    pub(crate) fn sequence(&self) -> u64 {
        self.sequence
    }
}

/// The segments from `from` up to, but not including, `until` that the log kept for peers
/// before the segments recovery needs, which start at LSN `next_lsn`, oldest first. Their records
/// are not replayed, so they are only checked to form a chain of this database's segments, and
/// a segment that is missing or damaged is removed with every segment before it, which only
/// shortens the log peers can read. Segments before `from` are removed.
pub(crate) fn retained_segments<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    from: u64,
    until: u64,
    next_lsn: u64,
) -> Result<Vec<Segment>, EngineError> {
    let (kept, unchained) = chained_segments(fs, base, identity, from..until, next_lsn)?;
    remove_segments(fs, base, &unchained)?;
    Ok(kept)
}

fn chained_segments<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    range: std::ops::Range<u64>,
    mut next_lsn: u64,
) -> Result<(Vec<Segment>, Vec<u64>), EngineError> {
    let sequences: Vec<u64> = segment_files(fs, base)?
        .into_iter()
        .filter(|sequence| *sequence < range.end)
        .collect();
    let mut kept = Vec::new();
    let mut unchained = Vec::new();
    let mut expected = range.end;
    for sequence in sequences.into_iter().rev() {
        let chained = unchained.is_empty() && sequence >= range.start && sequence + 1 == expected;
        match chained
            .then(|| retained_segment(fs, base, identity, sequence, next_lsn))
            .flatten()
        {
            Some(segment) => {
                next_lsn = segment.first_lsn;
                expected = sequence;
                kept.push(segment);
            }
            None => unchained.push(sequence),
        }
    }
    kept.reverse();
    Ok((kept, unchained))
}

fn remove_segments<F: FileSystem>(
    fs: &F,
    base: &str,
    sequences: &[u64],
) -> Result<(), EngineError> {
    for sequence in sequences {
        fs.remove(&segment_name(base, *sequence))?;
    }
    if !sequences.is_empty() {
        fs.sync_names()?;
    }
    Ok(())
}

fn retained_segment<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    sequence: u64,
    next_lsn: u64,
) -> Option<Segment> {
    let file = fs
        .open(&segment_name(base, sequence), wal_block().ok()?)
        .ok()?;
    let blocks = file.block_count().ok()?;
    let mut first = vec![0; WAL_BLOCK];
    file.read(0, &mut first).ok()?;
    let header = SegmentHeader::decode(&first).ok()?;
    let belongs = header.database_id == identity.database_id
        && header.shard_id == identity.shard_id
        && header.sequence == sequence
        && header.first_lsn <= next_lsn
        && blocks > 0;
    belongs.then_some(Segment {
        sequence,
        first_lsn: header.first_lsn,
        blocks,
        allocated: blocks,
    })
}

/// The write-ahead log of one database: segments of whole sector blocks, each record starting a
/// 4 KiB unit of its own, so an append never rewrites a unit that holds synced data.
/// Log segments no durable header needs, which the log no longer lists.
#[derive(Debug)]
pub(crate) struct Detached<F: FileSystem> {
    fs: Arc<F>,
    names: Vec<String>,
}

impl<F: FileSystem> Detached<F> {
    pub(crate) fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Removes the segments' files, leaving any it fails to remove for the next open to remove.
    pub(crate) fn remove(self) {
        for name in &self.names {
            let _ = self.fs.remove(name);
        }
        if !self.names.is_empty() {
            super::crash_point::reached("segments-removed");
        }
    }
}

/// What a read of the log that repairs nothing left for [`Wal::repair`]: past the log's last
/// record an unfinished last segment, or the blocks of the active segment after its last record,
/// and before the log the segments kept for peers that no longer chain to it.
#[derive(Debug, Default)]
pub(crate) struct TornTail {
    unfinished: Option<u64>,
    used: Option<u64>,
    unchained: Vec<u64>,
}

#[derive(Debug)]
pub(crate) struct Wal<F: FileSystem> {
    fs: Arc<F>,
    base: String,
    identity: LogIdentity,
    segment_target: u64,
    segments_oldest_first: Vec<Segment>,
    active: F::File,
    active_header: SegmentHeader,
    next_lsn: u64,
    shared: bool,
}

impl<F: FileSystem> Wal<F> {
    /// Marks this log as the session's, which other writers append to as well, so a segment
    /// past its end is one a writer that died started and never published.
    pub(crate) fn share(&mut self) {
        self.shared = true;
    }

    /// Starts a new log whose first segment is `sequence` and whose first record will be
    /// `next_lsn`. The segment is durable, name included, when this returns.
    #[expect(
        clippy::too_many_arguments,
        reason = "a log's identity, start, and the segments kept before it are all set at once"
    )]
    pub(crate) fn create(
        fs: Arc<F>,
        base: &str,
        identity: LogIdentity,
        sequence: u64,
        next_lsn: u64,
        hlc: u64,
        segment_target: u64,
        retained: Vec<Segment>,
    ) -> Result<Self, EngineError> {
        let (active, active_header) = new_segment(&*fs, base, identity, sequence, next_lsn, hlc)?;
        let mut segments = retained;
        segments.push(Segment {
            sequence,
            first_lsn: next_lsn,
            blocks: HEADER_BLOCKS,
            allocated: HEADER_BLOCKS,
        });
        Ok(Self {
            fs,
            base: base.to_owned(),
            identity,
            segment_target,
            segments_oldest_first: segments,
            active,
            active_header,
            next_lsn,
            shared: false,
        })
    }

    /// Opens the log `header` names after a crash and calls `replay` with every record after
    /// the checkpoint, in LSN order. A torn tail of the last segment is cut off, an unfinished
    /// last segment is removed, and any other damage fails as corruption. Segments from
    /// `retain_from` up to the first one `header` names are kept for peers, and the caller
    /// removes the segments before both.
    pub(crate) fn recover(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        retain_from: u64,
        segment_target: u64,
        replay: impl FnMut(Record) -> Result<(), EngineError>,
    ) -> Result<Self, EngineError> {
        Self::read_log(fs, base, header, retain_from, segment_target, true, replay)
            .map(|(wal, _)| wal)
    }

    /// Reads the log as [`Wal::recover`] does, but changes no file, and returns what the
    /// recovery would cut off its end and which segments kept for peers it would remove, which
    /// [`Wal::repair`] does later.
    pub(crate) fn recover_later(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        retain_from: u64,
        segment_target: u64,
        replay: impl FnMut(Record) -> Result<(), EngineError>,
    ) -> Result<(Self, TornTail), EngineError> {
        Self::read_log(fs, base, header, retain_from, segment_target, false, replay)
    }

    /// Cuts off what [`Wal::recover_later`] found past the log's last record: an unfinished
    /// last segment, or the blocks of the active segment after its last record. It also removes
    /// the segments kept for peers that it found no longer chain to the log.
    pub(crate) fn repair(&mut self, torn: TornTail) -> Result<(), EngineError> {
        remove_segments(&*self.fs, &self.base, &torn.unchained)?;
        if let Some(sequence) = torn.unfinished {
            self.fs.remove(&segment_name(&self.base, sequence))?;
            self.fs.sync_names()?;
        }
        if let Some(used) = torn.used {
            self.active.set_block_count(used)?;
            self.active.sync()?;
            if let Some(last) = self.segments_oldest_first.last_mut() {
                last.allocated = used;
            }
        }
        Ok(())
    }

    /// Reads the log `header` names after a crash and calls `replay` with every record after
    /// the checkpoint, as [`Wal::recover`] does, failing on the same damage, but changes no
    /// file: a torn tail and an unfinished last segment stay on disk, and no segment is removed.
    pub(crate) fn replay(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        segment_target: u64,
        replay: impl FnMut(Record) -> Result<(), EngineError>,
    ) -> Result<Self, EngineError> {
        Self::read_log(fs, base, header, 0, segment_target, false, replay).map(|(wal, _)| wal)
    }

    /// Syncs every segment of the log, which writes nothing to them.
    pub(crate) fn sync_segments(&self) -> Result<(), EngineError> {
        for segment in &self.segments_oldest_first {
            let name = segment_name(&self.base, segment.sequence);
            self.fs.open(&name, wal_block()?)?.sync()?;
        }
        Ok(())
    }

    /// Reads the log `header` names after a crash as [`Wal::replay`] does, and returns the
    /// highest term of the records after the checkpoint.
    pub(crate) fn newest_term_after_checkpoint(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        segment_target: u64,
    ) -> Result<u64, EngineError> {
        let mut newest = 0;
        Self::replay(fs, base, header, segment_target, |record| {
            newest = newest.max(record.term);
            Ok(())
        })?;
        Ok(newest)
    }

    fn read_log(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        retain_from: u64,
        segment_target: u64,
        repair: bool,
        mut replay: impl FnMut(Record) -> Result<(), EngineError>,
    ) -> Result<(Self, TornTail), EngineError> {
        let mut torn = TornTail::default();
        let identity = LogIdentity {
            database_id: header.database_id,
            shard_id: header.shard_id,
            salt: header.wal.salt,
        };
        let mut sequences = segment_files(&*fs, base)?;
        let kept_from = match retain_from {
            0 => header.wal.first_segment,
            from => from.min(header.wal.first_segment),
        };
        sequences.retain(|seq| *seq >= header.wal.first_segment);
        if sequences.first() != Some(&header.wal.first_segment) {
            return Err(EngineError::WalMissing);
        }
        for (expected, found) in (header.wal.first_segment..).zip(&sequences) {
            if expected != *found {
                return Err(EngineError::corrupt(format!(
                    "log segment {expected} is missing before segment {found}"
                )));
            }
        }
        let after = header.checkpoint_lsn + 1;
        let mut expected_lsn = None;
        let mut segments = Vec::new();
        let mut active = None;
        let count = sequences.len();
        for (index, sequence) in sequences.iter().copied().enumerate() {
            let last = index + 1 == count;
            let bound = sequences
                .get(index + 1)
                .and_then(|next| next_first_lsn(&*fs, base, *next));
            let name = segment_name(base, sequence);
            let file = fs.open(&name, wal_block()?)?;
            let blocks = file.block_count()?;
            let longest =
                segment_target.max((RECORD_UNIT + padded(RECORD_LIMIT, RECORD_UNIT)) as u64);
            if blocks.saturating_mul(WAL_BLOCK as u64) > longest {
                return Err(EngineError::corrupt(format!(
                    "log segment {sequence} is longer than any segment the log writes"
                )));
            }
            let mut bytes =
                vec![0; usize::try_from(blocks).map_err(|_| EngineError::TooLarge)? * WAL_BLOCK];
            file.read(0, &mut bytes)?;
            let segment_header = match bytes.get(..WAL_BLOCK).map(SegmentHeader::decode) {
                Some(Ok(decoded)) => decoded,
                Some(Err(error @ EngineError::Unsupported(_))) => return Err(error),
                _ if last && index > 0 => {
                    let seed = SegmentHeader {
                        sequence,
                        salt: identity.salt,
                        ..SegmentHeader::default()
                    }
                    .record_seed();
                    let next = expected_lsn.unwrap_or(after);
                    if sealed_record_after(seed, &bytes, WAL_BLOCK, WAL_BLOCK, next).is_some() {
                        return Err(EngineError::corrupt(format!(
                            "the header of log segment {sequence} is damaged, but synced records follow it"
                        )));
                    }
                    drop(file);
                    if repair {
                        fs.remove(&name)?;
                        fs.sync_names()?;
                    } else {
                        torn.unfinished = Some(sequence);
                    }
                    break;
                }
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(EngineError::corrupt(format!(
                        "log segment {sequence} is empty"
                    )));
                }
            };
            check_segment(&segment_header, identity, sequence)?;
            match expected_lsn {
                None if segment_header.first_lsn > after => {
                    return Err(EngineError::corrupt(format!(
                        "log segment {sequence} starts at LSN {} after the checkpoint at {}",
                        segment_header.first_lsn, header.checkpoint_lsn
                    )));
                }
                Some(expected) if segment_header.first_lsn != expected => {
                    return Err(EngineError::corrupt(format!(
                        "log segment {sequence} starts at LSN {} where {expected} was next",
                        segment_header.first_lsn
                    )));
                }
                _ => {}
            }
            let seed = segment_header.record_seed();
            let unit = segment_header.unit();
            let mut lsn = segment_header.first_lsn;
            let mut at = unit;
            loop {
                if bound.is_some_and(|bound| lsn >= bound) {
                    break;
                }
                let rest = bytes.get(at..).unwrap_or_default();
                match decode_record(seed, rest) {
                    Ok((record, length)) if record.lsn == lsn => {
                        if lsn >= after {
                            replay(record)?;
                        }
                        lsn += 1;
                        at += padded(length, unit);
                    }
                    Ok((record, _)) => {
                        return Err(EngineError::corrupt(format!(
                            "log segment {sequence} holds LSN {} where {lsn} was next",
                            record.lsn
                        )));
                    }
                    Err(NotRecord::Refused(error)) => return Err(error),
                    Err(NotRecord::End | NotRecord::Invalid(_)) if last => {
                        if let Some(later) =
                            sealed_record_after(seed, &bytes, at + unit, unit, lsn + 1)
                        {
                            return Err(EngineError::corrupt(format!(
                                "log segment {sequence} is damaged at LSN {lsn}, before a synced \
                                 record at byte {later}"
                            )));
                        }
                        break;
                    }
                    Err(NotRecord::End) => break,
                    Err(NotRecord::Invalid(reason)) => {
                        return Err(EngineError::corrupt(format!(
                            "log segment {sequence} is damaged before its end: {reason}"
                        )));
                    }
                }
            }
            let used = (at / WAL_BLOCK) as u64;
            let mut allocated = blocks;
            if last && used != blocks {
                if repair {
                    file.set_block_count(used)?;
                    file.sync()?;
                    allocated = used;
                } else {
                    torn.used = Some(used);
                }
            }
            expected_lsn = Some(lsn);
            segments.push(Segment {
                sequence,
                first_lsn: segment_header.first_lsn,
                blocks: used,
                allocated,
            });
            active = Some((file, segment_header));
        }
        let next_lsn = expected_lsn.unwrap_or(after);
        if next_lsn < after {
            return Err(EngineError::corrupt(format!(
                "the log ends at LSN {} before the checkpoint at {}",
                next_lsn - 1,
                header.checkpoint_lsn
            )));
        }
        let Some((active, active_header)) = active else {
            return Err(EngineError::WalMissing);
        };
        if kept_from < header.wal.first_segment {
            let start = segments.first().map_or(after, |segment| segment.first_lsn);
            let kept = kept_from..header.wal.first_segment;
            let (mut retained, unchained) = chained_segments(&*fs, base, identity, kept, start)?;
            if repair {
                remove_segments(&*fs, base, &unchained)?;
            } else {
                torn.unchained = unchained;
            }
            retained.append(&mut segments);
            segments = retained;
        }
        let wal = Self {
            fs,
            base: base.to_owned(),
            identity,
            segment_target,
            segments_oldest_first: segments,
            active,
            active_header,
            next_lsn,
            shared: false,
        };
        Ok((wal, torn))
    }

    /// Opens the log of a session's writer that joins after another writer appended to it, at
    /// the end `tail` names, and removes any segment past that end, which a writer that died
    /// started and never published. It lists the segments from the first one `header` needs,
    /// checked as the log's own, and before them every segment of this database the log keeps
    /// for peers and pins, which may belong to an older log, and skips any that another
    /// process removes meanwhile.
    pub(crate) fn join(
        fs: Arc<F>,
        base: &str,
        header: &Header,
        tail: (u64, u64, u64),
        segment_target: u64,
    ) -> Result<Self, EngineError> {
        let identity = LogIdentity {
            database_id: header.database_id,
            shard_id: header.shard_id,
            salt: header.wal.salt,
        };
        let (segment, _, _) = tail;
        let first = header.wal.first_segment.min(segment);
        let (active, active_header, last) = open_segment(&*fs, base, identity, segment)?;
        let mut wal = Self {
            fs,
            base: base.to_owned(),
            identity,
            segment_target,
            segments_oldest_first: Vec::new(),
            active,
            active_header,
            next_lsn: 0,
            shared: true,
        };
        for sequence in first..segment {
            match open_segment(&*wal.fs, base, identity, sequence) {
                Ok((_, _, found)) => wal.segments_oldest_first.push(found),
                Err(EngineError::Io(error)) if gone(&error) => {
                    wal.segments_oldest_first.clear();
                }
                Err(error) => return Err(error),
            }
        }
        wal.segments_oldest_first.push(last);
        let oldest = segment_files(&*wal.fs, base)?
            .into_iter()
            .filter(|sequence| *sequence < first)
            .collect::<Vec<_>>();
        let mut kept = Vec::new();
        for sequence in oldest {
            match kept_segment(&*wal.fs, base, identity, sequence) {
                Some(found) => kept.push(found),
                None => kept.clear(),
            }
        }
        kept.append(&mut wal.segments_oldest_first);
        wal.segments_oldest_first = kept;
        wal.settle(tail)?;
        Ok(wal)
    }

    /// The segment records are appended to, the block after its last record, and the LSN the
    /// next record must carry, which a session publishes as its log's tail.
    pub(crate) fn tail(&self) -> Result<(u64, u64, u64), EngineError> {
        let active = self.active_segment()?;
        Ok((active.sequence, active.blocks, self.next_lsn))
    }

    /// Moves this log to the end `tail` that another writer of the session published, opening
    /// the segments it started, and removes any segment past that end, which a writer that died
    /// started and never published. It removes the segment after the tail even when this log
    /// already ends there, since a writer that took the tail over may have died once it started
    /// that segment and before it published a record. Either way it clears a record a writer
    /// that died left past the end, as [`Wal::clear_past_end`] says.
    pub(crate) fn follow(&mut self, tail: (u64, u64, u64)) -> Result<(), EngineError> {
        let (segment, _, _) = tail;
        if self.tail()? == tail {
            let after = segment_name(&self.base, segment + 1);
            match self.fs.remove(&after) {
                Ok(()) => self.fs.sync_names()?,
                Err(error) if gone(&error) => {}
                Err(error) => return Err(error.into()),
            }
            return self.clear_past_end();
        }
        let last = self.last_sequence();
        if segment < last {
            return Err(EngineError::corrupt(format!(
                "the session's log ends in segment {segment} before segment {last} that this \
                 process appended to"
            )));
        }
        if segment > last {
            self.segments_oldest_first.pop();
            for sequence in last..segment {
                match open_segment(&*self.fs, &self.base, self.identity, sequence) {
                    Ok((_, _, found)) => self.segments_oldest_first.push(found),
                    Err(EngineError::Io(error)) if gone(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            let (active, header, found) =
                open_segment(&*self.fs, &self.base, self.identity, segment)?;
            self.active = active;
            self.active_header = header;
            self.segments_oldest_first.push(found);
        }
        self.settle(tail)?;
        self.clear_past_end()
    }

    // ast-grep-ignore
    // Zeroes and syncs the block after the end of the active segment when a writer that died left a record there, made durable and never published, so no reader of that segment and no later recovery reads it, even when this writer's next record goes to a new segment and never writes over it.
    fn clear_past_end(&self) -> Result<(), EngineError> {
        let end = self.active_segment()?.blocks;
        if end >= self.active.block_count()? {
            return Ok(());
        }
        let mut block = vec![0; WAL_BLOCK];
        self.active.read(end, &mut block)?;
        if block.iter().all(|byte| *byte == 0) {
            return Ok(());
        }
        block.fill(0);
        self.active.write(end, &block)?;
        self.active.sync()?;
        Ok(())
    }

    fn settle(
        &mut self,
        (segment, end_block, next_lsn): (u64, u64, u64),
    ) -> Result<(), EngineError> {
        let allocated = self.active.block_count()?;
        let active = self.active_segment_mut()?;
        if end_block < HEADER_BLOCKS || end_block > allocated {
            return Err(EngineError::corrupt(format!(
                "the session's log ends at block {end_block} of segment {segment}, which holds \
                 {allocated}"
            )));
        }
        active.blocks = end_block;
        active.allocated = allocated;
        self.next_lsn = next_lsn;
        let mut removed = false;
        for later in segment_files(&*self.fs, &self.base)?
            .into_iter()
            .filter(|later| *later > segment)
        {
            ignore_missing(self.fs.remove(&segment_name(&self.base, later)))?;
            removed = true;
        }
        if removed {
            self.fs.sync_names()?;
        }
        Ok(())
    }

    /// Forgets the segments before `sequence` that another process of the session removed.
    pub(crate) fn forget_removed_before(&mut self, sequence: u64) -> Result<(), EngineError> {
        let last = self.last_sequence();
        let present = segment_files(&*self.fs, &self.base)?;
        self.segments_oldest_first.retain(|segment| {
            segment.sequence >= sequence.min(last)
                || present.binary_search(&segment.sequence).is_ok()
        });
        Ok(())
    }

    #[cfg(test)]
    /// The LSN the next record must carry.
    pub(crate) fn next_lsn(&self) -> u64 {
        self.next_lsn
    }

    /// The bytes of every segment on disk.
    pub(crate) fn size(&self) -> u64 {
        self.segments_oldest_first
            .iter()
            .map(|segment| segment.allocated * WAL_BLOCK as u64)
            .sum()
    }

    /// The bytes of the segments from `sequence` on.
    pub(crate) fn size_from(&self, sequence: u64) -> u64 {
        self.size_between(sequence, u64::MAX)
    }

    /// The bytes of the segments from `first` up to, but not including, `end`.
    pub(crate) fn size_between(&self, first: u64, end: u64) -> u64 {
        self.segments_oldest_first
            .iter()
            .filter(|segment| (first..end).contains(&segment.sequence))
            .map(|segment| segment.allocated * WAL_BLOCK as u64)
            .sum()
    }

    /// The LSN of the oldest record the log still holds, or of the next record when it holds
    /// none.
    pub(crate) fn first_lsn(&self) -> u64 {
        self.segments_oldest_first
            .first()
            .map_or(self.next_lsn, |segment| segment.first_lsn)
    }

    /// Appends `record`, whose prefix and body are in place, seals it for the segment it lands
    /// in, and returns once it is durable. A record that would push a segment holding records
    /// past the target size starts a new segment.
    pub(crate) fn append(&mut self, mut record: Vec<u8>, hlc: u64) -> Result<(), EngineError> {
        let lsn = record
            .get(12..20)
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
            .map(u64::from_le_bytes);
        if lsn != Some(self.next_lsn) {
            return Err(EngineError::corrupt(format!(
                "a record for LSN {lsn:?} was appended where {} is next",
                self.next_lsn
            )));
        }
        let length = padded(record.len(), self.active_header.unit()) as u64;
        let active = self.active_segment()?;
        let used = active.blocks * WAL_BLOCK as u64;
        if used > self.active_header.unit() as u64 && used + length > self.segment_target {
            self.roll_over(hlc)?;
        }
        seal_record(self.active_header.record_seed(), &mut record)?;
        record.resize(padded(record.len(), self.active_header.unit()), 0);
        let segment = self.active_segment()?;
        let at = segment.blocks;
        let end = at + (record.len() / WAL_BLOCK) as u64;
        let mut allocated = segment.allocated;
        self.active.write(at, &record)?;
        if end > allocated {
            let target = self.segment_target / WAL_BLOCK as u64;
            allocated = (allocated + PREALLOCATED).min(target).max(end);
            let zeros = usize::try_from(allocated - end).map_err(|_| EngineError::TooLarge)?;
            if zeros > 0 {
                self.active.write(end, &vec![0; zeros * WAL_BLOCK])?;
            }
        }
        self.active.sync()?;
        let segment = self.active_segment_mut()?;
        segment.blocks = end;
        segment.allocated = allocated;
        self.next_lsn += 1;
        Ok(())
    }

    fn active_segment(&self) -> Result<&Segment, EngineError> {
        self.segments_oldest_first
            .last()
            .ok_or_else(|| EngineError::corrupt("the log has no segment"))
    }

    fn active_segment_mut(&mut self) -> Result<&mut Segment, EngineError> {
        self.segments_oldest_first
            .last_mut()
            .ok_or_else(|| EngineError::corrupt("the log has no segment"))
    }

    // ast-grep-ignore
    // Starts the next segment, first removing any file at its name: one a writer of the session that died started, or on a volume that ignores letter case a segment of a damaged stray set under another letter case of the name, which no open has judged yet when the file was installed at a name that held none.
    fn roll_over(&mut self, hlc: u64) -> Result<(), EngineError> {
        let sequence = self.active_segment()?.sequence + 1;
        let next = segment_name(&self.base, sequence);
        if self.shared {
            ignore_missing(self.fs.remove(&next))?;
        } else {
            match self.fs.holds_bytes(&next) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => self.fs.remove(&next)?,
            }
        }
        let (file, header) = new_segment(
            &*self.fs,
            &self.base,
            self.identity,
            sequence,
            self.next_lsn,
            hlc,
        )?;
        self.active = file;
        self.active_header = header;
        self.segments_oldest_first.push(Segment {
            sequence,
            first_lsn: self.next_lsn,
            blocks: HEADER_BLOCKS,
            allocated: HEADER_BLOCKS,
        });
        super::crash_point::reached("segment-started");
        Ok(())
    }

    /// Starts the next segment when the active one holds a record, so that once a checkpoint
    /// holds every record no segment that holds one is needed, and returns whether it started
    /// one.
    pub(crate) fn start_empty_segment(&mut self, hlc: u64) -> Result<bool, EngineError> {
        let used = self.active_segment()?.blocks * WAL_BLOCK as u64;
        if used <= self.active_header.unit() as u64 {
            return Ok(false);
        }
        self.roll_over(hlc)?;
        Ok(true)
    }

    /// The first segment a recovery from a checkpoint at `checkpoint_lsn` needs: the one that
    /// holds, or will hold, the next LSN.
    pub(crate) fn first_needed(&self, checkpoint_lsn: u64) -> u64 {
        self.segments_oldest_first
            .iter()
            .rev()
            .find(|segment| segment.first_lsn <= checkpoint_lsn.saturating_add(1))
            .or(self.segments_oldest_first.first())
            .map_or(0, |segment| segment.sequence)
    }

    /// Removes the segments before `sequence`, once a durable header no longer needs them.
    pub(crate) fn drop_before(&mut self, sequence: u64) {
        self.detach_before(sequence).remove();
    }

    /// Forgets the segments before `sequence`, once a durable header no longer needs them, and
    /// returns them for the caller to remove where removing them delays no commit.
    pub(crate) fn detach_before(&mut self, sequence: u64) -> Detached<F> {
        let mut names = Vec::new();
        while self.segments_oldest_first.len() > 1
            && self.segments_oldest_first[0].sequence < sequence
        {
            let segment = self.segments_oldest_first.remove(0);
            names.push(segment_name(&self.base, segment.sequence));
        }
        Detached {
            fs: Arc::clone(&self.fs),
            names,
        }
    }

    /// Removes every segment before `keep`, after a clean close made them unneeded, and keeps the
    /// rest for peers.
    pub(crate) fn close_keeping(self, keep: u64) -> Result<(), EngineError> {
        let Self {
            fs,
            base,
            segments_oldest_first: segments,
            active,
            ..
        } = self;
        drop(active);
        for segment in segments.iter().filter(|segment| segment.sequence < keep) {
            fs.remove(&segment_name(&base, segment.sequence))?;
        }
        fs.sync_names()?;
        Ok(())
    }

    /// The number of the oldest segment the log holds.
    pub(crate) fn first_sequence(&self) -> u64 {
        self.segments_oldest_first
            .first()
            .map_or(0, |segment| segment.sequence)
    }

    /// The number of the segment records are appended to.
    pub(crate) fn last_sequence(&self) -> u64 {
        self.segments_oldest_first
            .last()
            .map_or(0, |segment| segment.sequence)
    }
}

// ast-grep-ignore
// The first LSN of segment `sequence` when its header reads whole, so a recovery reads no record of the segment before it at or past that LSN, which only a writer of a session that died after it made the record durable and before it published it leaves behind.
fn next_first_lsn<F: FileSystem>(fs: &F, base: &str, sequence: u64) -> Option<u64> {
    let file = fs
        .open(&segment_name(base, sequence), wal_block().ok()?)
        .ok()?;
    let mut first = vec![0; WAL_BLOCK];
    file.read(0, &mut first).ok()?;
    SegmentHeader::decode(&first)
        .ok()
        .map(|header| header.first_lsn)
}

fn sealed_record_after(
    seed: u64,
    bytes: &[u8],
    from: usize,
    unit: usize,
    first_lsn: u64,
) -> Option<usize> {
    (from..bytes.len()).step_by(unit).find(|start| {
        let rest = &bytes[*start..];
        let highest = first_lsn + ((start - from) / unit) as u64;
        let lsn = rest
            .get(12..20)
            .and_then(|field| <[u8; 8]>::try_from(field).ok())
            .map(u64::from_le_bytes);
        lsn.is_some_and(|lsn| (first_lsn..=highest).contains(&lsn))
            && !matches!(
                decode_record(seed, rest),
                Err(NotRecord::End | NotRecord::Invalid(_))
            )
    })
}

fn check_segment(
    header: &SegmentHeader,
    identity: LogIdentity,
    sequence: u64,
) -> Result<(), EngineError> {
    if header.database_id != identity.database_id
        || header.shard_id != identity.shard_id
        || header.salt != identity.salt
    {
        return Err(EngineError::corrupt(format!(
            "log segment {sequence} belongs to another database or log"
        )));
    }
    if header.sequence != sequence {
        return Err(EngineError::corrupt(format!(
            "the file of log segment {sequence} holds segment {}",
            header.sequence
        )));
    }
    Ok(())
}

fn ignore_missing(outcome: io::Result<()>) -> io::Result<()> {
    match outcome {
        Err(error) if gone(&error) => Ok(()),
        outcome => outcome,
    }
}

// ast-grep-ignore
// Windows refuses access to a file that another process is removing, which is gone all the same, as a follower of the session's log takes it.
fn gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
        || (cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied)
}

// ast-grep-ignore
// A segment before the first one the header needs, which the log keeps for peers and pins and may hold an older log's records; it is never removed here, since another process may serve it.
fn kept_segment<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    sequence: u64,
) -> Option<Segment> {
    let file = fs
        .open(&segment_name(base, sequence), wal_block().ok()?)
        .ok()?;
    let blocks = file.block_count().ok()?;
    let mut first = vec![0; WAL_BLOCK];
    if blocks == 0 || file.read(0, &mut first).is_err() {
        return None;
    }
    let header = SegmentHeader::decode(&first).ok()?;
    (header.database_id == identity.database_id
        && header.shard_id == identity.shard_id
        && header.sequence == sequence)
        .then_some(Segment {
            sequence,
            first_lsn: header.first_lsn,
            blocks,
            allocated: blocks,
        })
}

// ast-grep-ignore
// A segment another writer of the session appended to, read only for its header and length.
fn open_segment<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    sequence: u64,
) -> Result<(F::File, SegmentHeader, Segment), EngineError> {
    let file = fs.open(&segment_name(base, sequence), wal_block()?)?;
    let blocks = file.block_count()?;
    let mut first = vec![0; WAL_BLOCK];
    if blocks == 0 {
        return Err(EngineError::corrupt(format!(
            "log segment {sequence} is empty"
        )));
    }
    file.read(0, &mut first)?;
    let header = SegmentHeader::decode(&first)?;
    check_segment(&header, identity, sequence)?;
    let segment = Segment {
        sequence,
        first_lsn: header.first_lsn,
        blocks,
        allocated: blocks,
    };
    Ok((file, header, segment))
}

fn new_segment<F: FileSystem>(
    fs: &F,
    base: &str,
    identity: LogIdentity,
    sequence: u64,
    first_lsn: u64,
    hlc: u64,
) -> Result<(F::File, SegmentHeader), EngineError> {
    let header = SegmentHeader {
        minor: FORMAT_MINOR,
        record_unit: RECORD_UNIT as u32,
        database_id: identity.database_id,
        shard_id: identity.shard_id,
        sequence,
        first_lsn,
        first_term: 0,
        created_hlc: hlc,
        salt: identity.salt,
    };
    let name = segment_name(base, sequence);
    let file = fs.create(&name, wal_block()?)?;
    let mut first = header.encode();
    first.resize(RECORD_UNIT, 0);
    let written = file
        .write(0, &first)
        .and_then(|()| file.sync())
        .and_then(|()| fs.sync_names());
    if let Err(error) = written {
        drop(file);
        let _ = fs.remove(&name);
        return Err(error.into());
    }
    Ok((file, header))
}

#[cfg(test)]
#[path = "wal.test.rs"]
mod tests;
