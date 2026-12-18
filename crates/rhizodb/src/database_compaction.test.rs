use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::*;
use crate::engine::sim_fs::Crash;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::graph::IndexTarget;
use crate::result::Value;
use crate::test_scale;

const NAME: &str = "compaction.rhizodb";

const FEW_PAGES: usize = 64 * crate::engine::layout::BLOCK;

const KEEP: u64 = 380;

const BASE: u64 = 440;

const EXTENT_BYTES: u64 =
    crate::engine::layout::EXTENT_BLOCKS as u64 * crate::engine::layout::BLOCK as u64;

fn payload_len(seq: u64) -> usize {
    700 + (seq * 7919 % 2600) as usize
}

fn parameters(entries: &[(&str, Value)]) -> Parameters {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

fn open(fs: &SimFs, checkpoint: crate::engine::store::CheckpointMode) -> Result<Database, Error> {
    use crate::engine::any_fs::AnyFs;
    use crate::engine::store::Engine;
    use crate::engine::store::EngineOptions;
    let options = EngineOptions {
        segment_target: 16 << 10,
        memtable_limit: 24 << 10,
        wal_limit: 96 << 10,
        checkpoint,
        cache_bytes: FEW_PAGES,
        reclaim_slack: 64 << 10,
        stage_floor: 8,
        max_retained_bytes: EngineOptions::default().max_retained_bytes,
        pin_limit: EngineOptions::default().pin_limit,
        build: 0,
        admit_after_open: false,
        ..EngineOptions::default()
    };
    let engine = Engine::open(Arc::new(AnyFs::Sim(fs.clone())), NAME, options)
        .map_err(crate::storage::StorageError::from)?;
    Ok(Database::from_parts(
        Graph::open(engine)?,
        Statements::default(),
    ))
}

fn inline(fs: &SimFs) -> Result<Database, Error> {
    open(fs, crate::engine::store::CheckpointMode::Inline)
}

fn commit(db: &Database) -> Result<u64, Error> {
    let mut tx = db.begin_write()?;
    let counted = tx.execute("MATCH (c:Counter) RETURN c.n", &Parameters::new())?;
    let seq = match counted.rows() {
        [row] => match row.as_slice() {
            [Value::Integer(n)] => *n as u64,
            other => panic!("the counter reads {other:?}"),
        },
        other => panic!("the counter reads {other:?}"),
    };
    let at = |name: &'static str, value: u64| (name, Value::Integer(value as i64));
    tx.execute(
        "MATCH (c:Counter) SET c.n = $n",
        &parameters(&[at("n", seq + 1)]),
    )?;
    tx.execute(
        "INSERT (:Row {seq: $seq, payload: $payload})",
        &parameters(&[
            at("seq", seq),
            ("payload", Value::String("r".repeat(payload_len(seq)))),
        ]),
    )?;
    if seq > 0 {
        tx.execute(
            "MATCH (a:Row {seq: $prev}), (b:Row {seq: $seq}) INSERT (a)-[:NEXT {w: $seq}]->(b)",
            &parameters(&[at("prev", seq - 1), at("seq", seq)]),
        )?;
    }
    if seq % 4 == 3 && seq + 1 > KEEP {
        tx.execute(
            "MATCH (r:Row) WHERE r.seq < $old DETACH DELETE r",
            &parameters(&[at("old", seq + 1 - KEEP)]),
        )?;
    }
    tx.commit()?;
    Ok(seq)
}

fn alive(commits: u64) -> BTreeSet<u64> {
    let mut alive = BTreeSet::new();
    for seq in 0..commits {
        alive.insert(seq);
        if seq % 4 == 3 && seq + 1 > KEEP {
            alive.retain(|kept| *kept >= seq + 1 - KEEP);
        }
    }
    alive
}

#[derive(Debug, PartialEq)]
struct Observed {
    commits: u64,
    rows: Vec<(u64, u64)>,
    links: Vec<(u64, u64)>,
    indexed: u64,
}

fn integer(value: &Value) -> u64 {
    match value {
        Value::Integer(n) => *n as u64,
        other => panic!("not an integer: {other:?}"),
    }
}

fn observe(execute: impl Fn(&str) -> Result<QueryResult, Error>) -> Result<Observed, Error> {
    let commits = match execute("MATCH (c:Counter) RETURN c.n")?.rows() {
        [row] => integer(&row[0]),
        other => panic!("the counter reads {other:?}"),
    };
    let rows = execute("MATCH (r:Row) RETURN r.seq, size(r.payload) ORDER BY r.seq")?
        .rows()
        .iter()
        .map(|row| (integer(&row[0]), integer(&row[1])))
        .collect();
    let links = execute("MATCH (a:Row)-[e:NEXT]->(b:Row) RETURN a.seq, e.w ORDER BY e.w")?
        .rows()
        .iter()
        .map(|row| (integer(&row[0]), integer(&row[1])))
        .collect();
    let indexed = match execute("MATCH (r:Row) WHERE r.seq >= 0 RETURN count(r)")?.rows() {
        [row] => integer(&row[0]),
        other => panic!("the indexed count reads {other:?}"),
    };
    Ok(Observed {
        commits,
        rows,
        links,
        indexed,
    })
}

fn observe_db(db: &Database) -> Result<Observed, Error> {
    observe(|query| db.execute(query, &Parameters::new()))
}

fn observe_read(read: &crate::transaction::ReadTransaction<'_>) -> Result<Observed, Error> {
    observe(|query| read.execute(query, &Parameters::new()))
}

fn expected(commits: u64) -> Observed {
    let alive = alive(commits);
    Observed {
        commits,
        rows: alive
            .iter()
            .map(|seq| (*seq, payload_len(*seq) as u64))
            .collect(),
        links: alive
            .iter()
            .filter(|seq| **seq > 0 && alive.contains(&(**seq - 1)))
            .map(|seq| (seq - 1, *seq))
            .collect(),
        indexed: alive.len() as u64,
    }
}

fn whole(observed: &Observed) -> Result<(), String> {
    if *observed == expected(observed.commits) {
        Ok(())
    } else {
        Err(format!(
            "the graph after {} commits is not that commit's state: {} rows, {} links, {} indexed",
            observed.commits,
            observed.rows.len(),
            observed.links.len(),
            observed.indexed
        ))
    }
}

fn consistent(db: &Database) -> Result<(), String> {
    db.check()
        .map_err(|error| format!("Database::check failed: {error}"))?;
    let violations = db
        .graph
        .read()
        .and_then(|read| read.check_integrity())
        .map_err(|error| format!("the integrity check failed: {error}"))?;
    if violations.is_empty() {
        Ok(())
    } else {
        Err(format!("integrity violations: {violations:?}"))
    }
}

fn snapshot_bytes(snapshot: &crate::snapshot::Snapshot<'_>) -> Result<Vec<u8>, Error> {
    let mut bytes = vec![0; snapshot.len() as usize];
    let mut offset = 0;
    while offset < bytes.len() {
        let read = snapshot.read_at(offset as u64, &mut bytes[offset..])?;
        assert!(read > 0, "a snapshot read stopped at {offset}");
        offset += read;
    }
    Ok(bytes)
}

fn allowed(what: &str, error: &Error, kinds: &[ErrorKind]) -> Result<(), String> {
    if kinds.contains(&error.kind()) {
        Ok(())
    } else {
        Err(format!("{what} failed with {:?}: {error}", error.kind()))
    }
}

const WRITE_KINDS: &[ErrorKind] = &[ErrorKind::Storage, ErrorKind::CorruptData];

const BACKUP_KINDS: &[ErrorKind] = &[ErrorKind::Storage, ErrorKind::CorruptData, ErrorKind::Io];

fn base() -> SimFs {
    let fs = SimFs::new();
    let db = inline(&fs).unwrap();
    db.execute("INSERT (:Counter {n: 0})", &Parameters::new())
        .unwrap();
    db.create_property_index("row_seq", IndexTarget::Label("Row"), "seq")
        .unwrap();
    for _ in 0..BASE {
        commit(&db).unwrap();
    }
    db.compact().unwrap();
    let stats = db.stats().unwrap();
    assert!(
        stats.live_bytes > (3 * FEW_PAGES + FEW_PAGES / 4) as u64,
        "the graph holds {} live bytes, too close to a cache of {FEW_PAGES} to outgrow it",
        stats.live_bytes
    );
    drop(db);
    fs.crash(Crash::DropUnsynced)
}

#[derive(Default)]
struct Outcome {
    acknowledged: u64,
    failed: u64,
    problems: Vec<String>,
}

impl Outcome {
    fn commit(&mut self, db: &Database) {
        match commit(db) {
            Ok(_) => self.acknowledged += 1,
            Err(error) => {
                self.failed += 1;
                self.note(allowed("a commit", &error, WRITE_KINDS));
            }
        }
    }

    fn note(&mut self, checked: Result<(), String>) {
        if let Err(problem) = checked {
            self.problems.push(problem);
        }
    }

    fn reachable(&self) -> std::ops::RangeInclusive<u64> {
        BASE + self.acknowledged..=BASE + self.acknowledged + self.failed
    }
}

fn check_backup(path: &Path, outcome: &Outcome) -> Result<(), String> {
    let backup = Database::open(path).map_err(|error| format!("the backup opens: {error}"))?;
    consistent(&backup).map_err(|problem| format!("the backup: {problem}"))?;
    let found = observe_db(&backup).map_err(|error| format!("the backup reads: {error}"))?;
    whole(&found).map_err(|problem| format!("the backup: {problem}"))?;
    if !outcome.reachable().contains(&found.commits) {
        return Err(format!(
            "the backup holds {} commits, outside {:?}",
            found.commits,
            outcome.reachable()
        ));
    }
    Ok(())
}

fn held_still(
    read: &crate::transaction::ReadTransaction<'_>,
    first: &Observed,
    when: &str,
) -> Result<(), String> {
    match observe_read(read) {
        Ok(again) if again == *first => Ok(()),
        Ok(again) => Err(format!(
            "a read held from {} commits saw {} {when}",
            first.commits, again.commits
        )),
        Err(error) => allowed(&format!("a held read {when}"), &error, WRITE_KINDS),
    }
}

fn script(db: &Database, backups: &Path, outcome: &mut Outcome) {
    let start = db.stats().map(|stats| stats.file_bytes);
    let read = match db.begin_read() {
        Ok(read) => read,
        Err(error) => {
            outcome.note(allowed("begin_read", &error, WRITE_KINDS));
            return;
        }
    };
    let first = match observe_read(&read) {
        Ok(first) => first,
        Err(error) => {
            outcome.note(allowed("a first read", &error, WRITE_KINDS));
            return;
        }
    };
    outcome.note(whole(&first));
    let snapshot = db.snapshot();
    let pinned = match &snapshot {
        Ok(snapshot) => Some(snapshot_bytes(snapshot)),
        Err(error) => {
            outcome.note(allowed("a snapshot", error, WRITE_KINDS));
            None
        }
    };
    for _ in 0..24 {
        outcome.commit(db);
    }
    if let Err(error) = db.compact() {
        outcome.note(allowed("a compaction", &error, WRITE_KINDS));
    }
    outcome.note(held_still(&read, &first, "after a compaction"));
    let backup = backups.join("backup.rhizodb");
    match db.backup_to(&backup) {
        Ok(()) => outcome.note(check_backup(&backup, outcome)),
        Err(error) => outcome.note(allowed("a backup", &error, BACKUP_KINDS)),
    }
    for _ in 0..24 {
        outcome.commit(db);
    }
    if let Err(error) = crate::storage::Storage::checkpoint(db.graph.storage()) {
        outcome.note(allowed(
            "a checkpoint",
            &crate::error::Error::from(error),
            WRITE_KINDS,
        ));
    }
    if let Err(error) = db.compact() {
        outcome.note(allowed("a second compaction", &error, WRITE_KINDS));
    }
    outcome.note(held_still(&read, &first, "after two compactions"));
    if let (Ok(start), Ok(stats), 0) = (&start, db.stats(), outcome.failed)
        && stats.file_bytes > start + 2 * EXTENT_BYTES
    {
        outcome.problems.push(format!(
            "compacting under a held snapshot and read grew the file from {start} to {} bytes",
            stats.file_bytes
        ));
    }
    match (&snapshot, &pinned) {
        (Ok(snapshot), Some(Ok(before))) => match snapshot_bytes(snapshot) {
            Ok(after) if after == *before => {}
            Ok(_) => outcome
                .problems
                .push("a held snapshot changed through compactions".to_owned()),
            Err(error) => outcome.note(allowed("a held snapshot's read", &error, WRITE_KINDS)),
        },
        (_, Some(Err(error))) => {
            outcome.note(allowed("a snapshot's first read", error, WRITE_KINDS));
        }
        _ => {}
    }
    drop(snapshot);
    drop(read);
    for _ in 0..8 {
        outcome.commit(db);
    }
    if let Err(error) = db.compact() {
        outcome.note(allowed("a compaction after release", &error, WRITE_KINDS));
    }
}

fn bounded(db: &Database, what: &str) -> Result<(), String> {
    db.compact()
        .map_err(|error| format!("{what}: compacting failed: {error}"))?;
    let stats = db
        .stats()
        .map_err(|error| format!("{what}: stats failed: {error}"))?;
    let cap = (stats.live_bytes / EXTENT_BYTES + 3) * EXTENT_BYTES;
    if stats.file_bytes > cap || stats.free_extents > 0 {
        return Err(format!(
            "{what}: the file keeps {} bytes and {} free extents for {} live bytes",
            stats.file_bytes, stats.free_extents, stats.live_bytes
        ));
    }
    Ok(())
}

fn recovered(fs: &SimFs, outcome: &Outcome, case: &str) -> Result<(), String> {
    let db = inline(fs).map_err(|error| format!("{case}: reopening failed: {error}"))?;
    consistent(&db).map_err(|problem| format!("{case}: {problem}"))?;
    let found = observe_db(&db).map_err(|error| format!("{case}: reading failed: {error}"))?;
    whole(&found).map_err(|problem| format!("{case}: {problem}"))?;
    if !outcome.reachable().contains(&found.commits) {
        return Err(format!(
            "{case}: {} commits recovered, outside {:?}",
            found.commits,
            outcome.reachable()
        ));
    }
    commit(&db).map_err(|error| format!("{case}: a commit after recovery failed: {error}"))?;
    bounded(&db, case)?;
    consistent(&db).map_err(|problem| format!("{case}: after compacting, {problem}"))
}

fn points(from: u64, total: u64, budget: u64, seed: u64) -> Vec<u64> {
    let span = total - from;
    let stride = (span / budget.max(1)).max(1);
    let mut points: Vec<u64> = (from + seed % stride..total)
        .step_by(stride as usize)
        .collect();
    let mut state = total ^ seed;
    for _ in 0..budget / 4 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        points.push(from + (state >> 33) % span);
    }
    points.sort_unstable();
    points.dedup();
    points
}

fn modes(seeds: u64, salt: u64) -> Vec<Crash> {
    let mut modes = vec![Crash::DropUnsynced, Crash::KeepUnsynced];
    modes.extend((0..seeds).map(|seed| Crash::Reorder {
        seed: salt.wrapping_mul(1_000).wrapping_add(seed),
    }));
    modes
}

#[test]
fn crash_modes_take_any_salt_a_clock_seed_gives() {
    for salt in [0, 1, test_scale::seed(), u64::MAX / 999, u64::MAX] {
        let modes = modes(2, salt);
        assert_eq!(modes.len(), 4);
        assert_ne!(modes[2], modes[3]);
    }
}

fn fail_during_the_script(failure: Failure) {
    let base = base();
    let backups = tempfile::tempdir().unwrap();
    let (opened, total) = {
        let fs = base.fork();
        let db = inline(&fs).unwrap();
        let opened = fs.operations();
        let mut outcome = Outcome::default();
        script(&db, backups.path(), &mut outcome);
        assert!(outcome.problems.is_empty(), "{:?}", outcome.problems);
        assert_eq!(outcome.failed, 0);
        bounded(&db, "without a failure").unwrap();
        (opened, fs.operations())
    };
    let budget = u64::from(test_scale::cases(48)).min(480);
    let seeds = u64::from(test_scale::cases(1)).min(4);
    let seed = test_scale::seed();
    let mut problems = Vec::new();
    for at in points(opened, total, budget, seed) {
        let fs = base.fork();
        let db = inline(&fs).unwrap();
        let directory = tempfile::tempdir().unwrap();
        fs.fail_after(at - fs.operations(), failure);
        let mut outcome = Outcome::default();
        script(&db, directory.path(), &mut outcome);
        let case = format!("{failure:?} at operation {at} of {total}");
        problems.extend(
            outcome
                .problems
                .iter()
                .map(|problem| format!("{case}, live: {problem}")),
        );
        fs.stop_failing();
        drop(db);
        for mode in modes(seeds, at) {
            if let Err(problem) = recovered(&fs.crash(mode), &outcome, &format!("{case}, {mode:?}"))
            {
                problems.push(problem);
            }
        }
    }
    assert!(
        problems.is_empty(),
        "replay with RHIZODB_TEST_SEED={seed}\n{}",
        problems.join("\n")
    );
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn one_failure_while_a_large_file_compacts_under_held_readers_loses_only_its_own_commit() {
    fail_during_the_script(Failure::Once);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_while_a_large_file_compacts_under_held_readers_recovers_a_whole_prefix() {
    fail_during_the_script(Failure::FromThenOn);
}

struct Shared {
    stop: AtomicBool,
    acknowledged: AtomicU64,
    failed: AtomicU64,
    problems: Mutex<Vec<String>>,
}

impl Shared {
    fn note(&self, checked: Result<(), String>) {
        if let Err(problem) = checked {
            self.problems.lock().unwrap().push(problem);
        }
    }
}

fn concurrently(
    fs: &SimFs,
    db: &Arc<Database>,
    backups: &Path,
    fail: Option<(u64, u64)>,
) -> Arc<Shared> {
    let shared = Arc::new(Shared {
        stop: AtomicBool::new(false),
        acknowledged: AtomicU64::new(0),
        failed: AtomicU64::new(0),
        problems: Mutex::new(Vec::new()),
    });
    let mut threads = Vec::new();
    for _ in 0..2 {
        let (db, shared) = (Arc::clone(db), Arc::clone(&shared));
        threads.push(thread::spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) {
                match commit(&db) {
                    Ok(_) => {
                        shared.acknowledged.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(error) => {
                        shared.failed.fetch_add(1, Ordering::Relaxed);
                        shared.note(allowed("a commit", &error, WRITE_KINDS));
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            }
        }));
    }
    {
        let (db, shared) = (Arc::clone(db), Arc::clone(&shared));
        threads.push(thread::spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) {
                if let Err(error) = db.compact() {
                    shared.note(allowed("a compaction", &error, WRITE_KINDS));
                }
                if let Err(error) = crate::storage::Storage::checkpoint(db.graph.storage()) {
                    shared.note(allowed(
                        "a checkpoint",
                        &crate::error::Error::from(error),
                        WRITE_KINDS,
                    ));
                }
                thread::sleep(Duration::from_millis(5));
            }
        }));
    }
    for reader in 0..2_u64 {
        let (db, shared) = (Arc::clone(db), Arc::clone(&shared));
        threads.push(thread::spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) {
                let read = match db.begin_read() {
                    Ok(read) => read,
                    Err(error) => {
                        shared.note(allowed("begin_read", &error, WRITE_KINDS));
                        continue;
                    }
                };
                let first = match observe_read(&read) {
                    Ok(first) => first,
                    Err(error) => {
                        shared.note(allowed("a read", &error, WRITE_KINDS));
                        continue;
                    }
                };
                shared.note(whole(&first));
                for _ in 0..3 {
                    thread::sleep(Duration::from_millis(10 + 15 * reader));
                    shared.note(held_still(&read, &first, "while others commit and compact"));
                }
            }
        }));
    }
    {
        let (db, shared) = (Arc::clone(db), Arc::clone(&shared));
        threads.push(thread::spawn(move || {
            while !shared.stop.load(Ordering::Relaxed) {
                match db.snapshot() {
                    Ok(snapshot) => {
                        let before = snapshot_bytes(&snapshot);
                        thread::sleep(Duration::from_millis(30));
                        match (before, snapshot_bytes(&snapshot)) {
                            (Ok(before), Ok(after)) if before != after => {
                                shared.note(Err("a held snapshot changed its bytes".to_owned()))
                            }
                            (Err(error), _) | (_, Err(error)) => {
                                shared.note(allowed("a snapshot read", &error, WRITE_KINDS));
                            }
                            _ => {}
                        }
                    }
                    Err(error) => shared.note(allowed("a snapshot", &error, WRITE_KINDS)),
                }
            }
        }));
    }
    {
        let (db, shared) = (Arc::clone(db), Arc::clone(&shared));
        let backups = backups.to_path_buf();
        threads.push(thread::spawn(move || {
            let mut taken = 0;
            while !shared.stop.load(Ordering::Relaxed) && taken < 4 {
                let path = backups.join(format!("backup-{taken}.rhizodb"));
                taken += 1;
                let before = shared.acknowledged.load(Ordering::SeqCst);
                match db.backup_to(&path) {
                    Ok(()) => {
                        let after = shared.acknowledged.load(Ordering::SeqCst)
                            + shared.failed.load(Ordering::SeqCst);
                        let found = Database::open(&path)
                            .map_err(|error| format!("a backup opens: {error}"))
                            .and_then(|backup| {
                                consistent(&backup)?;
                                observe_db(&backup).map_err(|error| format!("{error}"))
                            });
                        match found {
                            Ok(found) => {
                                shared.note(whole(&found));
                                if !(BASE + before..=BASE + after).contains(&found.commits) {
                                    shared.note(Err(format!(
                                        "a backup holds {} commits, outside {}..={}",
                                        found.commits,
                                        BASE + before,
                                        BASE + after
                                    )));
                                }
                            }
                            Err(problem) => shared.note(Err(format!("a backup: {problem}"))),
                        }
                    }
                    Err(error) => shared.note(allowed("a backup", &error, BACKUP_KINDS)),
                }
                thread::sleep(Duration::from_millis(20));
            }
        }));
    }
    let mut state = fail.map_or(0, |(_, seed)| seed);
    let deadline = std::time::Instant::now() + Duration::from_millis(1_500);
    let failing_at = fail.map(|(after, _)| after);
    let mut failing = false;
    while std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        if !failing
            && let Some(after) = failing_at
            && shared.acknowledged.load(Ordering::SeqCst) >= after
        {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            fs.fail_after((state >> 33) % 400, Failure::FromThenOn);
            failing = true;
        }
    }
    shared.stop.store(true, Ordering::SeqCst);
    for thread in threads {
        thread.join().unwrap();
    }
    shared
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn writers_readers_snapshots_backups_and_compactions_together_keep_every_oracle() {
    let base = base();
    let fs = base.fork();
    let db = Arc::new(open(&fs, crate::engine::store::CheckpointMode::Background).unwrap());
    let backups = tempfile::tempdir().unwrap();
    let shared = concurrently(&fs, &db, backups.path(), None);
    let problems = shared.problems.lock().unwrap().clone();
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    let found = observe_db(&db).unwrap();
    whole(&found).unwrap();
    assert_eq!(
        found.commits,
        BASE + shared.acknowledged.load(Ordering::SeqCst)
    );
    bounded(&db, "after every holder let go").unwrap();
    consistent(&db).unwrap();
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_power_loss_while_writers_readers_and_compactions_run_together_recovers_a_whole_prefix() {
    let base = base();
    let seed = test_scale::seed();
    let mut problems = Vec::new();
    for round in 0..u64::from(test_scale::cases(6)) {
        let fs = base.fork();
        let db = Arc::new(open(&fs, crate::engine::store::CheckpointMode::Background).unwrap());
        let backups = tempfile::tempdir().unwrap();
        let shared = concurrently(&fs, &db, backups.path(), Some((10, seed ^ round)));
        problems.extend(
            shared
                .problems
                .lock()
                .unwrap()
                .iter()
                .map(|problem| format!("round {round}, live: {problem}")),
        );
        fs.stop_failing();
        drop(db);
        let outcome = Outcome {
            acknowledged: shared.acknowledged.load(Ordering::SeqCst),
            failed: shared.failed.load(Ordering::SeqCst),
            problems: Vec::new(),
        };
        for mode in modes(2, seed ^ round) {
            if let Err(problem) = recovered(
                &fs.crash(mode),
                &outcome,
                &format!("round {round}, {mode:?}"),
            ) {
                problems.push(problem);
            }
        }
    }
    assert!(
        problems.is_empty(),
        "replay with RHIZODB_TEST_SEED={seed}\n{}",
        problems.join("\n")
    );
}

#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    file: u64,
    wal: u64,
    held: u64,
    rss: u64,
    descriptors: u64,
}

fn resident_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status
                .lines()
                .find_map(|line| line.strip_prefix("VmRSS:"))
                .and_then(|kib| {
                    kib.trim()
                        .trim_end_matches(" kB")
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
        })
        .map_or(0, |kib| kib << 10)
}

fn descriptors() -> u64 {
    std::fs::read_dir("/proc/self/fd").map_or(0, |entries| entries.count() as u64)
}

fn steady_rounds(
    db: &Database,
    fs: Option<&SimFs>,
    backups: &Path,
    rounds: u64,
) -> Result<Vec<Sample>, String> {
    let none = Parameters::new();
    db.execute("INSERT (:Counter {n: 0})", &none)
        .map_err(|error| error.to_string())?;
    db.create_property_index("row_seq", IndexTarget::Label("Row"), "seq")
        .map_err(|error| error.to_string())?;
    let mut samples = Vec::new();
    for round in 0..rounds {
        let read = if round.is_multiple_of(2) {
            Some(db.begin_read().map_err(|error| error.to_string())?)
        } else {
            None
        };
        let first = match &read {
            Some(read) => Some(observe_read(read).map_err(|error| error.to_string())?),
            None => None,
        };
        let snapshot = if round.is_multiple_of(3) {
            Some(db.snapshot().map_err(|error| error.to_string())?)
        } else {
            None
        };
        for _ in 0..60 {
            commit(db).map_err(|error| format!("round {round}: {error}"))?;
        }
        churn_labels_properties_and_indexes(db, round)
            .map_err(|error| format!("round {round}: {error}"))?;
        if let Some(snapshot) = &snapshot {
            snapshot_bytes(snapshot).map_err(|error| error.to_string())?;
        }
        if round % 4 == 1 {
            db.compact()
                .map_err(|error| format!("round {round}: {error}"))?;
        }
        if round % 5 == 2 {
            let path = backups.join(format!("soak-{round}.rhizodb"));
            db.backup_to(&path)
                .map_err(|error| format!("round {round}: backup: {error}"))?;
            {
                let backup = Database::open(&path).map_err(|error| error.to_string())?;
                consistent(&backup)?;
                whole(&observe_db(&backup).map_err(|error| error.to_string())?)?;
            }
            std::fs::remove_file(&path).map_err(|error| error.to_string())?;
        }
        if round % 7 == 3 {
            crate::storage::Storage::checkpoint(db.graph.storage())
                .map_err(|error| format!("round {round}: checkpoint: {error}"))?;
        }
        if let (Some(read), Some(first)) = (&read, &first) {
            held_still(read, first, &format!("at the end of round {round}"))?;
        }
        drop(snapshot);
        drop(read);
        if round % 10 == 9 {
            consistent(db).map_err(|problem| format!("round {round}: {problem}"))?;
            whole(&observe_db(db).map_err(|error| error.to_string())?)?;
        }
        let stats = db.stats().map_err(|error| error.to_string())?;
        samples.push(Sample {
            file: stats.file_bytes,
            wal: stats.wal_bytes,
            held: stats.held_bytes,
            rss: resident_bytes().saturating_sub(fs.map_or(0, SimFs::retained)),
            descriptors: descriptors(),
        });
    }
    Ok(samples)
}

fn churn_labels_properties_and_indexes(db: &Database, round: u64) -> Result<(), Error> {
    let k = parameters(&[("k", Value::Integer((round % 7) as i64))]);
    let statements: &[&str] = if round.is_multiple_of(2) {
        &[
            "MATCH (r:Row) WHERE r.seq % 7 = $k SET r:Hot, r.note = 'note ' + toString(r.seq)",
            "MATCH (r:Row) WHERE r.seq % 11 = $k SET r.extra = [r.seq, $k]",
        ]
    } else {
        &[
            "MATCH (r:Hot) WHERE r.seq % 7 = $k REMOVE r:Hot, r.note",
            "MATCH (r:Row) WHERE r.seq % 11 = $k REMOVE r.extra",
        ]
    };
    for statement in statements {
        db.execute(statement, &k)?;
    }
    match round % 6 {
        0 => db.create_keyword_index("row_note", IndexTarget::Label("Row"), &["note"])?,
        3 => {
            db.drop_index("row_note")?;
        }
        _ => {}
    }
    Ok(())
}

fn steady(samples: &[Sample], what: &str) -> Result<(), String> {
    let third = samples.len() / 3;
    let (middle, last) = (&samples[third..2 * third], &samples[2 * third..]);
    let peak = |window: &[Sample], of: fn(&Sample) -> u64| window.iter().map(of).max().unwrap_or(0);
    let mut problems = Vec::new();
    for (name, of, slack) in [
        (
            "file bytes",
            (|s: &Sample| s.file) as fn(&Sample) -> u64,
            2 * EXTENT_BYTES,
        ),
        ("log bytes", |s: &Sample| s.wal, 2 << 20),
        ("held bytes", |s: &Sample| s.held, 2 * EXTENT_BYTES),
        ("resident bytes", |s: &Sample| s.rss, 48 << 20),
        ("descriptors", |s: &Sample| s.descriptors, 0),
    ] {
        let (before, after) = (peak(middle, of), peak(last, of));
        if after > before + before / 10 + slack {
            problems.push(format!("{name} grew from a peak of {before} to {after}"));
        }
    }
    eprintln!(
        "{what}: middle peak {:?}, last peak {:?}",
        middle.iter().max_by_key(|s| s.file),
        last.iter().max_by_key(|s| s.file)
    );
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("{what}: {}", problems.join("; ")))
    }
}

const ALONE_ENV: &str = "RHIZODB_STEADY_WORKLOAD";

// ast-grep-ignore
// The samples count the memory and descriptors of the whole process, which any test beside the workload moves, so the workload runs again in a child process that holds it alone.
fn alone(test: &str) -> bool {
    if std::env::var(ALONE_ENV).is_ok_and(|name| name == test) {
        return true;
    }
    let name = format!("{}::{test}", module_path!());
    let name = name.strip_prefix("rhizodb::").unwrap_or(&name);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            name,
            "--exact",
            "--include-ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(ALONE_ENV, test)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = stderr.lines().rev().take(15).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    assert!(
        output.status.success(),
        "{test} ended with {}:\n{}",
        output.status,
        tail.join("\n")
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(" 1 passed;"),
        "{test} ran no test under the name {name}:\n{stdout}"
    );
    false
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_steady_workload_on_a_simulated_volume_keeps_its_file_and_memory_bounded() {
    if !alone("a_steady_workload_on_a_simulated_volume_keeps_its_file_and_memory_bounded") {
        return;
    }
    let fs = SimFs::new();
    let db = open(&fs, crate::engine::store::CheckpointMode::Background).unwrap();
    let backups = tempfile::tempdir().unwrap();
    let samples = steady_rounds(
        &db,
        Some(&fs),
        backups.path(),
        u64::from(test_scale::cases(90)),
    )
    .unwrap();
    steady(&samples, "on a simulated volume").unwrap();
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_steady_workload_on_a_file_keeps_its_file_memory_and_descriptors_bounded() {
    if !alone("a_steady_workload_on_a_file_keeps_its_file_memory_and_descriptors_bounded") {
        return;
    }
    let directory = tempfile::tempdir().unwrap();
    let db = OpenOptions::new()
        .cache_bytes(FEW_PAGES)
        .open(directory.path().join("soak.rhizodb"))
        .unwrap();
    let samples = steady_rounds(
        &db,
        None,
        directory.path(),
        u64::from(test_scale::cases(90)),
    )
    .unwrap();
    steady(&samples, "on a file").unwrap();
}

#[test]
fn rewriting_large_values_node_by_node_keeps_one_copy_of_each_through_a_compaction() {
    const NODES: i64 = 64;
    const VALUE: usize = 64 << 10;
    let fs = SimFs::new();
    let db = inline(&fs).unwrap();
    let text = |round: u8, node: i64| {
        Value::String(format!("{round}:{node}:{}", "v".repeat(VALUE))[..VALUE].to_owned())
    };
    for node in 0..NODES {
        db.execute(
            "INSERT (:B {i: $i, v: $v})",
            &parameters(&[("i", Value::Integer(node)), ("v", text(0, node))]),
        )
        .unwrap();
    }
    db.compact().unwrap();
    let loaded = db.stats().unwrap().live_bytes;
    for round in 1..=2 {
        for node in 0..NODES {
            db.execute(
                "MATCH (b:B {i: $i}) SET b.v = $v",
                &parameters(&[("i", Value::Integer(node)), ("v", text(round, node))]),
            )
            .unwrap();
        }
        db.compact().unwrap();
        let live = db.stats().unwrap().live_bytes;
        let held = db
            .execute(
                "MATCH (b:B) RETURN sum(size(b.v)) AS held",
                &Parameters::new(),
            )
            .unwrap();
        assert_eq!(
            held.rows()[0][0],
            Value::Integer(NODES * VALUE as i64),
            "round {round}"
        );
        assert!(
            live <= loaded + loaded / 16,
            "round {round}: {live} live bytes after rewriting values that took {loaded}"
        );
    }
    db.check().unwrap();
}

#[test]
fn values_a_little_longer_than_a_part_take_close_to_their_size_after_a_compaction() {
    const NODES: i64 = 2000;
    let live = |length: usize| {
        let fs = SimFs::new();
        let db = inline(&fs).unwrap();
        let values: Vec<Value> = (0..NODES)
            .map(|node| {
                Value::String(format!("{node}:{}", "v".repeat(length))[..length].to_owned())
            })
            .collect();
        db.execute(
            "UNWIND $values AS v INSERT (:B {v: v})",
            &parameters(&[("values", Value::List(values))]),
        )
        .unwrap();
        db.compact().unwrap();
        db.check().unwrap();
        db.stats().unwrap().live_bytes
    };
    let bare = live(8);
    for length in [1500, 4096] {
        let held = live(length) - bare;
        let values = NODES as u64 * length as u64;
        assert!(
            held * 5 <= values * 7,
            "{held} live bytes for {values} bytes of values of {length} bytes"
        );
    }
}
