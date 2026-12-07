//! How readers trust the column delta counts of a row group, in `GroupStates` in
//! `crates/rhizodb/src/graph.rs`: a writer of this process holds the counts while it commits and
//! records each group it changed at the commit's position, another process's commits reach this
//! one only through a catch-up that a reader follows by starting the counts over at the position
//! it then reads, and a reader trusts a count only when its snapshot is at or past both the floor
//! and the group's last recorded change. A reader that starts the counts over reads the floor
//! while it holds them, as `lock(&counts).reset(storage.position())` does, since a writer of
//! this process publishes its commit while it holds them. A replica that applies another
//! writer's changes, in `Graph::apply_outside`, trusts no count while it publishes them and
//! starts the counts over once they are published, and while several such works overlap, as a
//! reader following a catch-up beside an apply does, only the last of them to end starts them
//! over.

use shuttle::sync::Arc;
use shuttle::sync::Mutex;
use shuttle::sync::RwLock;
use shuttle::sync::atomic::AtomicU64;
use shuttle::sync::atomic::Ordering;
use shuttle::thread;
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Follow {
    /// A reader reads the floor before it holds the counts, so a commit between the two loses
    /// its record.
    FloorReadEarly,
    /// A reader that sees a new catch-up starts the counts over before it begins its snapshot.
    StartsOver,
    /// A reader keeps the counts across a catch-up.
    KeepsCounts,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Apply {
    /// A replica starts the counts over before it publishes the changes it applies.
    StartsOverBefore,
    /// A replica starts the counts over only after it publishes them, so a reader of an older
    /// snapshot can learn a count in between that a newer reader then trusts.
    StartsOverAfter,
    /// What `Graph::apply_outside` does: it trusts nothing while it publishes, then starts over.
    TrustsNothingMeanwhile,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outside {
    /// Each work outside graph transactions forgets the counts as it begins and starts them
    /// over as it ends, whatever other such work still runs.
    Uncounted,
    /// What `GroupStates::begin_outside` and `end_outside` do: the counts start over only once
    /// every such work begun has ended.
    Counted,
}

#[derive(Clone, Copy)]
struct Counted {
    changed: Option<u64>,
    deltas: Option<usize>,
}

#[derive(Default)]
struct DeltaCounts {
    floor: Option<u64>,
    counted: Option<Counted>,
    outside: usize,
}

impl DeltaCounts {
    fn starting_at(floor: u64) -> Self {
        Self {
            floor: Some(floor),
            counted: None,
            outside: 0,
        }
    }

    fn reset(&mut self, floor: Option<u64>) {
        self.floor = floor.filter(|_| self.outside == 0);
        self.counted = None;
    }

    fn begin_outside(&mut self) {
        self.outside += 1;
        self.reset(None);
    }

    fn end_outside(&mut self, floor: Option<u64>) {
        self.outside = self.outside.saturating_sub(1);
        self.reset(floor);
    }

    fn committed(&mut self, at: Option<u64>, deltas: usize) {
        if at.is_none() {
            self.floor = None;
        }
        self.counted = Some(Counted {
            changed: at,
            deltas: Some(deltas),
        });
    }

    fn at(&self, at: u64) -> Option<usize> {
        if self.floor.is_none_or(|floor| floor > at) {
            return None;
        }
        let counted = self.counted?;
        match counted.changed {
            Some(changed) if changed <= at => counted.deltas,
            _ => None,
        }
    }

    fn learn(&mut self, at: u64, deltas: usize) {
        let Some(floor) = self.floor.filter(|floor| *floor <= at) else {
            return;
        };
        let counted = self.counted.get_or_insert(Counted {
            changed: Some(floor),
            deltas: None,
        });
        if counted.changed.is_some_and(|changed| changed <= at) {
            counted.deltas = Some(deltas);
        }
    }
}

/// The published position, the group's true delta count at each position, the counts, the
/// gate a catch-up holds while it changes what a new reader reads, the follow epoch it grows,
/// and the epoch the counts started over at.
struct Shared {
    position: AtomicU64,
    truth: Mutex<BTreeMap<u64, usize>>,
    counts: Mutex<DeltaCounts>,
    gate: RwLock<()>,
    epoch: AtomicU64,
    followed: AtomicU64,
    writers: Mutex<()>,
}

fn commit(shared: &Shared, deltas: usize) {
    let _writer = shared.writers.lock().unwrap();
    let mut counts = shared.counts.lock().unwrap();
    let at = shared.position.load(Ordering::SeqCst) + 1;
    shared.truth.lock().unwrap().insert(at, deltas);
    shared.position.store(at, Ordering::SeqCst);
    thread::yield_now();
    counts.committed(Some(at), deltas);
}

fn catch_up(shared: &Shared, deltas: usize) {
    let _writer = shared.writers.lock().unwrap();
    let _gate = shared.gate.write().unwrap();
    let at = shared.position.load(Ordering::SeqCst) + 1;
    shared.truth.lock().unwrap().insert(at, deltas);
    shared.position.store(at, Ordering::SeqCst);
    shared.epoch.fetch_add(1, Ordering::SeqCst);
}

fn read(shared: &Shared, follow: Follow) {
    let at = {
        let _gate = shared.gate.read().unwrap();
        let epoch = shared.epoch.load(Ordering::SeqCst);
        if epoch != shared.followed.load(Ordering::SeqCst) {
            if follow == Follow::FloorReadEarly {
                let floor = shared.position.load(Ordering::SeqCst);
                thread::yield_now();
                shared.counts.lock().unwrap().reset(Some(floor));
            }
            if follow == Follow::StartsOver {
                let mut counts = shared.counts.lock().unwrap();
                counts.reset(Some(shared.position.load(Ordering::SeqCst)));
            }
            shared.followed.store(epoch, Ordering::SeqCst);
        }
        shared.position.load(Ordering::SeqCst)
    };
    trust(shared, at);
}

/// Reads the group in the snapshot at `at`, trusting its count when the counts allow and
/// learning it otherwise.
fn trust(shared: &Shared, at: u64) {
    let truth = shared.truth.lock().unwrap().get(&at).copied().unwrap_or(0);
    thread::yield_now();
    let known = shared
        .counts
        .try_lock()
        .ok()
        .and_then(|counts| counts.at(at));
    match known {
        Some(deltas) => assert_eq!(
            deltas, truth,
            "a reader at {at} trusted a count of {deltas} where the group held {truth}"
        ),
        None => {
            if let Ok(mut counts) = shared.counts.try_lock() {
                counts.learn(at, truth);
            }
        }
    }
}

/// A writer of this process and another process each change the group's count while two
/// readers read it twice, and every count a reader trusts must be the one its snapshot holds.
fn trusts(follow: Follow) {
    let shared = Arc::new(Shared {
        position: AtomicU64::new(0),
        truth: Mutex::new(BTreeMap::from([(0, 0)])),
        counts: Mutex::new(DeltaCounts::starting_at(0)),
        gate: RwLock::new(()),
        epoch: AtomicU64::new(0),
        followed: AtomicU64::new(0),
        writers: Mutex::new(()),
    });
    let mut threads = Vec::new();
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            commit(&shared, 0);
            commit(&shared, 1);
        }));
    }
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            catch_up(&shared, 2);
            catch_up(&shared, 0);
        }));
    }
    for _ in 0..2 {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            read(&shared, follow);
            read(&shared, follow);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

fn publish(shared: &Shared, deltas: usize) {
    let at = shared.position.load(Ordering::SeqCst) + 1;
    shared.truth.lock().unwrap().insert(at, deltas);
    shared.position.store(at, Ordering::SeqCst);
}

fn start_over(shared: &Shared) {
    let mut counts = shared.counts.lock().unwrap();
    counts.reset(Some(shared.position.load(Ordering::SeqCst)));
}

fn apply(shared: &Shared, apply: Apply, deltas: usize) {
    match apply {
        Apply::StartsOverBefore => {
            start_over(shared);
            thread::yield_now();
            publish(shared, deltas);
        }
        Apply::StartsOverAfter => {
            publish(shared, deltas);
            thread::yield_now();
            start_over(shared);
        }
        Apply::TrustsNothingMeanwhile => {
            begin_outside(shared, Outside::Counted);
            thread::yield_now();
            publish(shared, deltas);
            thread::yield_now();
            end_outside(shared, Outside::Counted);
        }
    }
}

/// A replica applies two changes to the group's count while two readers each take a snapshot,
/// read the group in it later, and read it again in a newer snapshot, and every count a reader
/// trusts must be the one its snapshot holds.
fn applies(variant: Apply) {
    let shared = Arc::new(Shared {
        position: AtomicU64::new(0),
        truth: Mutex::new(BTreeMap::from([(0, 0)])),
        counts: Mutex::new(DeltaCounts::starting_at(0)),
        gate: RwLock::new(()),
        epoch: AtomicU64::new(0),
        followed: AtomicU64::new(0),
        writers: Mutex::new(()),
    });
    let mut threads = Vec::new();
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            apply(&shared, variant, 1);
            apply(&shared, variant, 0);
        }));
    }
    for _ in 0..2 {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            let old = shared.position.load(Ordering::SeqCst);
            thread::yield_now();
            trust(&shared, old);
            let new = shared.position.load(Ordering::SeqCst);
            trust(&shared, new);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

fn begin_outside(shared: &Shared, outside: Outside) {
    let mut counts = shared.counts.lock().unwrap();
    match outside {
        Outside::Uncounted => counts.reset(None),
        Outside::Counted => counts.begin_outside(),
    }
}

fn end_outside(shared: &Shared, outside: Outside) {
    let mut counts = shared.counts.lock().unwrap();
    let floor = Some(shared.position.load(Ordering::SeqCst));
    match outside {
        Outside::Uncounted => counts.reset(floor),
        Outside::Counted => counts.end_outside(floor),
    }
}

/// A replica applies two changes, publishing each, while another thread of the process runs
/// work outside graph transactions between them, as a reader that follows a catch-up does in
/// `Graph::read`, and two readers read an older snapshot and then a newer one.
fn applies_beside_other_outside_work(outside: Outside) {
    let shared = Arc::new(Shared {
        position: AtomicU64::new(0),
        truth: Mutex::new(BTreeMap::from([(0, 0)])),
        counts: Mutex::new(DeltaCounts::starting_at(0)),
        gate: RwLock::new(()),
        epoch: AtomicU64::new(0),
        followed: AtomicU64::new(0),
        writers: Mutex::new(()),
    });
    let mut threads = Vec::new();
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            begin_outside(&shared, outside);
            thread::yield_now();
            publish(&shared, 0);
            thread::yield_now();
            publish(&shared, 1);
            thread::yield_now();
            end_outside(&shared, outside);
        }));
    }
    {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            begin_outside(&shared, outside);
            thread::yield_now();
            end_outside(&shared, outside);
        }));
    }
    for _ in 0..2 {
        let shared = Arc::clone(&shared);
        threads.push(thread::spawn(move || {
            let old = shared.position.load(Ordering::SeqCst);
            thread::yield_now();
            trust(&shared, old);
            let new = shared.position.load(Ordering::SeqCst);
            trust(&shared, new);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "trusted a count")]
fn other_outside_work_that_starts_the_counts_over_in_the_middle_of_an_apply_trusts_a_count_it_changed()
 {
    shuttle::check_random(
        || applies_beside_other_outside_work(Outside::Uncounted),
        schedules(),
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn counted_outside_work_starts_the_counts_over_only_once_the_last_of_it_ends() {
    shuttle::check_random(
        || applies_beside_other_outside_work(Outside::Counted),
        schedules(),
    );
    shuttle::check_pct(
        || applies_beside_other_outside_work(Outside::Counted),
        schedules(),
        3,
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "trusted a count")]
fn starting_the_counts_over_before_an_apply_publishes_trusts_a_count_it_changed() {
    shuttle::check_random(|| applies(Apply::StartsOverBefore), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "trusted a count")]
fn starting_the_counts_over_only_after_an_apply_trusts_a_count_an_older_snapshot_learned() {
    shuttle::check_random(|| applies(Apply::StartsOverAfter), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_replica_reader_trusts_only_the_count_its_snapshot_holds() {
    shuttle::check_random(|| applies(Apply::TrustsNothingMeanwhile), schedules());
    shuttle::check_pct(|| applies(Apply::TrustsNothingMeanwhile), schedules(), 3);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "trusted a count")]
fn keeping_the_counts_across_a_catch_up_trusts_a_count_another_process_changed() {
    shuttle::check_random(|| trusts(Follow::KeepsCounts), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
#[should_panic(expected = "trusted a count")]
fn reading_the_floor_before_holding_the_counts_loses_a_commit_of_this_process() {
    shuttle::check_random(|| trusts(Follow::FloorReadEarly), schedules());
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_reader_trusts_only_the_count_its_snapshot_holds() {
    shuttle::check_random(|| trusts(Follow::StartsOver), schedules());
    shuttle::check_pct(|| trusts(Follow::StartsOver), schedules(), 3);
}

/// 10000 schedules, times the scale that `RHIZODB_TEST_SCALE` sets for nightly runs.
fn schedules() -> usize {
    let scale = std::env::var("RHIZODB_TEST_SCALE")
        .ok()
        .and_then(|scale| scale.parse::<usize>().ok())
        .unwrap_or(1);
    10_000 * scale.max(1)
}
