//! How a joining process holds the tree it loads against a checkpoint in another process that
//! reuses the blocks of older trees, in `claim_slot` and `Session::oldest_other_generation` in
//! `crates/rhizodb/src/engine/session.rs`: the joiner stores the newest generation in its slot
//! and checks that it is still the newest, and a checkpoint publishes its header before it reads
//! the slots, so either the checkpoint sees the slot or the joiner loads the newer header.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::atomic::AtomicU64;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;
use std::collections::BTreeSet;

#[derive(Clone, Copy)]
enum Join {
    /// A joiner that stores the generation it loaded and trusts it.
    WithoutACheck,
    /// What `claim_slot` and its caller do: store, then check the newest generation again.
    CheckingAgain,
}

/// The session's newest published generation, the joiner's slot, and the generations whose
/// blocks a checkpoint reused.
struct Shared {
    published: AtomicU64,
    slot: AtomicU64,
    reused: Mutex<BTreeSet<u64>>,
}

const CHECKPOINTS: u64 = 3;

/// A checkpoint publishes the next generation, then takes the oldest tree any process may hold
/// and reuses the blocks of every tree older than it.
fn checkpoint(shared: &Shared, generation: u64) {
    shared.published.store(generation, Ordering::SeqCst);
    let held = shared.slot.load(Ordering::SeqCst);
    let oldest = if held == 0 {
        generation
    } else {
        generation.min(held)
    };
    let mut reused = shared.reused.lock().unwrap();
    reused.extend(1..oldest);
}

fn join(shared: &Shared, join: Join) -> u64 {
    loop {
        let generation = shared.published.load(Ordering::SeqCst);
        shared.slot.store(generation, Ordering::SeqCst);
        match join {
            Join::WithoutACheck => return generation,
            Join::CheckingAgain => {
                if shared.published.load(Ordering::SeqCst) == generation {
                    return generation;
                }
            }
        }
    }
}

/// A joiner loads the newest tree while a writer checkpoints, and the tree it holds must keep
/// its blocks.
fn holds(join_as: Join) {
    let shared = Arc::new(Shared {
        published: AtomicU64::new(1),
        slot: AtomicU64::new(0),
        reused: Mutex::new(BTreeSet::new()),
    });
    let joiner = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            let generation = join(&shared, join_as);
            thread::yield_now();
            assert!(
                !shared.reused.lock().unwrap().contains(&generation),
                "a checkpoint reused a block of the tree a joiner holds"
            );
        })
    };
    let writer = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            for generation in 2..=CHECKPOINTS + 1 {
                checkpoint(&shared, generation);
            }
        })
    };
    joiner.join().unwrap();
    writer.join().unwrap();
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "a checkpoint reused a block of the tree a joiner holds")]
fn a_joiner_that_trusts_the_generation_it_loaded_can_hold_a_reused_tree() {
    shuttle::check_random(|| holds(Join::WithoutACheck), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_joiner_that_checks_the_newest_generation_again_holds_a_tree_no_checkpoint_reuses() {
    shuttle::check_random(|| holds(Join::CheckingAgain), schedules());
    shuttle::check_pct(|| holds(Join::CheckingAgain), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
