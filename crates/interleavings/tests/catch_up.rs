//! How a process catches up with another's commits and adopts its checkpoints, in
//! `Engine::catch_up` in `crates/rhizodb/src/engine/store.rs`: a writer appends a record before
//! it publishes the log's new tail, and a checkpoint publishes its header before it releases the
//! log the header covers, so a process that finds a record gone adopts a header that holds it.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::atomic::AtomicU64;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Release {
    /// A checkpoint that releases the log before it publishes the header that covers it.
    BeforeTheHeader,
    /// What a checkpoint does: it publishes its header, then releases the log the header holds.
    AfterTheHeader,
}

const COMMITS: u64 = 3;

/// The log's records by LSN, the published tail, and the LSN the published header holds.
struct Shared {
    log: Mutex<BTreeMap<u64, u64>>,
    tail: AtomicU64,
    header: AtomicU64,
}

fn checkpoint(shared: &Shared, release: Release) {
    let covered = shared.tail.load(Ordering::SeqCst);
    if release == Release::AfterTheHeader {
        shared.header.fetch_max(covered, Ordering::SeqCst);
    }
    shared.log.lock().unwrap().retain(|lsn, _| *lsn > covered);
    if release == Release::BeforeTheHeader {
        thread::yield_now();
        shared.header.fetch_max(covered, Ordering::SeqCst);
    }
}

/// Catches up from `held` to the published tail: replays each record the log still holds, and
/// adopts the published header for one it no longer holds, which must cover it.
fn catch_up(shared: &Shared, held: u64) -> u64 {
    let tail = shared.tail.load(Ordering::SeqCst);
    let mut held = held;
    while held < tail {
        let next = held + 1;
        let record = shared.log.lock().unwrap().get(&next).copied();
        match record {
            Some(value) => {
                assert_eq!(value, next, "a record held another commit");
                held = next;
            }
            None => {
                let header = shared.header.load(Ordering::SeqCst);
                assert!(
                    header >= next,
                    "the log lost commit {next} before a published header held it"
                );
                held = header.min(tail).max(next);
            }
        }
    }
    held
}

/// A writer commits and checkpoints while another process catches up twice, and that process
/// must reach the tail it saw each time without losing a commit.
fn follows(release: Release) {
    let shared = Arc::new(Shared {
        log: Mutex::new(BTreeMap::new()),
        tail: AtomicU64::new(0),
        header: AtomicU64::new(0),
    });
    let writer = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            for lsn in 1..=COMMITS {
                shared.log.lock().unwrap().insert(lsn, lsn);
                shared.tail.store(lsn, Ordering::SeqCst);
                if lsn == 2 {
                    checkpoint(&shared, release);
                }
            }
        })
    };
    let follower = {
        let shared = Arc::clone(&shared);
        thread::spawn(move || {
            let held = catch_up(&shared, 0);
            thread::yield_now();
            let again = catch_up(&shared, held);
            assert!(again >= held, "a catch-up went back from {held} to {again}");
        })
    };
    writer.join().unwrap();
    follower.join().unwrap();
    assert_eq!(catch_up(&shared, 0), COMMITS);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "before a published header held it")]
fn releasing_the_log_before_the_header_loses_a_commit_to_a_follower() {
    shuttle::check_random(|| follows(Release::BeforeTheHeader), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_follower_replays_or_adopts_every_commit_when_the_header_comes_first() {
    shuttle::check_random(|| follows(Release::AfterTheHeader), schedules());
    shuttle::check_pct(|| follows(Release::AfterTheHeader), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
