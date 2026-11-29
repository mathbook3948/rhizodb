//! Loom models of the session protocols whose correctness rests on the memory model: the
//! stores and fences in `claim_slot`, `Session::hold_generation`, `Session::publish_header`,
//! and `Session::oldest_other_generation`, run as they are over side-file words that loom
//! models. Loom checks sequentially consistent accesses only as acquire-release, so a fence a
//! model needs guards against that weaker order. Run with `mise run loom`.

use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;

use loom::sync::Arc;
use loom::thread;

use super::*;
use crate::engine::header::Header;

#[derive(Debug)]
struct ModelWords(Vec<Word>);

#[derive(Debug)]
struct SharedWords(Arc<ModelWords>);

impl SideWords for SharedWords {
    fn word(&self, index: usize) -> &Word {
        &self.0.0[index]
    }
}

// ast-grep-ignore
// Locks that every process gets at once, since the models check the words alone, but for the slot locks: only the slot of `free` is free to claim, and every other stays held, so no checkpoint clears a live slot.
#[derive(Debug)]
struct NoLocks {
    free: Option<usize>,
}

impl SideFile for NoLocks {
    fn lock(&self, _at: SideLock, _kind: Lock) -> io::Result<()> {
        Ok(())
    }

    fn try_lock(&self, at: SideLock, _kind: Lock) -> io::Result<bool> {
        Ok(match at {
            SideLock::Slot(slot) => self.free == Some(slot),
            _ => true,
        })
    }

    fn unlock(&self, _at: SideLock) -> io::Result<()> {
        Ok(())
    }

    fn downgrade(&self, _at: SideLock) -> io::Result<()> {
        Ok(())
    }

    fn try_upgrade(&self, _at: SideLock) -> io::Result<bool> {
        Ok(false)
    }

    fn map(&self, _grow: bool) -> io::Result<Box<dyn SideWords>> {
        Err(io::Error::other("a model maps no side file"))
    }

    fn is_named(&self) -> io::Result<bool> {
        Ok(true)
    }

    fn unlink(&self) -> io::Result<()> {
        Ok(())
    }
}

fn process(words: &Arc<ModelWords>, slot: usize, checkpointing: bool) -> Session {
    Session {
        side: Box::new(NoLocks { free: None }),
        words: Box::new(SharedWords(Arc::clone(words))),
        slot,
        getting_ready: AtomicBool::new(false),
        published: AtomicU64::new(0),
        writing: AtomicBool::new(false),
        checkpointing: AtomicBool::new(checkpointing),
        peering: AtomicBool::new(false),
        leaving: AtomicBool::new(false),
        importing: AtomicBool::new(false),
    }
}

fn header(generation: u64) -> Header {
    Header {
        minor: crate::engine::header::FORMAT_MINOR,
        generation,
        next_extent: crate::engine::layout::ExtentId(1),
        ..Header::default()
    }
}

// ast-grep-ignore
// A process joins by claiming a slot with the generation of the header it saw and then holding the newest one, while a writer publishes a newer header and takes the oldest tree any process holds; when the joiner keeps the older tree, the writer must see it.
fn join_beside_a_checkpoint() {
    let words = Arc::new(ModelWords((0..WORDS).map(|_| Word::new(0)).collect()));
    let writer = process(&words, 0, true);
    writer.publish_header(&header(1));
    let joiner = process(&words, 1, false);
    let joined = spawn(move || {
        let claimed = claim_slot(&NoLocks { free: Some(1) }, &*joiner.words, 1).unwrap();
        assert_eq!(claimed, 1);
        assert_eq!(
            joiner.held_generation(),
            1,
            "a joiner's claimed slot must hold the generation of the header it saw"
        );
        let held = crate::engine::store::held_header(&joiner)
            .unwrap()
            .generation;
        (held, joiner)
    });
    let checkpointed = spawn(move || {
        writer.publish_header(&header(2));
        (writer.oldest_other_generation(), writer)
    });
    let (held, joiner) = joined.join().unwrap();
    let (oldest, writer) = checkpointed.join().unwrap();
    assert!(
        held != 1 || oldest <= 1,
        "a joiner holds the tree of generation 1 while a checkpoint takes {oldest} as the \
         oldest tree, so it may reuse that tree's blocks"
    );
    drop((joiner, writer));
}

// ast-grep-ignore
// A model thread with the stack an unoptimized build needs, since loom gives its threads less: loom counts it in words, so this is a mebibyte on a 64-bit target, well under the most macOS lets a stack take.
fn spawn<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> thread::JoinHandle<T> {
    thread::Builder::new()
        .stack_size(1 << 17)
        .spawn(body)
        .unwrap()
}

// ast-grep-ignore
// A header record is a block of words, each access a branch of the model, so the models allow many branches and bound the preemptions they explore.
fn explore(model: fn()) {
    let mut builder = loom::model::Builder::new();
    builder.max_branches = 1 << 20;
    builder.preemption_bound = builder.preemption_bound.or(Some(2));
    builder.check(model);
}

#[test]
fn a_joiner_and_a_checkpoint_never_both_miss_each_other() {
    explore(join_beside_a_checkpoint);
}
