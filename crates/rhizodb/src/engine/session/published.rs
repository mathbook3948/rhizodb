use std::sync::atomic::Ordering;
#[cfg(not(rhizodb_loom))]
use std::sync::atomic::fence;

#[cfg(rhizodb_loom)]
use loom::sync::atomic::fence;
use rhizodb_shm::Lock;

use crate::engine::error::EngineError;
use crate::engine::header::Header;
use crate::engine::header::PEER_LIMIT;

use super::Field;
use super::HEADER;
use super::PEER_ID_WORDS;
use super::PEER_WORDS;
use super::PEERS;
use super::REPLICATION;
use super::REPLICATION_WORDS;
use super::ReplicationRecord;
use super::RoleWord;
use super::Session;
use super::SideLock;
use super::TAIL;
use super::Tail;
use super::published_header;
use super::read_tail;

impl Session {
    /// Publishes `header`, which is durable, as the newest header of the session, and orders
    /// that store before every later load of a slot. Only a holder of the checkpoint lock, or
    /// a first process that lets no other join yet, writes the header's record.
    pub(crate) fn publish_header(&self, header: &Header) {
        assert!(
            self.checkpointing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "a header is published only under the session's checkpoint lock"
        );
        let block = header.encode();
        let record: Vec<u64> = block
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| u64::from_le_bytes(*bytes))
            .collect();
        HEADER.write(&*self.words, &record);
        self.published.store(header.generation, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// The newest durable header that the session published, or `None` before any.
    pub(crate) fn published_header(&self) -> Result<Option<Header>, EngineError> {
        published_header(&*self.words)
    }

    /// Publishes `tail` as the end of the session's log, which is durable up to it, and then its
    /// last LSN as the session's last commit. Only a holder of the write lock, or a first
    /// process that lets no other join yet, writes the tail's record.
    pub(crate) fn publish_tail(&self, tail: Tail) {
        assert!(
            self.writing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the log's tail is published only under the session's write lock"
        );
        TAIL.write(&*self.words, &tail.words());
        crate::engine::crash_point::reached("tail-words-written");
        self.words
            .word(Field::LogEnd.index())
            .store(tail.next_lsn - 1, Ordering::Release);
    }

    /// Raises the session's last commit to the published tail's when a writer died between
    /// publishing the tail and its last LSN, since the tail names only records that are
    /// durable. Only a holder of the write lock repairs it, as only one publishes it.
    pub(crate) fn repair_log_end(&self) {
        assert!(
            self.writing.load(Ordering::SeqCst),
            "the log's end is repaired only under the session's write lock"
        );
        if let Some(tail) = self.published_tail() {
            let end = tail.next_lsn - 1;
            if self.log_end() < end {
                self.words
                    .word(Field::LogEnd.index())
                    .store(end, Ordering::Release);
            }
        }
    }

    /// Publishes `lsn` as the last commit of a log that no writer of the session appends to,
    /// as a first process that opened read-only replayed it.
    pub(crate) fn publish_replayed_end(&self, lsn: u64) {
        assert!(
            self.is_getting_ready(),
            "a replayed log's end is published only before others join"
        );
        self.words
            .word(Field::LogEnd.index())
            .store(lsn, Ordering::Release);
    }

    /// The session's replication role and the count of fences since it began.
    pub(crate) fn role_word(&self) -> RoleWord {
        RoleWord(self.words.word(Field::Role.index()).load(Ordering::SeqCst))
    }

    /// Replaces the role word `current` with `new`, or returns the word another process left
    /// there since it was read.
    pub(crate) fn change_role(&self, current: RoleWord, new: RoleWord) -> Result<(), RoleWord> {
        self.words
            .word(Field::Role.index())
            .compare_exchange(current.0, new.0, Ordering::SeqCst, Ordering::SeqCst)
            .map(drop)
            .map_err(RoleWord)
    }

    /// Fences the session: raises its count of fences and turns a writer fenced, without a
    /// lock, since a fence only takes write rights away. Returns the word it left.
    #[cfg(test)]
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

    /// Raises the highest term any process of the session heard of to at least `term`, and
    /// returns the one before.
    pub(crate) fn observe_term(&self, term: u64) -> u64 {
        self.words
            .word(Field::ObservedTerm.index())
            .fetch_max(term, Ordering::SeqCst)
    }

    /// The highest term any process of the session heard of.
    pub(crate) fn observed_term(&self) -> u64 {
        self.words
            .word(Field::ObservedTerm.index())
            .load(Ordering::SeqCst)
    }

    /// Publishes the replication state the newest durable header records. Only a holder of
    /// the write lock, or a first process that lets no other join yet, writes the record.
    pub(crate) fn publish_replication(&self, record: ReplicationRecord) {
        assert!(
            self.writing.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the replication record is published only under the session's write lock"
        );
        REPLICATION.write(&*self.words, &record.words());
    }

    /// The replication state the session last published, or `None` before any.
    pub(crate) fn published_replication(&self) -> Option<ReplicationRecord> {
        let mut words = [0; REPLICATION_WORDS];
        REPLICATION
            .read(&*self.words, &mut words)
            .then(|| ReplicationRecord::from_words(&words))
    }

    /// Takes the session's peers lock, waiting while another process holds it. No holder of
    /// the peers lock waits for another lock of the session, so a caller may already hold its
    /// process's retention mutex and the session's write or checkpoint lock. A change of the
    /// peer table takes it, and so does the open that first publishes its process's peers.
    pub(crate) fn lock_peers(&self) -> Result<(), EngineError> {
        self.side.lock(SideLock::Peers, Lock::Exclusive)?;
        self.peering.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Gives up the session's peers lock that [`Session::lock_peers`] took.
    pub(crate) fn unlock_peers(&self) -> Result<(), EngineError> {
        self.peering.store(false, Ordering::SeqCst);
        Ok(self.side.unlock(SideLock::Peers)?)
    }

    /// Publishes the session's acknowledged peers and the LSN each acknowledged, at most
    /// [`PEER_LIMIT`] of them, each id at most 64 bytes. Only a holder of the peers lock, or a
    /// first process that lets no other join yet, writes the record.
    pub(crate) fn publish_peers(&self, peers: &[(Vec<u8>, u64)]) {
        assert!(
            self.peering.load(Ordering::SeqCst) || self.is_getting_ready(),
            "the acknowledged peers are published only under the session's peers lock"
        );
        assert!(
            peers.len() <= PEER_LIMIT,
            "more peers than a header records"
        );
        let mut words = vec![0; PEERS.len];
        words[0] = peers.len() as u64;
        for (index, (peer, lsn)) in peers.iter().enumerate() {
            assert!(
                peer.len() <= PEER_ID_WORDS * 8,
                "a peer id longer than 64 bytes"
            );
            let at = 1 + index * PEER_WORDS;
            words[at] = peer.len() as u64;
            let mut id = [0; PEER_ID_WORDS * 8];
            id[..peer.len()].copy_from_slice(peer);
            for (word, bytes) in words[at + 1..at + 1 + PEER_ID_WORDS]
                .iter_mut()
                .zip(id.as_chunks::<8>().0)
            {
                *word = u64::from_le_bytes(*bytes);
            }
            words[at + 1 + PEER_ID_WORDS] = *lsn;
        }
        PEERS.write(&*self.words, &words);
    }

    /// The acknowledged peers the session last published, or `None` before any.
    pub(crate) fn published_peers(&self) -> Option<Vec<(Vec<u8>, u64)>> {
        let mut words = vec![0; PEERS.len];
        if !PEERS.read(&*self.words, &mut words) {
            return None;
        }
        let count = usize::try_from(words[0])
            .unwrap_or(usize::MAX)
            .min(PEER_LIMIT);
        Some(
            (0..count)
                .map(|index| {
                    let at = 1 + index * PEER_WORDS;
                    let length = usize::try_from(words[at])
                        .unwrap_or(usize::MAX)
                        .min(PEER_ID_WORDS * 8);
                    let id: Vec<u8> = words[at + 1..at + 1 + PEER_ID_WORDS]
                        .iter()
                        .flat_map(|word| word.to_le_bytes())
                        .take(length)
                        .collect();
                    (id, words[at + 1 + PEER_ID_WORDS])
                })
                .collect(),
        )
    }

    /// The end of the session's log that its last writer published, or `None` before any.
    pub(crate) fn published_tail(&self) -> Option<Tail> {
        read_tail(&*self.words)
    }

    /// The last durable commit of the session's log.
    pub(crate) fn log_end(&self) -> u64 {
        self.words
            .word(Field::LogEnd.index())
            .load(Ordering::Acquire)
    }
}
