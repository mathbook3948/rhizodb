use std::io;
use std::sync::atomic::Ordering;
#[cfg(not(rhizodb_loom))]
use std::sync::atomic::fence;

#[cfg(rhizodb_loom)]
use loom::sync::atomic::fence;
use rhizodb_shm::Lock;

use super::RELEASES;
use super::SLOT_BASE;
use super::SLOT_WORDS;
use super::SLOTS;
use super::Session;
use super::SideLock;

impl Session {
    /// The generation this process's slot holds, which every tree it reaches is of or after.
    pub(crate) fn held_generation(&self) -> u64 {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS)
            .load(Ordering::SeqCst)
    }

    /// Records that every tree this process reaches is of `generation` or later, and orders
    /// that store before every later load of the published header.
    pub(crate) fn hold_generation(&self, generation: u64) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS)
            .store(generation, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Records that this process adopted the header of `generation`, after it recorded the
    /// oldest tree it still holds, so a checkpoint that waits for it to adopt that header stops
    /// once waiting frees nothing more.
    pub(crate) fn record_adoption(&self, generation: u64) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS + 2)
            .store(generation, Ordering::SeqCst);
    }

    /// Whether every other live process adopted the header of `generation` or a later one, or
    /// waits for the checkpoint lock, which this process holds, and so adopts nothing until it
    /// takes the lock.
    pub(crate) fn others_adopted(&self, generation: u64) -> bool {
        (0..SLOTS).filter(|slot| *slot != self.slot).all(|slot| {
            let base = SLOT_BASE + slot * SLOT_WORDS;
            self.words.word(base).load(Ordering::SeqCst) == 0
                || self.words.word(base + 2).load(Ordering::SeqCst) >= generation
                || self.words.word(base + 3).load(Ordering::SeqCst) != 0
                || self.clear_if_dead(slot)
        })
    }

    /// Records that this process pins a checkpoint whose log after `lsn` its snapshots need, or
    /// none, so the writer keeps that log as it keeps the log for a pin of its own.
    pub(crate) fn hold_pin(&self, lsn: Option<u64>) {
        self.words
            .word(SLOT_BASE + self.slot * SLOT_WORDS + 1)
            .store(lsn.map_or(0, |lsn| lsn + 1), Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }

    /// Tells every writer of the session that the log this process held for a pin, a catch-up,
    /// or a peer may go, so the next commit of whichever process writes reconsiders its release.
    pub(crate) fn note_release(&self) {
        self.words.word(RELEASES).fetch_add(1, Ordering::SeqCst);
    }

    /// How many times the processes of the session noted that held log may go.
    pub(crate) fn releases(&self) -> u64 {
        self.words.word(RELEASES).load(Ordering::SeqCst)
    }

    /// The oldest LSN after which a snapshot pin of another live process needs the log.
    pub(crate) fn oldest_other_pin(&self) -> Option<u64> {
        (0..SLOTS)
            .filter(|slot| *slot != self.slot)
            .filter_map(|slot| {
                let pin = self
                    .words
                    .word(SLOT_BASE + slot * SLOT_WORDS + 1)
                    .load(Ordering::SeqCst);
                (pin != 0 && !self.slot_is_dead(slot).unwrap_or(false)).then(|| pin - 1)
            })
            .min()
    }

    // ast-grep-ignore
    // Cleared under the slot's own lock, so a process that claims it meanwhile keeps its words.
    fn clear_if_dead(&self, slot: usize) -> bool {
        if slot == self.slot
            || !self
                .side
                .try_lock(SideLock::Slot(slot), Lock::Exclusive)
                .unwrap_or(false)
        {
            return false;
        }
        for offset in 0..SLOT_WORDS {
            self.words
                .word(SLOT_BASE + slot * SLOT_WORDS + offset)
                .store(0, Ordering::SeqCst);
        }
        let _ = self.side.unlock(SideLock::Slot(slot));
        true
    }

    /// The oldest generation that a tree of another live process reaches, or that an open
    /// joining now may load from the header this process published last, clearing the slot of
    /// each process that is gone.
    pub(crate) fn oldest_other_generation(&self) -> u64 {
        fence(Ordering::SeqCst);
        let mut oldest = self.published.load(Ordering::SeqCst);
        for slot in (0..SLOTS).filter(|slot| *slot != self.slot) {
            let word = self.words.word(SLOT_BASE + slot * SLOT_WORDS);
            let generation = word.load(Ordering::SeqCst);
            if generation == 0 {
                continue;
            }
            if self.clear_if_dead(slot) {
                continue;
            }
            oldest = oldest.min(generation);
        }
        oldest
    }

    /// Whether no other live process holds a slot of the session.
    pub(crate) fn alone(&self) -> bool {
        (0..SLOTS).filter(|slot| *slot != self.slot).all(|slot| {
            self.words
                .word(SLOT_BASE + slot * SLOT_WORDS)
                .load(Ordering::SeqCst)
                == 0
                || self.clear_if_dead(slot)
        })
    }

    /// The slot this process holds.
    #[cfg(test)]
    pub(crate) fn slot(&self) -> usize {
        self.slot
    }

    /// The oldest checkpoint generation that a tree of the process in `slot` reaches, or zero
    /// for a free slot.
    #[cfg(test)]
    pub(crate) fn slot_generation(&self, slot: usize) -> u64 {
        self.words
            .word(SLOT_BASE + slot * SLOT_WORDS)
            .load(Ordering::SeqCst)
    }

    /// Whether the process that held `slot` is gone, which frees the slot for the caller to
    /// clear. A slot this process holds is never gone.
    pub(crate) fn slot_is_dead(&self, slot: usize) -> io::Result<bool> {
        if slot == self.slot {
            return Ok(false);
        }
        let free = self.side.try_lock(SideLock::Slot(slot), Lock::Exclusive)?;
        if free {
            self.side.unlock(SideLock::Slot(slot))?;
        }
        Ok(free)
    }
}
