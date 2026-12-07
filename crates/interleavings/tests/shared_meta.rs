//! How readers share the node meta of a row group, in `GroupStates` in
//! `crates/rhizodb/src/graph.rs`: a writer of this process holds the states while it commits,
//! records each group whose node meta it changed at the commit's position, and drops the meta
//! shared for it; a reader that loads a group's meta keeps it with the position of its snapshot
//! unless a change it does not see was recorded; and a reader takes shared meta only when its
//! snapshot is at or past the floor and the group's last recorded change is at or before both
//! its snapshot and the one the meta was loaded in. Another process's commits reach this one only
//! through a catch-up that a reader follows by starting the states over at the position it then
//! reads, as the column delta counts beside them do. A commit without a position and work
//! outside graph transactions follow the same protocol, which the `delta_counts` model explores,
//! so this model leaves them out. Readers share segment parts of property columns by the same
//! rule against the group's last column change, except that a commit leaves the parts shared
//! for the group in place, so the model runs both with and without the drop.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::RwLock;
use shuttle::sync::atomic::AtomicU64;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Share {
    /// What `GroupStates` does: meta loaded in a snapshot older than the group's last change is
    /// neither kept nor taken.
    ChecksLoadedAt,
    /// Meta is kept and taken whatever snapshot loaded it, so a reader of an older snapshot can
    /// leave meta that a newer reader takes after a change.
    IgnoresLoadedAt,
}

struct States {
    floor: Option<u64>,
    changed: Option<Option<u64>>,
    meta: Option<(u64, u64)>,
    share: Share,
    drops: bool,
}

impl States {
    fn reset(&mut self, floor: Option<u64>) {
        self.floor = floor;
        self.changed = None;
        self.meta = None;
    }

    fn committed(&mut self, at: u64) {
        self.changed = Some(Some(at));
        if self.drops {
            self.meta = None;
        }
    }

    fn meta_at(&self, at: u64) -> Option<u64> {
        if self.floor.is_none_or(|floor| floor > at) {
            return None;
        }
        let (loaded, meta) = self.meta?;
        match (self.changed, self.share) {
            (None, _) => Some(meta),
            (Some(Some(changed)), Share::ChecksLoadedAt) if changed <= at && changed <= loaded => {
                Some(meta)
            }
            (Some(Some(changed)), Share::IgnoresLoadedAt) if changed <= at => Some(meta),
            _ => None,
        }
    }

    fn learn_meta(&mut self, at: u64, meta: u64) {
        if self.floor.is_none_or(|floor| floor > at) {
            return;
        }
        if self.share == Share::ChecksLoadedAt
            && let Some(changed) = self.changed
            && changed.is_none_or(|changed| changed > at)
        {
            return;
        }
        self.meta = Some((at, meta));
    }
}

/// The published position, the group's true node meta at each position, the shared states, the
/// gate a catch-up holds while it changes what a new reader reads, the follow epoch it grows,
/// and the epoch the states started over at.
struct Shared {
    position: AtomicU64,
    truth: Mutex<BTreeMap<u64, u64>>,
    states: Mutex<States>,
    gate: RwLock<()>,
    epoch: AtomicU64,
    followed: AtomicU64,
    writers: Mutex<()>,
}

fn commit(shared: &Shared, meta: u64) {
    let _writer = shared.writers.lock().unwrap();
    let mut states = shared.states.lock().unwrap();
    let at = shared.position.load(Ordering::SeqCst) + 1;
    shared.truth.lock().unwrap().insert(at, meta);
    shared.position.store(at, Ordering::SeqCst);
    thread::yield_now();
    states.committed(at);
}

fn catch_up(shared: &Shared, meta: u64) {
    let _writer = shared.writers.lock().unwrap();
    let _gate = shared.gate.write().unwrap();
    let at = shared.position.load(Ordering::SeqCst) + 1;
    shared.truth.lock().unwrap().insert(at, meta);
    shared.position.store(at, Ordering::SeqCst);
    shared.epoch.fetch_add(1, Ordering::SeqCst);
}

fn begin(shared: &Shared) -> u64 {
    let _gate = shared.gate.read().unwrap();
    let epoch = shared.epoch.load(Ordering::SeqCst);
    if epoch != shared.followed.load(Ordering::SeqCst) {
        let mut states = shared.states.lock().unwrap();
        states.reset(Some(shared.position.load(Ordering::SeqCst)));
        shared.followed.store(epoch, Ordering::SeqCst);
    }
    shared.position.load(Ordering::SeqCst)
}

/// Reads the group's node meta in the snapshot at `at`, taking shared meta when the states allow
/// and loading and sharing it otherwise.
fn load(shared: &Shared, at: u64) {
    let truth = shared.truth.lock().unwrap().get(&at).copied().unwrap_or(0);
    thread::yield_now();
    let taken = shared
        .states
        .try_lock()
        .ok()
        .and_then(|states| states.meta_at(at));
    match taken {
        Some(meta) => assert_eq!(
            meta, truth,
            "a reader at {at} took shared node meta {meta} where the group held {truth}"
        ),
        None => {
            if let Ok(mut states) = shared.states.try_lock() {
                states.learn_meta(at, truth);
            }
        }
    }
}

/// A writer of this process and another process each change the group's node meta while two
/// readers each take a snapshot, load the group in it later, and load it again in a newer
/// snapshot, and all node meta a reader takes must be what its snapshot holds. With `drops`
/// false a commit keeps what readers shared for the group, as it does for segment parts.
fn shares(share: Share, drops: bool) {
    let shared = Arc::new(Shared {
        position: AtomicU64::new(0),
        truth: Mutex::new(BTreeMap::from([(0, 0)])),
        states: Mutex::new(States {
            floor: Some(0),
            changed: None,
            meta: None,
            share,
            drops,
        }),
        gate: RwLock::new(()),
        epoch: AtomicU64::new(0),
        followed: AtomicU64::new(0),
        writers: Mutex::new(()),
    });
    let mut threads = Vec::new();
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            commit(&shared, 1);
            commit(&shared, 2);
        }));
    }
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            catch_up(&shared, 3);
        }));
    }
    for _ in 0..2 {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            let old = begin(&shared);
            thread::yield_now();
            load(&shared, old);
            let new = begin(&shared);
            load(&shared, new);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "took shared node meta")]
fn sharing_meta_whatever_snapshot_loaded_it_gives_a_newer_reader_meta_a_commit_changed() {
    shuttle::check_random(|| shares(Share::IgnoresLoadedAt, true), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_reader_takes_only_the_node_meta_its_snapshot_holds() {
    shuttle::check_random(|| shares(Share::ChecksLoadedAt, true), schedules());
    shuttle::check_pct(|| shares(Share::ChecksLoadedAt, true), schedules(), 3);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "took shared node meta")]
fn sharing_parts_whatever_snapshot_read_them_gives_a_newer_reader_parts_a_commit_changed() {
    shuttle::check_random(|| shares(Share::IgnoresLoadedAt, false), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_reader_takes_only_the_segment_parts_its_snapshot_holds_though_a_commit_keeps_them() {
    shuttle::check_random(|| shares(Share::ChecksLoadedAt, false), schedules());
    shuttle::check_pct(|| shares(Share::ChecksLoadedAt, false), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
