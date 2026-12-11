use super::*;
use crate::engine::store::CheckpointMode;
use crate::result::Value;

const MIB: u64 = 1 << 20;

fn in_memory(options: OpenOptions) -> Database {
    let mut options = options;
    options.engine.checkpoint = CheckpointMode::Inline;
    options.in_memory().unwrap()
}

fn commit(db: &Database, bytes: usize) {
    let mut parameters = Parameters::new();
    parameters.insert("s", Value::String("x".repeat(bytes)));
    db.execute("INSERT (:N {s: $s})", &parameters).unwrap();
}

fn peak_log(db: &Database, commits: usize, bytes: usize) -> u64 {
    (0..commits)
        .map(|_| {
            commit(db, bytes);
            db.stats().unwrap().wal_bytes
        })
        .max()
        .unwrap()
}

#[test]
fn the_log_size_that_starts_a_checkpoint_bounds_the_log() {
    let limit = 2 * MIB;
    let db = in_memory(OpenOptions::new().checkpoint_log_bytes(limit));
    let peak = peak_log(&db, 2000, 16);
    assert!(peak <= limit + MIB + MIB / 8, "{peak} bytes of log");
    let db = in_memory(OpenOptions::new());
    assert!(peak_log(&db, 2000, 16) > 4 * limit);
}

#[test]
fn the_memtable_size_that_starts_a_checkpoint_bounds_the_log_it_outlives() {
    let limit = 2 * MIB;
    let log = OpenOptions::new().checkpoint_log_bytes(32 * MIB);
    let db = in_memory(log.clone().memtable_bytes(limit as usize));
    let peak = peak_log(&db, 200, 64 << 10);
    assert!(peak <= 3 * limit, "{peak} bytes of log");
    assert!(peak_log(&in_memory(log), 200, 64 << 10) > 4 * limit);
}

#[test]
fn a_log_size_below_the_floor_acts_as_the_floor() {
    let db = in_memory(OpenOptions::new().checkpoint_log_bytes(0));
    let file = db.stats().unwrap().file_bytes;
    for _ in 0..200 {
        commit(&db, 16);
    }
    assert_eq!(db.stats().unwrap().file_bytes, file);
    for _ in 0..100 {
        commit(&db, 16);
    }
    assert_ne!(db.stats().unwrap().file_bytes, file);
}

#[test]
fn a_memtable_size_below_the_floor_acts_as_the_floor() {
    let db = in_memory(OpenOptions::new().memtable_bytes(0));
    let file = db.stats().unwrap().file_bytes;
    for _ in 0..8 {
        commit(&db, 64 << 10);
    }
    assert_eq!(db.stats().unwrap().file_bytes, file);
    for _ in 0..10 {
        commit(&db, 64 << 10);
    }
    assert_ne!(db.stats().unwrap().file_bytes, file);
}

#[test]
fn a_small_log_keeps_segments_of_at_least_a_mebibyte() {
    let default = EngineOptions::default();
    for limit in [0, MIB, 4 * MIB, 16 * MIB] {
        assert_eq!(default.with_log_limit(limit).segment_target, MIB);
    }
    assert_eq!(default.with_log_limit(64 * MIB).segment_target, 4 * MIB);
}

#[test]
fn the_default_log_size_keeps_the_default_segments() {
    let default = EngineOptions::default();
    let tuned = default.with_log_limit(default.wal_limit);
    assert_eq!(tuned.segment_target, default.segment_target);
    assert_eq!(tuned.wal_limit, default.wal_limit);
}
