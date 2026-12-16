use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::*;
use crate::engine::block_file::BlockSize;
use crate::engine::layout::BLOCK;
use crate::engine::layout::WAL_BLOCK;
use crate::engine::sim_fs::Failure;
use crate::engine::sim_fs::SimFs;
use crate::engine::store::Engine;
use crate::engine::store::EngineOptions;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use std::sync::mpsc;
use std::time::Instant;

const NAME: &str = "graph.rhizo";

fn written(items: u8) -> SimFs {
    let fs = SimFs::new();
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let mut write = engine.begin_write().unwrap();
    for item in 0..items {
        write.put(Table::Nodes, &[item], &[item]).unwrap();
    }
    write.commit().unwrap();
    engine.close().unwrap();
    fs
}

fn reader(fs: &SimFs, build: u64) -> Result<Engine<SimFs>, EngineError> {
    let options = EngineOptions {
        build,
        ..EngineOptions::default()
    };
    Engine::open_read_only(Arc::new(fs.clone()), NAME, options)
}

fn kind(error: EngineError) -> ErrorKind {
    StorageError::from(error).kind()
}

fn items(engine: &Engine<SimFs>) -> usize {
    let read = engine.begin_read().unwrap();
    (0..=u8::MAX)
        .filter(|item| read.get(Table::Nodes, &[*item]).unwrap().is_some())
        .count()
}

#[test]
fn read_only_processes_share_a_session_each_in_a_slot_of_its_own() {
    let fs = written(3);
    let first = reader(&fs, 0).unwrap();
    let second = reader(&fs, 0).unwrap();
    assert_eq!(first.session_slot(), Some(0));
    assert_eq!(second.session_slot(), Some(1));
    assert_eq!((items(&first), items(&second)), (3, 3));
    assert!(fs.names().unwrap().contains(&side_name(NAME)));
}

#[test]
fn a_session_keeps_out_an_exclusive_open_until_its_last_process_closes() {
    let fs = written(1);
    let first = reader(&fs, 0).unwrap();
    let second = reader(&fs, 0).unwrap();
    let refused = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::DatabaseAlreadyOpen);
    drop(first);
    let refused = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::DatabaseAlreadyOpen);
    drop(second);
    Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
}

#[test]
fn a_read_only_open_waits_for_nothing_while_an_exclusive_open_holds_the_file_and_fails() {
    let fs = written(1);
    let _writer = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    assert_eq!(
        kind(reader(&fs, 0).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
}

#[test]
fn the_slot_of_a_closed_process_is_free_for_the_next_one() {
    let fs = written(1);
    let first = reader(&fs, 0).unwrap();
    let second = reader(&fs, 0).unwrap();
    drop(first);
    let third = reader(&fs, 0).unwrap();
    assert_eq!(third.session_slot(), Some(0));
    assert_eq!(second.session_slot(), Some(1));
}

#[test]
fn a_process_of_another_build_fails_to_join() {
    let fs = written(1);
    let _first = reader(&fs, 7).unwrap();
    let refused = reader(&fs, 8).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::DatabaseAlreadyOpen);
    let _same = reader(&fs, 7).unwrap();
}

#[test]
fn a_new_session_takes_any_build_once_the_last_one_closed() {
    let fs = written(1);
    drop(reader(&fs, 7).unwrap());
    let _other = reader(&fs, 8).unwrap();
}

#[test]
fn an_open_finding_every_slot_taken_fails_with_its_own_kind() {
    let fs = written(1);
    let held: Vec<_> = (0..SLOTS).map(|_| reader(&fs, 0).unwrap()).collect();
    assert_eq!(
        kind(reader(&fs, 0).unwrap_err()),
        ErrorKind::TooManyProcesses
    );
    drop(held);
    reader(&fs, 0).unwrap();
}

#[test]
fn a_read_only_open_where_no_side_file_can_be_made_opens_alone_and_keeps_writers_out() {
    let fs = written(2);
    fs.refuse_side_files();
    let alone = reader(&fs, 0).unwrap();
    assert_eq!(alone.session_slot(), None);
    assert_eq!(items(&alone), 2);
    assert!(!fs.names().unwrap().contains(&side_name(NAME)));
    let refused = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::DatabaseAlreadyOpen);
    assert_eq!(reader(&fs, 0).unwrap().session_slot(), None);
}

#[test]
fn an_open_that_elects_itself_holds_back_every_other_until_it_finishes() {
    let fs = written(1);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    assert!(elected.is_first());
    let waiting = {
        let fs = fs.clone();
        thread::spawn(move || reader(&fs, 0).map(|engine| engine.session_slot()))
    };
    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiting.is_finished(),
        "joined while the first process got ready"
    );
    let identity = Identity {
        build: 0,
        database_id: crate::engine::store::read_header(&file)
            .unwrap()
            .0
            .database_id,
        file: file.identity().unwrap(),
    };
    let session = elected.finish(&file, identity, 1).unwrap();
    assert_eq!(session.slot(), 0);
    thread::sleep(Duration::from_millis(100));
    assert!(
        !waiting.is_finished(),
        "joined before the first process published"
    );
    session.publish_header(&crate::engine::store::read_header(&file).unwrap().0);
    session.ready().unwrap();
    assert_eq!(waiting.join().unwrap().unwrap(), Some(1));
}

#[test]
fn an_open_that_died_while_it_got_ready_leaves_the_next_one_first() {
    let fs = written(1);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    drop(elected);
    drop(file);
    let next = reader(&fs, 0).unwrap();
    assert_eq!(next.session_slot(), Some(0));
    assert_eq!(items(&next), 1);
}

#[test]
fn a_slot_is_dead_once_its_process_is_gone_and_never_while_it_lives() {
    let fs = written(1);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    let identity = Identity {
        build: 0,
        database_id: crate::engine::store::read_header(&file)
            .unwrap()
            .0
            .database_id,
        file: file.identity().unwrap(),
    };
    let watcher = elected.finish(&file, identity, 4).unwrap();
    watcher.publish_header(&crate::engine::store::read_header(&file).unwrap().0);
    watcher.ready().unwrap();
    let other = reader(&fs, 0).unwrap();
    let slot = other.session_slot().unwrap();
    assert!(!watcher.slot_is_dead(slot).unwrap());
    assert!(!watcher.slot_is_dead(watcher.slot()).unwrap());
    assert_ne!(watcher.slot_generation(slot), 0);
    drop(other);
    assert!(watcher.slot_is_dead(slot).unwrap());
    assert_eq!(watcher.slot_generation(slot), 0);
    assert_eq!(watcher.slot_generation(watcher.slot()), 4);
}

fn churning() -> EngineOptions {
    EngineOptions {
        segment_target: 4096,
        memtable_limit: 2048,
        wal_limit: 16_384,
        checkpoint: crate::engine::store::CheckpointMode::Inline,
        cache_bytes: 32 * BLOCK,
        reclaim_slack: 0,
        stage_floor: 8,
        ..EngineOptions::default()
    }
}

fn writer(fs: &SimFs, options: EngineOptions) -> Result<Engine<SimFs>, EngineError> {
    Engine::open_shared(Arc::new(fs.clone()), NAME, options)
}

fn put_round(engine: &Engine<SimFs>, round: u64, keys: u64) {
    let mut write = engine.begin_write().unwrap();
    for key in 0..keys {
        write
            .put(Table::Nodes, &key.to_be_bytes(), &[round as u8; 200])
            .unwrap();
    }
    write.commit().unwrap();
}

fn round_seen(engine: &Engine<SimFs>, keys: u64) -> u8 {
    round_in(&engine.begin_read().unwrap(), keys)
}

fn round_in(read: &impl ReadTransaction, keys: u64) -> u8 {
    let values: Vec<u8> = (0..keys)
        .map(|key| read.get(Table::Nodes, &key.to_be_bytes()).unwrap().unwrap()[0])
        .collect();
    assert!(
        values.iter().all(|value| *value == values[0]),
        "a torn round: {values:?}"
    );
    values[0]
}

#[test]
fn a_reader_that_joins_a_writer_reads_every_commit_made_before_it_joined() {
    let fs = SimFs::new();
    let writer = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&writer, 1, 8);
    let first = reader(&fs, 0).unwrap();
    let before = first.begin_read().unwrap();
    assert_eq!(round_in(&before, 8), 1);
    put_round(&writer, 2, 8);
    assert_eq!(round_in(&before, 8), 1);
    assert_eq!(round_seen(&reader(&fs, 0).unwrap(), 8), 2);
}

#[test]
fn a_writer_joins_readers_and_its_commits_reach_the_readers_that_join_after() {
    let fs = written(0);
    let early = reader(&fs, 0).unwrap();
    let writer = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&writer, 3, 4);
    assert_eq!(items(&early), 0);
    assert_eq!(round_seen(&reader(&fs, 0).unwrap(), 4), 3);
}

#[test]
fn a_session_takes_a_second_writer_and_keeps_out_an_exclusive_open() {
    let fs = SimFs::new();
    let first = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&first, 1, 4);
    let second = writer(&fs, EngineOptions::default()).unwrap();
    assert_eq!(round_seen(&second, 4), 1);
    put_round(&second, 2, 4);
    first.catch_up().unwrap();
    assert_eq!(round_seen(&first, 4), 2);
    put_round(&first, 3, 4);
    second.catch_up().unwrap();
    assert_eq!(round_seen(&second, 4), 3);
    let error = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(error), ErrorKind::DatabaseAlreadyOpen);
}

#[test]
fn checkpoints_reuse_no_block_that_a_reader_in_another_process_still_reads() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    let held = reader(&fs, 0).unwrap();
    let read = held.begin_read().unwrap();
    for round in 2..60 {
        put_round(&writer, round, 64);
        assert_eq!(round_in(&read, 64), 1, "after round {round}");
    }
    drop(read);
    drop(held);
    for round in 60..80 {
        put_round(&writer, round, 64);
    }
    assert_eq!(round_seen(&reader(&fs, 0).unwrap(), 64), 79);
    writer.check().unwrap();
}

#[test]
fn a_writer_that_closes_beside_readers_leaves_its_log_to_the_next_writer() {
    let fs = SimFs::new();
    let first = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&first, 1, 8);
    let held = reader(&fs, 0).unwrap();
    let read = held.begin_read().unwrap();
    put_round(&first, 2, 8);
    first.close().unwrap();
    assert_eq!(round_in(&read, 8), 1);
    drop(read);
    let next = writer(&fs, EngineOptions::default()).unwrap();
    assert_eq!(round_seen(&next, 8), 2);
    put_round(&next, 3, 8);
    drop(held);
    next.close().unwrap();
    let alone = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    assert_eq!(round_seen(&alone, 8), 3);
    assert!(alone.header().clean || alone.check().is_ok());
}

#[test]
fn readers_that_join_while_a_writer_checkpoints_each_read_one_whole_round() {
    let fs = SimFs::new();
    let writer = Arc::new(writer(&fs, churning()).unwrap());
    put_round(&writer, 0, 32);
    let writing = {
        let writer = Arc::clone(&writer);
        thread::spawn(move || {
            for round in 1..120 {
                put_round(&writer, round, 32);
            }
        })
    };
    let mut seen = Vec::new();
    while !writing.is_finished() {
        let joined = reader(&fs, 0).unwrap();
        seen.push(round_seen(&joined, 32));
    }
    writing.join().unwrap();
    assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
    assert_eq!(round_seen(&reader(&fs, 0).unwrap(), 32), 119);
}

#[test]
fn a_reader_catches_up_with_commits_and_checkpoints_and_adopts_the_newest_tree() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    let follower = reader(&fs, 0).unwrap();
    let joined_at = follower.header().generation;
    for round in 2..40 {
        put_round(&writer, round, 64);
        follower.catch_up().unwrap();
        assert!(!follower.is_behind());
        assert_eq!(round_seen(&follower, 64), round as u8);
    }
    assert!(
        follower.header().generation > joined_at,
        "never adopted a checkpoint"
    );
    writer.check().unwrap();
    follower.check().unwrap();
}

#[test]
fn a_reader_that_fell_behind_a_released_log_adopts_the_checkpoint_that_released_it() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    let follower = reader(&fs, 0).unwrap();
    for round in 2..40 {
        put_round(&writer, round, 64);
    }
    writer.checkpoint().unwrap();
    put_round(&writer, 40, 64);
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 64), 40);
}

#[test]
fn a_reader_holding_an_old_tree_across_catch_ups_keeps_reading_it_whole() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    let follower = reader(&fs, 0).unwrap();
    let held = follower.begin_read().unwrap();
    for round in 2..40 {
        put_round(&writer, round, 64);
        follower.catch_up().unwrap();
        let values: Vec<u8> = (0..64u64)
            .map(|key| held.get(Table::Nodes, &key.to_be_bytes()).unwrap().unwrap()[0])
            .collect();
        assert!(
            values.iter().all(|value| *value == 1),
            "round {round}: {values:?}"
        );
    }
    drop(held);
    put_round(&writer, 40, 64);
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 64), 40);
}

#[test]
fn a_reader_catching_up_while_a_writer_checkpoints_reads_whole_rounds_that_never_go_back() {
    let fs = SimFs::new();
    let writer = Arc::new(writer(&fs, churning()).unwrap());
    put_round(&writer, 0, 32);
    let follower = reader(&fs, 0).unwrap();
    let writing = {
        let writer = Arc::clone(&writer);
        thread::spawn(move || {
            for round in 1..150 {
                put_round(&writer, round, 32);
            }
        })
    };
    let mut last = 0;
    let mut held = Vec::new();
    while !writing.is_finished() {
        follower.catch_up().unwrap();
        let seen = round_seen(&follower, 32);
        assert!(seen >= last, "went back from {last} to {seen}");
        last = seen;
        held.push(follower.begin_read().unwrap());
        if held.len() > 4 {
            held.remove(0);
        }
    }
    writing.join().unwrap();
    drop(held);
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 32), 149);
    writer.check().unwrap();
}

#[test]
fn a_writer_keeps_the_log_after_the_checkpoint_a_reader_in_another_process_pins() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    writer.checkpoint().unwrap();
    let follower = reader(&fs, 0).unwrap();
    let pinned_at = follower.header().checkpoint_lsn;
    let pin = follower.pin().unwrap();
    for round in 2..30 {
        put_round(&writer, round, 64);
    }
    writer.checkpoint().unwrap();
    assert!(
        writer.log_start() <= pinned_at + 1,
        "the log a pin needs is gone"
    );
    drop(pin);
    follower.catch_up().unwrap();
    let _idle = follower.hold_catch_up();
    put_round(&writer, 30, 64);
    writer.checkpoint().unwrap();
    assert!(
        writer.log_start() > pinned_at + 1,
        "the log stayed after the pin went"
    );
}

#[test]
fn a_writer_that_joins_readers_of_an_unclean_file_recovers_it_and_the_readers_follow() {
    let fs = SimFs::new();
    let first = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    put_round(&first, 1, 16);
    let crashed = fs.crash(crate::engine::sim_fs::Crash::KeepUnsynced);
    drop(first);
    let early = reader(&crashed, 0).unwrap();
    assert_eq!(round_seen(&early, 16), 1);
    let writer = writer(&crashed, churning()).unwrap();
    assert!(writer.header().clean || writer.header().checkpoint_lsn > 0);
    put_round(&writer, 2, 16);
    early.catch_up().unwrap();
    assert_eq!(round_seen(&early, 16), 2);
    assert_eq!(round_seen(&reader(&crashed, 0).unwrap(), 16), 2);
}

#[test]
fn a_read_only_open_where_side_files_cannot_be_shared_opens_alone_and_leaves_none() {
    let fs = written(2);
    fs.refuse_side_sharing();
    let first = reader(&fs, 0).unwrap();
    assert_eq!(first.session_slot(), None);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "left a side file"
    );
    let second = reader(&fs, 0).unwrap();
    assert_eq!((items(&first), items(&second)), (2, 2));
}

#[test]
fn a_read_only_open_where_side_files_cannot_reserve_blocks_opens_alone_and_leaves_none() {
    let fs = written(2);
    fs.refuse_side_blocks();
    let first = reader(&fs, 0).unwrap();
    assert_eq!(first.session_slot(), None);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "left a side file"
    );
    let second = reader(&fs, 0).unwrap();
    assert_eq!(second.session_slot(), None);
    assert_eq!((items(&first), items(&second)), (2, 2));
}

#[test]
fn a_writer_where_side_files_cannot_reserve_blocks_is_refused_and_leaves_none() {
    let fs = written(1);
    fs.refuse_side_blocks();
    let refused = writer(&fs, EngineOptions::default()).unwrap_err();
    assert!(
        matches!(&refused, EngineError::Io(error) if error.kind() == io::ErrorKind::Unsupported),
        "{refused:?}"
    );
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "left a side file"
    );
    assert_eq!(items(&reader(&fs, 0).unwrap()), 1);
}

#[test]
fn a_writer_where_the_directory_refuses_side_files_fails_as_storage_and_leaves_none() {
    let fs = written(1);
    fs.refuse_side_files();
    let refused = writer(&fs, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::Storage);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "left a side file"
    );
    assert_eq!(items(&reader(&fs, 0).unwrap()), 1);
}

#[test]
fn a_read_only_open_beside_a_side_file_that_cannot_be_shared_refuses_the_file() {
    let fs = written(1);
    fs.create(
        &side_name(NAME),
        crate::engine::store::block_size().unwrap(),
    )
    .unwrap();
    fs.refuse_side_sharing();
    assert_eq!(
        kind(reader(&fs, 0).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
}

#[test]
fn the_last_process_of_a_session_removes_the_side_file() {
    let fs = written(1);
    let first = reader(&fs, 0).unwrap();
    let second = reader(&fs, 0).unwrap();
    drop(first);
    assert!(fs.names().unwrap().contains(&side_name(NAME)));
    drop(second);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "the side file stayed"
    );
    assert_eq!(reader(&fs, 0).unwrap().session_slot(), Some(0));
}

#[test]
fn an_exclusive_open_removes_the_side_file_a_crashed_session_left_and_a_racing_open_moves_on() {
    let fs = written(1);
    let member = reader(&fs, 0).unwrap();
    let crashed = fs.crash(crate::engine::sim_fs::Crash::KeepUnsynced);
    drop(member);
    assert!(crashed.names().unwrap().contains(&side_name(NAME)));
    let racing = crashed.open_side(&side_name(NAME)).unwrap();
    let alone = Engine::open(Arc::new(crashed.clone()), NAME, EngineOptions::default()).unwrap();
    assert!(!crashed.names().unwrap().contains(&side_name(NAME)));
    assert!(!racing.is_named().unwrap());
    assert_eq!(
        kind(reader(&crashed, 0).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
    alone.close().unwrap();
    let next = reader(&crashed, 0).unwrap();
    assert_eq!((next.session_slot(), items(&next)), (Some(0), 1));
}

#[test]
fn an_exclusive_open_leaves_a_side_file_whose_gate_or_session_lock_another_process_holds() {
    for (at, kind) in [
        (SideLock::Gate, Lock::Exclusive),
        (SideLock::Session, Lock::Shared),
    ] {
        let fs = written(1);
        let holder = fs.create_side(&side_name(NAME)).unwrap();
        holder.lock(at, kind).unwrap();
        let alone = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
        assert!(
            fs.names().unwrap().contains(&side_name(NAME)),
            "{at:?} held, the side file went"
        );
        alone.close().unwrap();
        holder.unlock(at).unwrap();
        drop(holder);
        Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default())
            .unwrap()
            .close()
            .unwrap();
        assert!(!fs.names().unwrap().contains(&side_name(NAME)));
    }
}

#[test]
#[cfg(unix)]
fn removing_a_left_side_file_spares_one_made_at_the_path_after_it_was_opened() {
    let directory = tempfile::tempdir().unwrap();
    let fs = crate::engine::os_fs::OsFs::new(directory.path());
    drop(fs.create_side(&side_name(NAME)).unwrap());
    let (made, took) = mpsc::channel();
    let replacing = crate::engine::os_fs::OsFs::new(directory.path());
    crate::engine::crash_point::die_at(Some((
        "left-side-opened",
        1,
        Box::new(move || {
            replacing
                .open_side(&side_name(NAME))
                .unwrap()
                .unlink()
                .unwrap();
            let fresh = replacing.create_side(&side_name(NAME)).unwrap();
            fresh.lock(SideLock::Gate, Lock::Exclusive).unwrap();
            made.send(fresh).unwrap();
        }),
    )));
    remove_left_side(&fs, NAME);
    crate::engine::crash_point::die_at(None);
    let fresh = took.recv().unwrap();
    assert!(
        fresh.is_named().unwrap(),
        "the side file made after the left one was opened went"
    );
}

#[test]
fn an_open_holding_a_side_file_the_last_process_removed_opens_the_new_one() {
    let fs = written(1);
    let early = fs.open_side(&side_name(NAME));
    assert!(early.is_err(), "no side file before any open");
    let first = reader(&fs, 0).unwrap();
    let stale = fs.open_side(&side_name(NAME)).unwrap();
    drop(first);
    assert!(!stale.is_named().unwrap());
    let next = reader(&fs, 0).unwrap();
    let held = fs.open_side(&side_name(NAME)).unwrap();
    assert!(held.is_named().unwrap());
    assert_eq!(next.session_slot(), Some(0));
}

#[test]
fn a_process_whose_database_file_differs_fails_to_join() {
    let fs = written(1);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let _first = reader(&fs, 0).unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    let identity = Identity {
        build: 0,
        database_id: crate::engine::store::read_header(&file)
            .unwrap()
            .0
            .database_id,
        file: (0, u128::MAX),
    };
    let error = elected.finish(&file, identity, 1).unwrap_err();
    assert_eq!(kind(error), ErrorKind::DatabaseAlreadyOpen);
}

#[test]
fn a_writer_that_takes_over_reuses_no_block_a_reader_of_the_writer_before_it_reads() {
    let fs = SimFs::new();
    let first = writer(&fs, churning()).unwrap();
    put_round(&first, 1, 1024);
    first.checkpoint().unwrap();
    let options = EngineOptions {
        cache_bytes: 4 * BLOCK,
        ..EngineOptions::default()
    };
    let held = Engine::open_read_only(Arc::new(fs.clone()), NAME, options).unwrap();
    let read = held.begin_read().unwrap();
    for round in 2..30 {
        put_round(&first, round, 1024);
    }
    first.close().unwrap();
    let second = writer(&fs, churning()).unwrap();
    for round in 30..90 {
        put_round(&second, round, 1024);
        if round % 10 == 0 {
            second.compact().unwrap();
        }
    }
    assert_eq!(round_in(&read, 1024), 1);
    drop(read);
    held.check().unwrap();
}

fn put_odd(engine: &Engine<SimFs>, round: u64, keys: u64) {
    let mut write = engine.begin_write().unwrap();
    for key in (1..keys).step_by(2) {
        write
            .put(Table::Nodes, &key.to_be_bytes(), &[round as u8; 200])
            .unwrap();
    }
    write.commit().unwrap();
}

fn evens_from_the_tree(read: &impl ReadTransaction, keys: u64) {
    for key in (0..keys).step_by(2) {
        let value = read.get(Table::Nodes, &key.to_be_bytes()).unwrap().unwrap();
        assert_eq!(value[0], 1, "key {key} lost the value only the tree holds");
    }
}

#[test]
fn a_reader_that_joins_while_a_stage_chose_its_space_reads_its_tree_whole() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 1024);
    writer.checkpoint().unwrap();
    put_odd(&writer, 2, 1024);
    writer.checkpoint().unwrap();
    let joined = std::rc::Rc::new(std::cell::RefCell::new(None));
    {
        let joined = std::rc::Rc::clone(&joined);
        let fs = fs.clone();
        crate::engine::store::STAGE_PLACED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let engine = Box::leak(Box::new(reader(&fs, 0).unwrap()));
                *joined.borrow_mut() = Some(engine.begin_read().unwrap());
            }));
        });
    }
    for round in 3..60 {
        put_odd(&writer, round, 1024);
    }
    let joined = joined
        .borrow_mut()
        .take()
        .expect("no checkpoint ran in stages");
    writer.compact().unwrap();
    evens_from_the_tree(&joined, 1024);
}

#[test]
fn a_fallback_open_refuses_a_file_that_a_session_holds_elsewhere() {
    let fs = written(1);
    let _member = reader(&fs, 0).unwrap();
    fs.refuse_side_sharing();
    assert_eq!(
        kind(reader(&fs, 0).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
}

#[test]
fn no_second_session_starts_over_a_file_that_a_session_through_another_name_holds() {
    let fs = written(1);
    let _member = reader(&fs, 0).unwrap();
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    fs.rename(&side_name(NAME), "elsewhere-shm").unwrap();
    match join(&fs, NAME, &file) {
        Err(error) => assert_eq!(kind(error), ErrorKind::DatabaseAlreadyOpen),
        Ok(Joined::Alone { .. } | Joined::SideRefused) => {}
        Ok(Joined::Session(_)) => panic!("a second session started over one file"),
    }
}

fn file_blocks(fs: &SimFs) -> u64 {
    fs.open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap()
        .block_count()
        .unwrap()
}

fn churn_in_batches(fs: &SimFs, writer: &Engine<SimFs>) {
    for batch in 0..10u64 {
        for round in 0..20 {
            put_round(writer, batch * 20 + round, 256);
        }
        thread::sleep(Duration::from_millis(250));
    }
    writer.compact().unwrap();
    let _ = fs;
}

#[test]
fn an_idle_reader_adopts_checkpoints_on_its_own_so_the_file_stays_bounded() {
    let alone = SimFs::new();
    let writer_alone = writer(&alone, churning()).unwrap();
    churn_in_batches(&alone, &writer_alone);
    let baseline = file_blocks(&alone);
    let fs = SimFs::new();
    let busy = writer(&fs, churning()).unwrap();
    put_round(&busy, 0, 256);
    let idle = reader(&fs, 0).unwrap();
    let joined_at = idle.header().generation;
    churn_in_batches(&fs, &busy);
    let grown = file_blocks(&fs);
    assert!(
        idle.header().generation > joined_at,
        "the idle reader never adopted a checkpoint"
    );
    assert!(
        grown <= baseline * 2 + 2048,
        "an idle reader grew the file to {grown} blocks against {baseline} alone"
    );
}

#[test]
fn adopting_a_checkpoint_keeps_every_commit_after_it_and_needs_no_released_log() {
    let fs = SimFs::new();
    let writer = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&writer, 1, 16);
    let follower = reader(&fs, 0).unwrap();
    let joined_at = follower.header().generation;
    writer.checkpoint_keeping_log().unwrap();
    put_round(&writer, 2, 16);
    follower.catch_up().unwrap();
    assert!(
        follower.header().generation > joined_at,
        "a caught-up reader did not adopt a checkpoint whose log is still there"
    );
    assert_eq!(
        round_seen(&follower, 16),
        2,
        "the commit after the checkpoint is gone"
    );
}

#[test]
fn a_reader_adopting_while_a_checkpoint_runs_in_stages_reads_one_whole_round() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 1024);
    writer.checkpoint().unwrap();
    let follower = std::rc::Rc::new(reader(&fs, 0).unwrap());
    for round in 2..30 {
        put_round(&writer, round, 1024);
    }
    let ran = std::rc::Rc::new(std::cell::Cell::new(false));
    {
        let follower = std::rc::Rc::clone(&follower);
        let ran = std::rc::Rc::clone(&ran);
        crate::engine::store::STAGE_PLACED.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let during = std::rc::Rc::clone(&follower);
                crate::engine::store::ADOPTED.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        round_seen(&during, 1024);
                    }));
                });
                follower.catch_up().unwrap();
                ran.set(true);
            }));
        });
    }
    for round in 30..60 {
        if ran.get() {
            break;
        }
        put_round(&writer, round, 1024);
    }
    assert!(ran.get(), "no checkpoint ran in stages");
    round_seen(&follower, 1024);
    crate::engine::store::ADOPTED.with(|hook| hook.borrow_mut().take());
}

fn put_big(engine: &Engine<SimFs>, round: u8, keys: std::ops::Range<u64>) {
    let mut write = engine.begin_write().unwrap();
    for key in keys {
        write
            .put(Table::Nodes, &key.to_be_bytes(), &vec![round; 3000])
            .unwrap();
    }
    write.commit().unwrap();
}

fn delete_from(engine: &Engine<SimFs>, keys: std::ops::Range<u64>) {
    let mut write = engine.begin_write().unwrap();
    write
        .delete_range(
            Table::Nodes,
            &keys.start.to_be_bytes(),
            &keys.end.to_be_bytes(),
        )
        .unwrap();
    write.commit().unwrap();
}

#[test]
fn a_writer_that_takes_over_writes_no_extent_into_the_trailing_slots_a_reader_reaches() {
    let fs = SimFs::new();
    let first = writer(&fs, EngineOptions::default()).unwrap();
    put_big(&first, 1, 0..6000);
    put_big(&first, 1, 10_000..16_000);
    first.checkpoint().unwrap();
    delete_from(&first, 0..6000);
    first.checkpoint().unwrap();
    let held = reader(&fs, 0).unwrap();
    let read = held.begin_read().unwrap();
    delete_from(&first, 10_000..16_000);
    first.checkpoint().unwrap();
    first.close().unwrap();
    let second = writer(&fs, EngineOptions::default()).unwrap();
    put_big(&second, 2, 20_000..32_000);
    second.checkpoint().unwrap();
    for key in (10_000..16_000u64).step_by(7) {
        let value = read.get(Table::Nodes, &key.to_be_bytes()).unwrap().unwrap();
        assert_eq!(value[0], 1, "key {key}");
    }
}

#[test]
fn a_reader_that_pins_a_checkpoint_pins_one_whose_log_the_writer_still_keeps() {
    let fs = SimFs::new();
    let writer = writer(&fs, churning()).unwrap();
    put_round(&writer, 1, 64);
    writer.checkpoint().unwrap();
    let follower = reader(&fs, 0).unwrap();
    let held = follower.begin_read().unwrap();
    for round in 2..30 {
        put_round(&writer, round, 64);
    }
    writer.checkpoint().unwrap();
    let pin = follower.pin().unwrap();
    let pinned_at = follower.header().checkpoint_lsn;
    put_round(&writer, 30, 64);
    writer.checkpoint().unwrap();
    assert!(
        writer.log_start() <= pinned_at + 1,
        "the pin at {pinned_at} came after the log it needs, which starts at {}",
        writer.log_start()
    );
    drop(pin);
    drop(held);
}

#[test]
fn a_reader_takes_a_log_segment_the_writer_created_but_has_not_written_for_one_still_to_come() {
    use crate::engine::block_file::BlockSize;
    use crate::engine::block_file::FileSystem as _;
    use crate::engine::wal::segment_files;
    use crate::engine::wal::segment_name;
    let fs = SimFs::new();
    let writer = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&writer, 0, 32);
    let follower = reader(&fs, 0).unwrap();
    for round in 1..6 {
        put_round(&writer, round, 32);
    }
    let next = segment_files(&fs, NAME).unwrap().into_iter().max().unwrap() + 1;
    let empty = segment_name(NAME, next);
    drop(fs.create(&empty, BlockSize::new(4096).unwrap()).unwrap());
    let joined = reader(&fs, 0).unwrap();
    assert_eq!(round_seen(&joined, 32), 5);
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 32), 5);
    fs.remove(&empty).unwrap();
    put_round(&writer, 6, 32);
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 32), 6);
}

#[test]
fn a_first_process_that_fails_before_it_is_ready_leaves_no_side_file_and_no_lock() {
    let fs = written(1);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    let identity = Identity {
        build: 0,
        database_id: crate::engine::store::read_header(&file)
            .unwrap()
            .0
            .database_id,
        file: file.identity().unwrap(),
    };
    let session = elected.finish(&file, identity, 1).unwrap();
    drop(session);
    drop(file);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "the side file outlived the only process of its session"
    );
    let next = reader(&fs, 0).unwrap();
    assert_eq!(next.session_slot(), Some(0));
    assert_eq!(items(&next), 1);
}

#[test]
fn a_reader_reports_a_torn_log_segment_it_needs_as_corrupt_at_once() {
    use crate::engine::block_file::BlockFile as _;
    use crate::engine::block_file::BlockSize;
    use crate::engine::block_file::FileSystem as _;
    use crate::engine::wal::segment_files;
    use crate::engine::wal::segment_name;
    let fs = SimFs::new();
    let options = EngineOptions {
        segment_target: 4096,
        ..EngineOptions::default()
    };
    let writer = writer(&fs, options).unwrap();
    put_round(&writer, 0, 32);
    let follower = reader(&fs, 0).unwrap();
    for round in 1..6 {
        put_round(&writer, round, 32);
    }
    let segments = segment_files(&fs, NAME).unwrap();
    assert!(segments.len() > 2, "the log rolled over");
    let newest = segment_name(NAME, *segments.last().unwrap());
    let size = BlockSize::new(4096).unwrap();
    fs.open(&newest, size)
        .unwrap()
        .write(0, &[0; 4096])
        .unwrap();
    let started = std::time::Instant::now();
    let error = follower.catch_up().unwrap_err();
    let message = error.to_string();
    assert!(message.contains("log segment"), "{message}");
    assert_eq!(kind(error), ErrorKind::CorruptData, "{message}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the reader retried a torn segment it needs"
    );
}

fn first_session(fs: &SimFs) -> (Session, <SimFs as FileSystem>::File) {
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    let header = crate::engine::store::read_header(&file).unwrap().0;
    let identity = Identity {
        build: 0,
        database_id: header.database_id,
        file: file.identity().unwrap(),
    };
    let session = elected.finish(&file, identity, header.generation).unwrap();
    session.publish_header(&header);
    session.ready().unwrap();
    (session, file)
}

#[test]
fn a_session_of_another_side_file_layout_refuses_an_open_that_would_join_it() {
    for layout in [LAYOUT - 1, LAYOUT + 1] {
        let fs = written(1);
        let (session, _file) = first_session(&fs);
        session
            .words
            .word(Field::Layout.index())
            .store(layout, Ordering::SeqCst);
        let error = reader(&fs, 0).unwrap_err();
        assert_eq!(
            kind(error),
            ErrorKind::DatabaseAlreadyOpen,
            "layout {layout}"
        );
        assert_eq!(
            session
                .words
                .word(Field::Layout.index())
                .load(Ordering::SeqCst),
            layout
        );
    }
}

#[test]
fn a_writer_that_dies_while_it_publishes_the_tail_leaves_the_last_one_for_every_reader() {
    let fs = written(1);
    let (session, file) = first_session(&fs);
    assert_eq!(session.published_tail(), None);
    let first = Tail {
        segment: 3,
        end_block: 17,
        next_lsn: 40,
        chain: 0xfeed,
        hlc: 99,
    };
    session.lock_write().unwrap();
    session.publish_tail(first);
    assert_eq!(session.published_tail(), Some(first));
    let version = session
        .words
        .word(Field::TailVersion.index())
        .load(Ordering::SeqCst);
    let torn = TAIL.copy(version + 1);
    session.words.word(torn).store(1, Ordering::SeqCst);
    session.words.word(torn + 1).store(4, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let mut read = [0; TAIL_WORDS];
    let read = TAIL.read(&*session.words, &mut read).then_some(read[2]);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a reader waited on the copy a dead writer left half written"
    );
    assert_eq!(read, Some(first.next_lsn));
    let next = Tail {
        segment: 4,
        end_block: 2,
        next_lsn: 41,
        chain: 0xbeef,
        hlc: 100,
    };
    session.publish_tail(next);
    assert_eq!(session.published_tail(), Some(next));
    let header = crate::engine::store::read_header(&file).unwrap().0;
    assert_eq!(session.published_header().unwrap(), Some(header));
}

#[test]
fn readers_never_see_a_tail_or_header_that_mixes_two_publishes() {
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    session.lock_write().unwrap();
    let session = Arc::new(session);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..3)
        .map(|_| {
            let session = Arc::clone(&session);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut seen = 0;
                while !stop.load(Ordering::SeqCst) {
                    if let Some(tail) = session.published_tail() {
                        assert!(
                            [tail.end_block, tail.next_lsn, tail.chain, tail.hlc]
                                .iter()
                                .all(|word| *word == tail.segment),
                            "a torn tail: {tail:?}"
                        );
                        assert!(tail.segment >= seen, "the tail went back");
                        seen = tail.segment;
                    }
                }
            })
        })
        .collect();
    for at in 1..20_000 {
        session.publish_tail(Tail {
            segment: at,
            end_block: at,
            next_lsn: at,
            chain: at,
            hlc: at,
        });
    }
    stop.store(true, Ordering::SeqCst);
    for reader in readers {
        reader.join().unwrap();
    }
}

#[test]
fn the_checkpoint_lock_is_a_byte_of_its_own_that_one_holder_at_a_time_takes() {
    let locks = [
        SideLock::Gate,
        SideLock::Session,
        SideLock::Write,
        SideLock::Checkpoint,
        SideLock::Slot(0),
    ];
    let offsets: std::collections::BTreeSet<u64> = locks.iter().map(|lock| lock.offset()).collect();
    assert_eq!(offsets.len(), locks.len());
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    let other = reader(&fs, 0).unwrap();
    let theirs = fs.open_side(&side_name(NAME)).unwrap();
    assert!(
        session
            .side
            .try_lock(SideLock::Checkpoint, Lock::Exclusive)
            .unwrap()
    );
    assert!(
        !theirs
            .try_lock(SideLock::Checkpoint, Lock::Exclusive)
            .unwrap()
    );
    session.side.unlock(SideLock::Checkpoint).unwrap();
    assert!(
        theirs
            .try_lock(SideLock::Checkpoint, Lock::Exclusive)
            .unwrap()
    );
    theirs.unlock(SideLock::Checkpoint).unwrap();
    drop(other);
}

// ast-grep-ignore
// A build of another layout reads these words where this one wrote others, so any change here must bump LAYOUT too.
#[test]
fn the_side_file_layout_is_pinned_to_its_version() {
    assert_eq!(LAYOUT, 5);
    let fields = [
        Field::Magic,
        Field::Layout,
        Field::Minor,
        Field::Build,
        Field::DatabaseLow,
        Field::DatabaseHigh,
        Field::FileVolume,
        Field::FileLow,
        Field::FileHigh,
        Field::HeaderVersion,
        Field::LogEnd,
        Field::TailVersion,
        Field::Role,
        Field::ObservedTerm,
        Field::ReplicationVersion,
        Field::PeersVersion,
    ];
    let indexes: Vec<usize> = fields.iter().map(|field| field.index()).collect();
    assert_eq!(indexes, (0..16).collect::<Vec<_>>());
    assert_eq!((HEADER.base, HEADER.len, HEADER.end()), (16, 512, 1042));
    assert_eq!((TAIL.base, TAIL.len, TAIL.end()), (1042, 8, 1060));
    assert_eq!(
        (REPLICATION.base, REPLICATION.len, REPLICATION.end()),
        (1060, 4, 1070)
    );
    assert_eq!((PEERS.base, PEERS.len, PEERS.end()), (1070, 321, 1714));
    assert_eq!((SLOT_BASE, SLOT_WORDS, WORDS), (3584, 4, 4096));
    let offsets = [
        SideLock::Gate,
        SideLock::Session,
        SideLock::Write,
        SideLock::Checkpoint,
        SideLock::Peers,
        SideLock::Import,
        SideLock::Slot(0),
        SideLock::Slot(SLOTS - 1),
    ]
    .map(|lock| lock.offset() - LOCKS_FROM);
    assert_eq!(offsets, [0, 1, 2, 3, 4, 5, 64, 191]);
    assert_eq!(LOCKS_FROM, 1 << 40);
}

type WriterStep = dyn FnMut(usize, &[Word]) + Send;

// ast-grep-ignore
// Words that run `writer` before each access a reader makes, so a test places a writer's steps between a reader's loads.
struct Interleaved {
    words: Vec<Word>,
    writer: std::sync::Mutex<Box<WriterStep>>,
}

impl fmt::Debug for Interleaved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Interleaved")
    }
}

impl SideWords for Interleaved {
    fn word(&self, index: usize) -> &Word {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer(index, &self.words);
        &self.words[index]
    }
}

fn interleaved(writer: impl FnMut(usize, &[Word]) + Send + 'static) -> Interleaved {
    let words = (0..WORDS).map(|_| Word::new(0)).collect();
    Interleaved {
        words,
        writer: std::sync::Mutex::new(Box::new(writer)),
    }
}

// ast-grep-ignore
// Fills the copy the next version names with `value`, and publishes that version only when `publish` says so.
fn write_copy(words: &[Word], value: u64, publish: bool) {
    let version = words[Field::TailVersion.index()].load(Ordering::SeqCst) + 1;
    let at = TAIL.copy(version);
    let sequence = words[at].load(Ordering::SeqCst);
    words[at].store(sequence + 2, Ordering::SeqCst);
    for word in &words[at + 1..=at + TAIL_WORDS] {
        word.store(value, Ordering::SeqCst);
    }
    if publish {
        words[Field::TailVersion.index()].store(version, Ordering::SeqCst);
    }
}

fn publish(words: &[Word], value: u64) {
    write_copy(words, value, true);
}

#[test]
fn a_reader_retries_a_copy_that_a_writer_rewrote_while_it_read_it() {
    let mut lapped = false;
    let words = interleaved(move |index, words| {
        let version = words[Field::TailVersion.index()].load(Ordering::SeqCst);
        let at = TAIL.copy(version);
        if version > 0 && !lapped && index == at + 4 {
            lapped = true;
            publish(words, 8);
            publish(words, 9);
        }
    });
    publish(&words.words, 1);
    let mut read = [0; TAIL_WORDS];
    assert!(TAIL.read(&words, &mut read));
    assert_eq!(read, [9; TAIL_WORDS]);
}

#[test]
fn a_reader_waits_out_a_copy_whose_writer_is_still_writing_it() {
    let mut seen_open = 0;
    let words = interleaved(move |index, words| {
        let at = TAIL.copy(words[Field::TailVersion.index()].load(Ordering::SeqCst));
        if index == at && words[at].load(Ordering::SeqCst) % 2 == 1 {
            seen_open += 1;
            if seen_open == 3 {
                for word in &words[at + 1..=at + TAIL_WORDS] {
                    word.store(9, Ordering::SeqCst);
                }
                words[at].fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    publish(&words.words, 1);
    let at = TAIL.copy(1);
    words.words[at].fetch_add(1, Ordering::SeqCst);
    words.words[at + 1].store(5, Ordering::SeqCst);
    let mut read = [0; TAIL_WORDS];
    assert!(TAIL.read(&words, &mut read));
    assert_eq!(read, [9; TAIL_WORDS]);
}

fn try_round(engine: &Engine<SimFs>, round: u8, keys: u64) -> Result<(), EngineError> {
    let mut write = engine.begin_write()?;
    for key in 0..keys {
        write.put(Table::Nodes, &key.to_be_bytes(), &[round; 200])?;
    }
    write.put(Table::Metadata, &[b'r', round], &[round])?;
    write.commit()?;
    Ok(())
}

fn rounds_held(engine: &Engine<SimFs>) -> Vec<u8> {
    let read = engine.begin_read().unwrap();
    (0..=u8::MAX)
        .filter(|round| {
            read.get(Table::Metadata, &[b'r', *round])
                .unwrap()
                .is_some()
        })
        .collect()
}

// ast-grep-ignore
// A bound on work that a lock left by a dead writer would hang, so the test fails and names the step.
fn within<T: Send + 'static>(what: String, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, finished) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(run());
    });
    match finished.recv_timeout(Duration::from_secs(30)) {
        Ok(done) => done,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("{what} hung, as a lock a dead writer kept would leave it")
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("{what} failed"),
    }
}

fn dying_step(fs: &SimFs, first: &Engine<SimFs>) -> bool {
    let acked = try_round(first, 5, 64).is_ok();
    let _ = first.checkpoint();
    let _ = try_round(first, 6, 64);
    let _ = fs;
    acked
}

#[test]
fn a_writer_that_dies_at_any_step_of_a_commit_or_checkpoint_loses_no_acknowledged_commit() {
    let steps = {
        let fs = SimFs::new();
        let first = writer(&fs, churning()).unwrap();
        let before = fs.operations();
        assert!(dying_step(&fs, &first));
        fs.operations() - before
    };
    assert!(steps > 20, "the step took {steps} operations");
    for step in 0..=steps {
        let fs = SimFs::new();
        let first = writer(&fs, churning()).unwrap();
        for round in 1..5 {
            try_round(&first, round, 64).unwrap();
        }
        let second = writer(&fs, churning()).unwrap();
        let reader = reader(&fs, 0).unwrap();
        fs.fail_after(step, Failure::FromThenOn);
        let mut acked: Vec<u8> = (1..5).collect();
        if dying_step(&fs, &first) {
            acked.push(5);
        }
        let sixth = first.begin_read().is_ok() && rounds_held(&first).contains(&6);
        drop(first);
        fs.heal();
        let checked = within(
            format!("the writer after a death at step {step}"),
            move || {
                try_round(&second, 7, 64).unwrap();
                let held = rounds_held(&second);
                reader.catch_up().unwrap();
                assert_eq!(rounds_held(&reader), held, "step {step}");
                assert_eq!(round_seen(&reader, 64), 7, "step {step}");
                second.checkpoint().unwrap();
                second.check().unwrap();
                drop(reader);
                second.close().unwrap();
                held
            },
        );
        for round in &acked {
            assert!(
                checked.contains(round),
                "step {step} lost acknowledged round {round}: {checked:?}"
            );
        }
        if sixth {
            assert!(checked.contains(&6), "step {step}: {checked:?}");
        }
        let alone = Engine::open(Arc::new(fs.clone()), NAME, churning()).unwrap();
        assert_eq!(rounds_held(&alone), checked, "step {step}");
        alone.check().unwrap();
        alone.close().unwrap();
    }
}

#[test]
fn two_writers_that_take_turns_checkpointing_reuse_no_block_a_reader_still_reads() {
    let fs = SimFs::new();
    let first = writer(&fs, churning()).unwrap();
    put_round(&first, 1, 512);
    first.checkpoint().unwrap();
    let second = writer(&fs, churning()).unwrap();
    let options = EngineOptions {
        cache_bytes: 4 * BLOCK,
        ..EngineOptions::default()
    };
    let held = Engine::open_read_only(Arc::new(fs.clone()), NAME, options).unwrap();
    let read = held.begin_read().unwrap();
    for round in 2..80 {
        let turn = if round % 3 == 0 { &second } else { &first };
        put_round(turn, round, 512);
        if round % 7 == 0 {
            turn.checkpoint().unwrap();
        }
        if round % 19 == 0 {
            turn.compact().unwrap();
        }
        assert_eq!(round_seen(turn, 512), round as u8, "round {round}");
    }
    assert_eq!(round_in(&read, 512), 1);
    drop(read);
    for engine in [&first, &second] {
        engine.catch_up().unwrap();
        assert_eq!(round_seen(engine, 512), 79);
        engine.check().unwrap();
    }
    held.catch_up().unwrap();
    assert_eq!(round_seen(&held, 512), 79);
    drop(held);
    first.close().unwrap();
    second.close().unwrap();
    let alone = Engine::open(Arc::new(fs.clone()), NAME, churning()).unwrap();
    assert_eq!(round_seen(&alone, 512), 79);
    alone.check().unwrap();
}

#[test]
fn a_reader_never_reads_a_copy_newer_than_the_version_it_found_so_reads_never_go_back() {
    let mut lapped = false;
    let words = interleaved(move |index, words| {
        let version = words[Field::TailVersion.index()].load(Ordering::SeqCst);
        if version == 1 && !lapped && index == TAIL.copy(1) {
            lapped = true;
            write_copy(words, 2, true);
            write_copy(words, 3, false);
        }
    });
    write_copy(&words.words, 1, true);
    let mut first = [0; TAIL_WORDS];
    assert!(TAIL.read(&words, &mut first));
    let mut second = [0; TAIL_WORDS];
    assert!(TAIL.read(&words, &mut second));
    assert!(
        first[0] <= second[0],
        "a read returned {} and the next one {}",
        first[0],
        second[0]
    );
    assert_eq!(first, [2; TAIL_WORDS]);
}

// ast-grep-ignore
// On Windows a segment of an older log outlives its removal while another process still has it open.
#[test]
fn a_writer_joins_beside_a_segment_of_an_older_log_that_is_still_on_disk() {
    use crate::engine::wal::segment_files;
    use crate::engine::wal::segment_name;
    use crate::engine::wal_format::SegmentHeader;
    let fs = SimFs::new();
    let first = writer(&fs, churning()).unwrap();
    for round in 1..40 {
        put_round(&first, round, 64);
    }
    first.checkpoint().unwrap();
    let oldest = segment_files(&fs, NAME).unwrap()[0];
    assert!(oldest > 0, "the log kept its first segment");
    let stale = fs
        .create(
            &segment_name(NAME, oldest - 1),
            crate::engine::block_file::BlockSize::new(crate::engine::layout::WAL_BLOCK).unwrap(),
        )
        .unwrap();
    let header = crate::engine::store::read_header(
        &fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap(),
    )
    .unwrap()
    .0;
    let mut block = SegmentHeader {
        minor: crate::engine::header::FORMAT_MINOR,
        record_unit: crate::engine::wal_format::RECORD_UNIT as u32,
        database_id: header.database_id,
        sequence: oldest - 1,
        first_lsn: 1,
        salt: header.wal.salt.wrapping_add(1),
        ..SegmentHeader::default()
    }
    .encode();
    block.resize(crate::engine::wal_format::RECORD_UNIT, 0);
    stale.write(0, &block).unwrap();
    drop(stale);
    let second = writer(&fs, churning()).unwrap();
    put_round(&second, 40, 64);
    first.catch_up().unwrap();
    assert_eq!(round_seen(&first, 64), 40);
    second.check().unwrap();
}

// ast-grep-ignore
// The other process's checkpoint holds only the checkpoint lock, so it publishes while this writer's transaction is open, after the catch-up at its start.
#[test]
fn a_writer_that_freezes_after_another_process_published_a_checkpoint_builds_on_that_checkpoint() {
    let fs = SimFs::new();
    let background = EngineOptions {
        checkpoint: crate::engine::store::CheckpointMode::Background,
        memtable_limit: 9000,
        cache_bytes: 2 * BLOCK,
        ..churning()
    };
    let uncached = EngineOptions {
        cache_bytes: 2 * BLOCK,
        ..churning()
    };
    let first = writer(&fs, background).unwrap();
    let second = writer(&fs, uncached).unwrap();
    put_round(&first, 1, 40);
    first.wait_for_checkpoints();
    let gate = first.hold_checkpoints();
    put_round(&first, 2, 40);
    let mut write = second.begin_write().unwrap();
    let began = second.header().generation;
    drop(gate);
    first.wait_for_checkpoints();
    let theirs = first.header();
    assert!(
        theirs.generation > began,
        "the other process published no checkpoint while the write was open"
    );
    for key in 0..40u64 {
        write
            .put(Table::Nodes, &key.to_be_bytes(), &[3; 200])
            .unwrap();
    }
    write.commit().unwrap();
    let ours = second.header();
    assert!(
        ours.generation > theirs.generation,
        "a checkpoint built on generation {} beside a published {}",
        ours.generation,
        theirs.generation
    );
    first.catch_up().unwrap();
    assert_eq!(
        first.header(),
        ours,
        "the other process did not adopt the newer header"
    );
    for round in 4..12 {
        let turn = if round % 2 == 0 { &first } else { &second };
        put_round(turn, round, 40);
        first.wait_for_checkpoints();
    }
    for engine in [&first, &second] {
        engine.catch_up().unwrap();
        assert_eq!(round_seen(engine, 40), 11);
        engine.check().unwrap();
    }
    first.close().unwrap();
    second.close().unwrap();
    let alone = Engine::open(Arc::new(fs.clone()), NAME, churning()).unwrap();
    assert_eq!(round_seen(&alone, 40), 11);
    alone.check().unwrap();
}

// ast-grep-ignore
// A segment past the tail that a dead writer started holds a first LSN the log never reached, so a recovery that met it would fail the log as corrupt.
#[test]
fn a_writer_removes_the_segment_a_dead_writer_started_past_the_tail_before_a_recovery_meets_it() {
    use crate::engine::wal::segment_files;
    use crate::engine::wal::segment_name;
    use crate::engine::wal_format::SegmentHeader;
    let fs = SimFs::new();
    let roomy = EngineOptions {
        segment_target: 1 << 20,
        wal_limit: 1 << 22,
        ..churning()
    };
    let first = writer(&fs, roomy).unwrap();
    let tiny = |engine: &Engine<SimFs>, round: u8| {
        let mut write = engine.begin_write().unwrap();
        write.put(Table::Nodes, &[0], &[round]).unwrap();
        write.commit().unwrap();
    };
    for round in 1..4 {
        tiny(&first, round);
    }
    let last = *segment_files(&fs, NAME).unwrap().last().unwrap();
    let header = crate::engine::store::read_header(
        &fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap(),
    )
    .unwrap()
    .0;
    let started = fs
        .create(
            &segment_name(NAME, last + 1),
            crate::engine::block_file::BlockSize::new(crate::engine::layout::WAL_BLOCK).unwrap(),
        )
        .unwrap();
    let mut block = SegmentHeader {
        minor: crate::engine::header::FORMAT_MINOR,
        record_unit: crate::engine::wal_format::RECORD_UNIT as u32,
        database_id: header.database_id,
        shard_id: header.shard_id,
        sequence: last + 1,
        first_lsn: 4,
        salt: header.wal.salt,
        ..SegmentHeader::default()
    }
    .encode();
    block.resize(crate::engine::wal_format::RECORD_UNIT, 0);
    started.write(0, &block).unwrap();
    started.sync().unwrap();
    drop(started);
    fs.sync_names().unwrap();
    let second = writer(&fs, roomy).unwrap();
    for round in 4..7 {
        tiny(&second, round);
    }
    assert_eq!(
        *segment_files(&fs, NAME).unwrap().last().unwrap(),
        last,
        "the next writer left the segment it never appended to: {:?}",
        segment_files(&fs, NAME).unwrap()
    );
    let crashed = fs.crash(crate::engine::sim_fs::Crash::DropUnsynced);
    drop(second);
    drop(first);
    let alone = Engine::open(Arc::new(crashed), NAME, roomy).unwrap();
    let read = alone.begin_read().unwrap();
    assert_eq!(read.get(Table::Nodes, &[0]).unwrap().unwrap()[0], 6);
    drop(read);
    alone.check().unwrap();
}

// ast-grep-ignore
// Leaves the segment after the last one as a writer that took the tail over and died right after it started that segment leaves it: named for LSN `first_lsn`, holding no record.
fn leave_a_started_segment(fs: &SimFs, first_lsn: u64) -> u64 {
    use crate::engine::wal::segment_files;
    use crate::engine::wal::segment_name;
    use crate::engine::wal_format::SegmentHeader;
    let last = *segment_files(fs, NAME).unwrap().last().unwrap();
    let header = crate::engine::store::read_header(
        &fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap(),
    )
    .unwrap()
    .0;
    let started = fs
        .create(
            &segment_name(NAME, last + 1),
            crate::engine::block_file::BlockSize::new(crate::engine::layout::WAL_BLOCK).unwrap(),
        )
        .unwrap();
    let mut block = SegmentHeader {
        minor: crate::engine::header::FORMAT_MINOR,
        record_unit: crate::engine::wal_format::RECORD_UNIT as u32,
        database_id: header.database_id,
        shard_id: header.shard_id,
        sequence: last + 1,
        first_lsn,
        salt: header.wal.salt,
        ..SegmentHeader::default()
    }
    .encode();
    block.resize(crate::engine::wal_format::RECORD_UNIT, 0);
    started.write(0, &block).unwrap();
    started.sync().unwrap();
    drop(started);
    fs.sync_names().unwrap();
    last + 1
}

fn roomy() -> EngineOptions {
    EngineOptions {
        segment_target: 1 << 20,
        wal_limit: 1 << 22,
        memtable_limit: 1 << 22,
        ..churning()
    }
}

fn tiny(engine: &Engine<SimFs>, round: u8) {
    let mut write = engine.begin_write().unwrap();
    write.put(Table::Nodes, &[0], &[round]).unwrap();
    write.commit().unwrap();
}

// ast-grep-ignore
// The reader's half: the started segment is named after an LSN that the segment before it holds, and a reader that meets it before any writer removes it must read that LSN where the tail says it is.
#[test]
fn a_reader_never_follows_the_log_into_a_segment_a_dead_writer_started_past_the_tail() {
    let fs = SimFs::new();
    let writer = writer(&fs, roomy()).unwrap();
    for round in 1..4 {
        tiny(&writer, round);
    }
    writer.checkpoint().unwrap();
    let follower = reader(&fs, 0).unwrap();
    let first_lsn = writer.header().checkpoint_lsn + 1;
    for round in 4..6 {
        tiny(&writer, round);
    }
    leave_a_started_segment(&fs, first_lsn);
    let caught = within(
        "a reader following beside a dead writer's segment".to_owned(),
        {
            move || {
                follower.catch_up().unwrap();
                let read = follower.begin_read().unwrap();
                read.get(Table::Nodes, &[0]).unwrap().unwrap()[0]
            }
        },
    );
    assert_eq!(caught, 5);
}

// ast-grep-ignore
// The writer's half: a writer whose own tail is the published one still removes the segment after it, which another writer took the tail over to start and died.
#[test]
fn a_writer_whose_tail_another_writer_took_over_and_died_removes_the_segment_it_started() {
    use crate::engine::wal::segment_files;
    let fs = SimFs::new();
    let writer = writer(&fs, roomy()).unwrap();
    for round in 1..4 {
        tiny(&writer, round);
    }
    let started = leave_a_started_segment(&fs, writer.header().checkpoint_lsn + 4);
    tiny(&writer, 4);
    assert!(
        !segment_files(&fs, NAME).unwrap().contains(&started),
        "the segment a dead writer started outlived the next commit"
    );
    let follower = reader(&fs, 0).unwrap();
    tiny(&writer, 5);
    follower.catch_up().unwrap();
    assert_eq!(round_seen_one(&follower), 5);
}

fn round_seen_one(engine: &Engine<SimFs>) -> u8 {
    engine
        .begin_read()
        .unwrap()
        .get(Table::Nodes, &[0])
        .unwrap()
        .unwrap()[0]
}

// ast-grep-ignore
// Another writer published a tail past this writer's, so only the hand-over to that tail removes the segment a dead writer started after it, before a recovery meets it.
#[test]
fn a_writer_taking_over_a_tail_another_writer_moved_removes_the_segment_a_dead_writer_started_after_it()
 {
    use crate::engine::wal::segment_files;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    let second = writer(&fs, roomy()).unwrap();
    for round in 1..4 {
        tiny(&first, round);
    }
    tiny(&second, 4);
    let next = 5;
    let started = leave_a_started_segment(&fs, next);
    tiny(&first, 5);
    assert!(
        !segment_files(&fs, NAME).unwrap().contains(&started),
        "the segment a dead writer started outlived a hand-over of a moved tail"
    );
    let crashed = fs.crash(crate::engine::sim_fs::Crash::DropUnsynced);
    drop(second);
    drop(first);
    let alone = Engine::open(Arc::new(crashed), NAME, roomy()).unwrap();
    assert_eq!(round_seen_one(&alone), 5);
    alone.check().unwrap();
}

#[test]
fn a_fence_raises_the_count_turns_a_writer_fenced_and_keeps_any_other_role() {
    let writer = RoleWord::new(Role::Writer);
    assert_eq!((writer.role(), writer.fences()), (Some(Role::Writer), 0));
    let fenced = writer.fenced();
    assert_eq!((fenced.role(), fenced.fences()), (Some(Role::Fenced), 1));
    let again = fenced.fenced();
    assert_eq!((again.role(), again.fences()), (Some(Role::Fenced), 2));
    let replica = RoleWord::new(Role::Replica).fenced();
    assert_eq!((replica.role(), replica.fences()), (Some(Role::Replica), 1));
    let promoted = again.with_role(Role::Writer);
    assert_eq!(
        (promoted.role(), promoted.fences()),
        (Some(Role::Writer), 2)
    );
    assert_eq!(RoleWord(0).role(), None);
}

#[test]
fn a_role_change_from_a_word_another_process_fenced_since_fails_with_that_word() {
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    let read = session.role_word();
    let writer = read.with_role(Role::Writer);
    session.change_role(read, writer).unwrap();
    let seen = session.role_word();
    let fenced = session.fence();
    assert_eq!(fenced.role(), Some(Role::Fenced));
    assert_eq!(
        session.change_role(seen, seen.with_role(Role::Writer)),
        Err(fenced),
        "a promote that read the word before the fence undid it"
    );
    assert_eq!(session.role_word(), fenced);
    assert_eq!(session.observe_term(7), 0);
    assert_eq!(session.observe_term(5), 7);
    assert_eq!(session.observed_term(), 7);
}

#[test]
fn the_replication_record_and_a_full_table_of_peers_round_trip_through_the_side_file() {
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    assert_eq!(session.published_replication(), None);
    assert_eq!(session.published_peers(), None);
    session.lock_write().unwrap();
    session.lock_peers().unwrap();
    let record = ReplicationRecord {
        seen_term: 9,
        replica: true,
        incarnation: (u128::from(u64::MAX) << 64) | 3,
    };
    session.publish_replication(record);
    assert_eq!(session.published_replication(), Some(record));
    let peers: Vec<(Vec<u8>, u64)> = (0..PEER_LIMIT)
        .map(|peer| {
            (
                vec![peer as u8 + 1; 1 + peer * 63 / (PEER_LIMIT - 1)],
                peer as u64 * 11,
            )
        })
        .collect();
    assert_eq!(peers.last().unwrap().0.len(), 64);
    session.publish_peers(&peers);
    assert_eq!(session.published_peers(), Some(peers));
    session.publish_peers(&[]);
    assert_eq!(session.published_peers(), Some(Vec::new()));
}

#[test]
fn the_peers_lock_is_a_byte_of_its_own_and_guards_every_publish_of_the_peers() {
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    session.ready().unwrap();
    let theirs = fs.open_side(&side_name(NAME)).unwrap();
    session.lock_peers().unwrap();
    assert!(!theirs.try_lock(SideLock::Peers, Lock::Exclusive).unwrap());
    session.publish_peers(&[(b"peer".to_vec(), 4)]);
    session.unlock_peers().unwrap();
    assert!(theirs.try_lock(SideLock::Peers, Lock::Exclusive).unwrap());
    theirs.unlock(SideLock::Peers).unwrap();
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        session.publish_peers(&[]);
    }));
    assert!(
        refused.is_err(),
        "the peers were published without the peers lock"
    );
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        session.publish_replication(ReplicationRecord {
            seen_term: 1,
            replica: false,
            incarnation: 1,
        });
    }));
    assert!(
        refused.is_err(),
        "the replication record was published without the write lock"
    );
}

#[test]
fn a_promote_or_a_demote_in_one_process_takes_or_refuses_writes_in_every_process() {
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    first.promote(1, b"first").unwrap();
    let second = writer(&fs, roomy()).unwrap();
    assert_eq!(second.role(), super::super::store::replica::Role::Writer);
    tiny(&second, 1);
    let mut open = second.begin_write().unwrap();
    open.put(Table::Nodes, &[0], &[2]).unwrap();
    within(
        "a demote beside a write open in another process".to_owned(),
        {
            move || {
                let refused = first.demote(Duration::from_millis(50));
                assert_eq!(kind(refused.unwrap_err()), ErrorKind::WriterBusy);
                first
            }
        },
    );
    assert_eq!(
        open.commit().unwrap_err().kind(),
        ErrorKind::NotWriter,
        "a write open in another process committed after the demotion fenced the session"
    );
    assert_eq!(second.role(), super::super::store::replica::Role::Fenced);
    second.promote(2, b"second").unwrap();
    tiny(&second, 3);
    assert_eq!(round_seen_one(&second), 3);
}

#[test]
fn a_higher_term_one_process_hears_of_fences_every_process_and_becomes_durable() {
    use super::super::store::replica::Role;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    first.promote(1, b"first").unwrap();
    let second = writer(&fs, roomy()).unwrap();
    second.observe_term(5).unwrap();
    assert_eq!(first.role(), Role::Fenced);
    assert_eq!(first.seen_term(), 5);
    let mut write = first.begin_write().unwrap();
    write.put(Table::Nodes, &[0], &[1]).unwrap();
    assert_eq!(write.commit().unwrap_err().kind(), ErrorKind::NotWriter);
    assert_eq!(
        kind(first.promote(4, b"first").unwrap_err()),
        ErrorKind::Fenced
    );
    first.promote(6, b"first").unwrap();
    tiny(&first, 2);
    drop(second);
    first.close().unwrap();
    let alone = Engine::open(Arc::new(fs.clone()), NAME, roomy()).unwrap();
    assert_eq!(alone.seen_term(), 6);
}

#[test]
fn a_higher_term_heard_on_the_thread_that_holds_the_write_fences_and_fails_at_once() {
    use super::super::store::replica::Role;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    first.promote(1, b"first").unwrap();
    let second = writer(&fs, roomy()).unwrap();
    let write = first.begin_write().unwrap();
    let refused = first.observe_term(3).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::WriteTransactionOnThisThread);
    assert_eq!(second.role(), Role::Fenced);
    drop(write);
    first.observe_term(3).unwrap();
    assert_eq!(second.seen_term(), 3);
}

#[test]
fn a_peer_one_process_acknowledges_keeps_the_log_from_the_checkpoints_of_every_process() {
    use crate::engine::wal::segment_files;
    let fs = SimFs::new();
    let first = writer(&fs, churning()).unwrap();
    put_round(&first, 1, 4);
    let second = writer(&fs, churning()).unwrap();
    second.acknowledge(b"peer", 0).unwrap();
    let oldest = segment_files(&fs, NAME).unwrap()[0];
    for round in 2..30 {
        put_round(&first, round, 64);
    }
    first.checkpoint().unwrap();
    assert_eq!(
        segment_files(&fs, NAME).unwrap()[0],
        oldest,
        "a checkpoint in another process released the log a peer needs"
    );
    let third = writer(&fs, churning()).unwrap();
    assert!(first.forget(b"peer"));
    put_round(&third, 30, 64);
    third.checkpoint().unwrap();
    assert!(
        segment_files(&fs, NAME).unwrap()[0] > oldest,
        "a writer that joined kept the log of a forgotten peer"
    );
    third.check().unwrap();
}

#[test]
fn every_process_lists_the_peers_another_acknowledged_with_the_log_kept_for_them() {
    let fs = SimFs::new();
    let first = writer(&fs, churning()).unwrap();
    let second = writer(&fs, churning()).unwrap();
    first.acknowledge(b"peer", 0).unwrap();
    for round in 1..30 {
        put_round(&first, round, 64);
    }
    first.checkpoint().unwrap();
    second.catch_up().unwrap();
    let listed = second.peers().unwrap();
    assert_eq!(listed, first.peers().unwrap());
    let [(peer, lsn, bytes)] = listed.as_slice() else {
        panic!("the other process lists {listed:?}");
    };
    assert_eq!((peer.as_slice(), *lsn), (&b"peer"[..], 0));
    assert!(*bytes > 0, "a peer behind a checkpoint keeps no log");
    assert!(second.forget(b"peer"));
    assert!(first.peers().unwrap().is_empty());
}

#[test]
fn a_peer_one_process_acknowledges_survives_a_change_another_process_makes_from_an_older_table() {
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    let second = writer(&fs, roomy()).unwrap();
    first.acknowledge(b"a", 0).unwrap();
    second.acknowledge(b"b", 0).unwrap();
    first.acknowledge(b"c", 0).unwrap();
    let third = writer(&fs, roomy()).unwrap();
    assert!(
        third.forget(b"b"),
        "a process changed the peers from its own older table and lost another's acknowledgement"
    );
    assert!(third.forget(b"a") && third.forget(b"c"));
}

#[test]
fn a_checkpoint_records_the_peers_another_process_acknowledged_since_its_own_last_change() {
    use crate::engine::sim_fs::Crash;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    let second = writer(&fs, roomy()).unwrap();
    first.acknowledge(b"a", 0).unwrap();
    tiny(&first, 1);
    second.acknowledge(b"b", 0).unwrap();
    first.checkpoint().unwrap();
    let after = fs.crash(Crash::DropUnsynced);
    let alone = Engine::open(Arc::new(after), NAME, roomy()).unwrap();
    assert!(
        alone.forget(b"b"),
        "the checkpoint header left out a peer that another process acknowledged"
    );
    assert!(alone.forget(b"a"));
}

#[test]
fn a_crash_in_a_session_after_a_peer_moved_past_the_last_checkpoint_keeps_its_log() {
    use crate::engine::sim_fs::Crash;
    let by_hand = EngineOptions {
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        ..churning()
    };
    let fs = SimFs::new();
    let first = writer(&fs, by_hand).unwrap();
    let second = writer(&fs, by_hand).unwrap();
    let idle = second.hold_catch_up();
    for round in 1..=20 {
        put_round(&first, round, 4);
    }
    second.acknowledge(b"peer", 20).unwrap();
    first.checkpoint().unwrap();
    for round in 21..=40 {
        put_round(&first, round, 4);
    }
    first.checkpoint().unwrap();
    first.acknowledge(b"peer", 40).unwrap();
    for round in 41..=45 {
        put_round(&first, round, 4);
    }
    let kept = first.log_start();
    assert!(
        kept > 20,
        "the log was never released past the old position"
    );
    let crashed = fs.crash(Crash::DropUnsynced);
    drop(idle);
    drop((first, second));
    let alone = Engine::open(Arc::new(crashed), NAME, by_hand).unwrap();
    for round in 46..=65 {
        put_round(&alone, round, 4);
    }
    alone.checkpoint().unwrap();
    put_round(&alone, 66, 4);
    let start = alone.log_start();
    assert!(
        start <= kept,
        "a crash forgot a peer, whose log now starts at {start}, not {kept}"
    );
    assert!(alone.forget(b"peer"));
}

#[test]
fn a_release_that_a_catch_up_in_another_process_held_back_happens_at_the_next_commit() {
    let by_hand = EngineOptions {
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        ..churning()
    };
    let fs = SimFs::new();
    let first = Arc::new(writer(&fs, by_hand).unwrap());
    let second = writer(&fs, by_hand).unwrap();
    for round in 1..=20 {
        put_round(&first, round, 4);
    }
    second.catch_up().unwrap();
    let cursor = second.hold_catch_up();
    for round in 21..=40 {
        put_round(&first, round, 4);
    }
    let held_start = Arc::new(AtomicU64::new(0));
    let checkpointer = Arc::clone(&first);
    let seen = Arc::clone(&held_start);
    crate::engine::crash_point::die_at(Some((
        "bound-read",
        1,
        Box::new(move || {
            checkpointer.checkpoint().unwrap();
            seen.store(checkpointer.log_start(), Ordering::SeqCst);
        }),
    )));
    second.catch_up_held(cursor).unwrap();
    crate::engine::crash_point::die_at(None);
    let _idle = second.hold_catch_up();
    let held_start = held_start.load(Ordering::SeqCst);
    assert!(
        (1..=21).contains(&held_start),
        "the checkpoint released the log that a catch-up was reading, from {held_start}"
    );
    put_round(&first, 41, 4);
    let start = first.log_start();
    assert!(
        start > 21,
        "the commit after the catch-up let go kept the log from {start}"
    );
}

#[test]
fn a_fence_between_the_read_and_the_change_of_the_role_word_fails_the_promotion() {
    use super::super::store::replica::Role;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    first.promote(1, b"first").unwrap();
    let second = Arc::new(writer(&fs, roomy()).unwrap());
    second.observe_term(2).unwrap();
    let fencer = Arc::clone(&second);
    first.on_role_step(move |step| {
        if step == "read" {
            fencer.fence_role();
        }
    });
    let refused = first.promote(3, b"first").unwrap_err();
    let EngineError::Replication(refusal) = &refused else {
        panic!("the promotion failed with {refused}, not a refusal");
    };
    assert_eq!(
        refusal.failure,
        Some(crate::engine::error::Failure::Fenced { seen_term: 3 })
    );
    assert_eq!(kind(refused), ErrorKind::Fenced);
    assert_eq!(first.role(), Role::Fenced);
    assert_eq!(second.role(), Role::Fenced);
    first.on_role_step(|_| {});
    first.promote(3, b"first").unwrap();
    tiny(&second, 1);
}

#[test]
fn a_higher_term_raised_right_after_the_role_word_changed_fences_the_promotion_again() {
    use super::super::store::replica::Role;
    let fs = SimFs::new();
    let first = writer(&fs, roomy()).unwrap();
    first.promote(1, b"first").unwrap();
    let second = Arc::new(writer(&fs, roomy()).unwrap());
    second.observe_term(2).unwrap();
    let raiser = Arc::clone(&second);
    first.on_role_step(move |step| {
        if step == "changed" {
            raiser.raise_observed_term(4);
        }
    });
    assert_eq!(
        kind(first.promote(3, b"first").unwrap_err()),
        ErrorKind::Fenced
    );
    assert_eq!(first.role(), Role::Fenced);
    assert_eq!(second.role(), Role::Fenced);
    let mut write = second.begin_write().unwrap();
    write.put(Table::Nodes, &[0], &[1]).unwrap();
    assert_eq!(write.commit().unwrap_err().kind(), ErrorKind::NotWriter);
}

// ast-grep-ignore
// Processes of one build share these words, so their bits are pinned beside the layout version.
#[test]
fn the_role_word_the_replication_record_and_the_peer_table_keep_their_encodings() {
    use super::super::store::replica::Role;
    assert_eq!(RoleWord::new(Role::Writer).bits(), 1);
    assert_eq!(RoleWord::new(Role::Replica).bits(), 2);
    assert_eq!(RoleWord::new(Role::Fenced).bits(), 3);
    assert_eq!(RoleWord::new(Role::Writer).fenced().bits(), (1 << 2) | 3);
    assert_eq!(RoleWord::from_bits((5 << 2) | 2).fences(), 5);
    let record = ReplicationRecord {
        seen_term: 7,
        replica: true,
        incarnation: (11u128 << 64) | 13,
    };
    assert_eq!(record.words(), [7, 1, 13, 11]);
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    session.lock_peers().unwrap();
    let id: Vec<u8> = (1..=10).collect();
    session.publish_peers(&[(id, 42)]);
    let version = session
        .words
        .word(Field::PeersVersion.index())
        .load(Ordering::SeqCst);
    let at = PEERS.copy(version) + 1;
    let words: Vec<u64> = (at..at + 1 + PEER_WORDS)
        .map(|index| session.words.word(index).load(Ordering::SeqCst))
        .collect();
    assert_eq!(words[0], 1, "the count of peers");
    assert_eq!(words[1], 10, "the length of the first id");
    assert_eq!(words[2], u64::from_le_bytes([1, 2, 3, 4, 5, 6, 7, 8]));
    assert_eq!(words[3], u64::from_le_bytes([9, 10, 0, 0, 0, 0, 0, 0]));
    assert_eq!(&words[4..10], &[0; 6]);
    assert_eq!(words[10], 42, "the LSN the peer acknowledged");
}

#[test]
fn a_session_that_drops_gives_up_its_write_checkpoint_and_peers_locks() {
    let fs = written(1);
    let (session, _file) = first_session(&fs);
    session.lock_write().unwrap();
    assert!(session.lock_checkpoint(false).unwrap());
    session.lock_peers().unwrap();
    let theirs = fs.open_side(&side_name(NAME)).unwrap();
    for lock in [SideLock::Write, SideLock::Checkpoint, SideLock::Peers] {
        assert!(!theirs.try_lock(lock, Lock::Exclusive).unwrap(), "{lock:?}");
    }
    drop(session);
    for lock in [SideLock::Write, SideLock::Checkpoint, SideLock::Peers] {
        assert!(
            theirs.try_lock(lock, Lock::Exclusive).unwrap(),
            "a dropped session kept {lock:?}"
        );
        theirs.unlock(lock).unwrap();
    }
}

// ast-grep-ignore
// A first process that creates the side file right after another open found none holds the database file until it is ready, which that open must join rather than take for an exclusive open.
#[test]
fn an_open_that_finds_no_side_file_joins_the_first_process_that_creates_one_before_it_does() {
    let fs = written(1);
    let first = Arc::new(std::sync::Mutex::new(None));
    let joined = within(
        "an open beside a first process that just created the side file".to_owned(),
        {
            let (fs, first) = (fs.clone(), Arc::clone(&first));
            move || {
                let (inner, slot) = (fs.clone(), Arc::clone(&first));
                on_missing_side(move || {
                    *slot.lock().unwrap() = Some(writer(&inner, EngineOptions::default()).unwrap());
                });
                writer(&fs, EngineOptions::default()).map(|second| second.session_slot())
            }
        },
    );
    assert!(first.lock().unwrap().is_some(), "the hook never ran");
    assert_eq!(joined.unwrap(), Some(1));
}

// ast-grep-ignore
// An open that is about to create the side file holds nothing another open could take for an exclusive open's, so an open that runs meanwhile starts the session and the first joins it.
#[test]
fn an_open_that_runs_while_another_is_about_to_create_the_side_file_starts_the_session() {
    let fs = written(1);
    let first = Arc::new(std::sync::Mutex::new(None));
    let joined = within(
        "an open beside one about to create the side file".to_owned(),
        {
            let (fs, first) = (fs.clone(), Arc::clone(&first));
            move || {
                let (inner, slot) = (fs.clone(), Arc::clone(&first));
                on_creating_side(move || {
                    *slot.lock().unwrap() = Some(writer(&inner, EngineOptions::default()));
                });
                writer(&fs, EngineOptions::default()).map(|second| second.session_slot())
            }
        },
    );
    let first = first.lock().unwrap().take().expect("the hook never ran");
    assert_eq!(first.unwrap().session_slot(), Some(0));
    assert_eq!(joined.unwrap(), Some(1));
}

#[test]
fn a_session_open_beside_an_exclusive_open_fails_at_once() {
    let fs = written(1);
    let exclusive = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let started = std::time::Instant::now();
    let refused = writer(&fs, EngineOptions::default()).unwrap_err();
    assert_eq!(kind(refused), ErrorKind::DatabaseAlreadyOpen);
    assert!(
        started.elapsed() < Duration::from_millis(100),
        "a session open waited {:?} beside an exclusive open",
        started.elapsed()
    );
    drop(exclusive);
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

const SEQUENCE_KEY: &[u8] = &[0xFF];
const DIFFERENTIAL_KEYS: u64 = 512;
const DIFFERENTIAL_PROCESSES: usize = 3;

// ast-grep-ignore
// A cache of a few blocks, so a snapshot reads its tree from the file and finds a block a checkpoint of another process reused.
fn uncached() -> EngineOptions {
    EngineOptions {
        cache_bytes: 2 * BLOCK,
        ..churning()
    }
}

// ast-grep-ignore
// A process of a session whose segments are long, so it preallocates past the records it appends, and one whose segments are short, so it rolls the log over often.
fn session_process(fs: &SimFs, rng: &mut Rng) -> Engine<SimFs> {
    let options = if rng.below(2) == 0 {
        long_segments()
    } else {
        uncached()
    };
    writer(fs, options).unwrap()
}

fn long_segments() -> EngineOptions {
    EngineOptions {
        segment_target: 4 << 20,
        wal_limit: 8 << 20,
        ..uncached()
    }
}

type Rows = Vec<(Vec<u8>, Vec<u8>)>;

type Changes = Vec<(u64, Option<Vec<u8>>)>;

// ast-grep-ignore
// One commit of the sequence: its puts and deletes, and the sequence key that names it, so a snapshot says which commit it reached.
fn apply_commit(
    write: &mut impl WriteTransaction,
    number: u64,
    changes: &[(u64, Option<Vec<u8>>)],
) {
    for (key, value) in changes {
        match value {
            Some(value) => write.put(Table::Nodes, &key.to_be_bytes(), value).unwrap(),
            None => write.delete(Table::Nodes, &key.to_be_bytes()).unwrap(),
        }
    }
    write
        .put(Table::Nodes, SEQUENCE_KEY, &number.to_be_bytes())
        .unwrap();
}

// ast-grep-ignore
// A read as the graph begins one: it catches the process up first, so it reads every commit of the session made before it.
fn read_as_the_graph_does(process: &Engine<SimFs>) -> <Engine<SimFs> as Storage>::Read<'_> {
    if process.is_behind() {
        process.catch_up().unwrap();
    }
    process.begin_read().unwrap()
}

// ast-grep-ignore
// A commit of a writer whose file system may fail from some sync on, as a process that dies at that step.
fn try_commit(
    process: &Engine<SimFs>,
    number: u64,
    changes: &[(u64, Option<Vec<u8>>)],
) -> Result<(), StorageError> {
    let mut write = process.begin_write()?;
    for (key, value) in changes {
        match value {
            Some(value) => write.put(Table::Nodes, &key.to_be_bytes(), value)?,
            None => write.delete(Table::Nodes, &key.to_be_bytes())?,
        }
    }
    write.put(Table::Nodes, SEQUENCE_KEY, &number.to_be_bytes())?;
    write.commit()
}

// ast-grep-ignore
// The named steps of a commit, a hand-over of the tail, and a checkpoint where a simulated writer dies, as the kill tests of real processes name them.
const DEATH_POINTS: [&str; 11] = [
    "commit-durable",
    "tail-published",
    "tail-taken-over",
    "segment-started",
    "checkpoint-lock-taken",
    "stage-written",
    "header-written",
    "header-published",
    "segments-removed",
    "compacted",
    "checkpoint-trimmed",
];

// ast-grep-ignore
// The steps of a checkpoint or a compaction, so a death at one of them counts as a death in checkpoint work, even in the checkpoint a commit runs inline.
const CHECKPOINT_WORK: [&str; 7] = [
    "checkpoint-lock-taken",
    "stage-written",
    "header-written",
    "header-published",
    "segments-removed",
    "compacted",
    "checkpoint-trimmed",
];

// ast-grep-ignore
// The steps that every checkpoint or compaction reaches, so a death armed at one of them always comes.
const CHECKPOINT_POINTS: [&str; 4] = [
    "checkpoint-lock-taken",
    "header-written",
    "header-published",
    "compacted",
];

// ast-grep-ignore
// A death at these steps unwinds out of the commit, since the steps after them touch no file, so only a panic stops the process before it publishes what it wrote. At the other steps the process dies as every later operation of its files fails, so its own error paths end the checkpoint it runs.
const PANICKING_POINTS: [&str; 4] = [
    "commit-durable",
    "tail-published",
    "tail-taken-over",
    "segment-started",
];

// ast-grep-ignore
// Where the deaths of a differential run landed.
#[derive(Debug, Default)]
struct Deaths {
    in_commit: u64,
    in_checkpoint: u64,
    durable_unreported: u64,
    of_every_process: u64,
    past_the_tail: u64,
    behind_past_the_tail: u64,
    pending_back: u64,
    dealt: u64,
}

// ast-grep-ignore
// Every process of the session dies at once, and as many open again, the first of them recovering the log.
fn every_process_dies(fs: &SimFs, processes: &mut Vec<Engine<SimFs>>, rng: &mut Rng) {
    fs.fail_after(0, Failure::FromThenOn);
    for process in processes.drain(..) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(process)));
    }
    fs.heal();
    while processes.len() < DIFFERENTIAL_PROCESSES {
        processes.push(session_process(fs, rng));
    }
}

// ast-grep-ignore
// A commit a dead writer made durable and never reported, which its survivors read as absent, may come back once every process died, as a crash of one process leaves it, unless a survivor committed since; it returns how many came back.
fn settle_pending(
    alone: &Engine<SimFs>,
    states: &mut Vec<Rows>,
    number: &mut u64,
    pending: &mut Option<Changes>,
    seen: u64,
) -> u64 {
    match pending.take() {
        Some(changes) if seen == *number + 1 => {
            *number += 1;
            let mut write = alone.begin_write().unwrap();
            apply_commit(&mut write, *number, &changes);
            write.commit().unwrap();
            states.push(rows_of(&alone.begin_read().unwrap()));
            1
        }
        _ => {
            assert_eq!(
                seen, *number,
                "a recovery found another commit than the last"
            );
            0
        }
    }
}

// ast-grep-ignore
// One more commit of the sequence, from `process` of the session and in the one process alone.
fn commit_in_both(
    alone: &Engine<SimFs>,
    states: &mut Vec<Rows>,
    number: &mut u64,
    process: &Engine<SimFs>,
    changes: &[(u64, Option<Vec<u8>>)],
) {
    *number += 1;
    try_commit(process, *number, changes).unwrap();
    let mut write = alone.begin_write().unwrap();
    apply_commit(&mut write, *number, changes);
    write.commit().unwrap();
    states.push(rows_of(&alone.begin_read().unwrap()));
}

fn rows_of(read: &impl ReadTransaction) -> Rows {
    read.scan_prefix(Table::Nodes, &[]).unwrap()
}

fn commit_seen(read: &impl ReadTransaction) -> u64 {
    read.get(Table::Nodes, SEQUENCE_KEY)
        .unwrap()
        .map_or(0, |bytes| u64::from_be_bytes(bytes.try_into().unwrap()))
}

fn random_changes(rng: &mut Rng) -> Vec<(u64, Option<Vec<u8>>)> {
    let count = if rng.below(4) == 0 { 32 } else { 4 };
    (0..1 + rng.below(count))
        .map(|_| {
            let key = rng.below(DIFFERENTIAL_KEYS);
            let value = (rng.below(4) != 0)
                .then(|| vec![rng.below(256) as u8; 1 + rng.below(300) as usize]);
            (key, value)
        })
        .collect()
}

// ast-grep-ignore
// The same commit sequence in one process and across a session of several, with checkpoints, closes and reopens in the session, must give the same tables at every commit any snapshot reached.
fn compare_one_process_with_a_session(seed: u64, rounds: u64, kills: bool) -> Deaths {
    let mut deaths = Deaths::default();
    let mut rng = Rng(seed);
    let alone = Engine::open(Arc::new(SimFs::new()), NAME, churning()).unwrap();
    let mut states: Vec<Rows> = vec![Vec::new()];
    let fs = SimFs::new();
    let mut processes: Vec<Engine<SimFs>> = (0..DIFFERENTIAL_PROCESSES)
        .map(|_| session_process(&fs, &mut rng))
        .collect();
    let mut number = 0;
    let mut pending: Option<Changes> = None;
    for round in 0..rounds {
        {
            let mut held = Vec::new();
            for _ in 0..1 + rng.below(40) {
                number += 1;
                let changes = random_changes(&mut rng);
                let mut write = alone.begin_write().unwrap();
                apply_commit(&mut write, number, &changes);
                write.commit().unwrap();
                states.push(rows_of(&alone.begin_read().unwrap()));
                let process = &processes[rng.below(DIFFERENTIAL_PROCESSES as u64) as usize];
                let mut write = process.begin_write().unwrap();
                apply_commit(&mut write, number, &changes);
                write.commit().unwrap();
                pending = None;
                match rng.below(10) {
                    0..=1 => processes[rng.below(DIFFERENTIAL_PROCESSES as u64) as usize]
                        .checkpoint()
                        .unwrap(),
                    2 => processes[rng.below(DIFFERENTIAL_PROCESSES as u64) as usize]
                        .compact()
                        .unwrap(),
                    3..=4 => {
                        let index = rng.below(DIFFERENTIAL_PROCESSES as u64) as usize;
                        let snapshot = read_as_the_graph_does(&processes[index]);
                        assert_eq!(
                            commit_seen(&snapshot),
                            number,
                            "seed {seed}, round {round}: a snapshot taken right after commit \
                             {number} began before it"
                        );
                        held.push(snapshot);
                        if rng.below(2) == 0 {
                            let other = &processes[(index + 1) % DIFFERENTIAL_PROCESSES];
                            for _ in 0..2 {
                                let changes: Vec<(u64, Option<Vec<u8>>)> = (0..64)
                                    .map(|_| {
                                        let key = rng.below(DIFFERENTIAL_KEYS);
                                        (key, Some(vec![rng.below(256) as u8; 300]))
                                    })
                                    .collect();
                                commit_in_both(&alone, &mut states, &mut number, other, &changes);
                                pending = None;
                                other.checkpoint().unwrap();
                                other.compact().unwrap();
                            }
                        }
                    }
                    _ => {}
                }
                for snapshot in &held {
                    let seen = commit_seen(snapshot);
                    assert_eq!(
                        rows_of(snapshot),
                        states[seen as usize],
                        "seed {seed}, round {round}: a snapshot at commit {seen} differs from \
                         the one process's tables there"
                    );
                }
            }
            for (index, process) in processes.iter().enumerate() {
                let read = read_as_the_graph_does(process);
                assert_eq!(
                    commit_seen(&read),
                    number,
                    "seed {seed}, round {round}: process {index} began a read before the \
                     newest commit"
                );
                assert_eq!(rows_of(&read), states[number as usize], "seed {seed}");
            }
        }
        let forced_checkpoint = kills && round == rounds / 3 && deaths.in_checkpoint == 0;
        let forced_past_the_tail = kills && round == rounds / 2 && deaths.past_the_tail == 0;
        let dies = (kills && rng.below(3) == 0) || forced_checkpoint || forced_past_the_tail;
        if dies && pending.is_some() {
            every_process_dies(&fs, &mut processes, &mut rng);
            deaths.of_every_process += 1;
            let seen = commit_seen(&read_as_the_graph_does(&processes[0]));
            deaths.pending_back +=
                settle_pending(&alone, &mut states, &mut number, &mut pending, seen);
        }
        let kind = if forced_checkpoint {
            2
        } else if forced_past_the_tail {
            4
        } else {
            deaths.dealt % 5
        };
        if dies && kind == 4 {
            deaths.dealt += 1;
            for behind_first in [true, false] {
                for process in processes.iter_mut().take(2) {
                    let long = writer(&fs, long_segments()).unwrap();
                    std::mem::replace(process, long).close().unwrap();
                }
                let changes = random_changes(&mut rng);
                commit_in_both(&alone, &mut states, &mut number, &processes[0], &changes);
                let victim = writer(&fs, uncached()).unwrap();
                let huge: Vec<(u64, Option<Vec<u8>>)> = (0..64)
                    .map(|key| (key, Some(vec![key as u8; 600])))
                    .collect();
                crate::engine::crash_point::die_at(Some((
                    "segment-started",
                    1,
                    Box::new(|| panic!("a simulated process died at segment-started")),
                )));
                let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    try_commit(&victim, number + 1, &huge)
                }));
                crate::engine::crash_point::die_at(None);
                assert!(
                    died.is_err(),
                    "seed {seed}, round {round}: a commit past the segment's end started no segment"
                );
                deaths.in_commit += 1;
                fs.fail_after(0, Failure::FromThenOn);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(victim)));
                fs.heal();
                let tail = processes[0].log_segment();
                let segments = crate::engine::wal::segment_files(&fs, NAME).unwrap();
                assert!(
                    segments.iter().any(|segment| *segment > tail),
                    "seed {seed}, round {round}: the dead writer left no segment past the tail \
                     {tail}: {segments:?}"
                );
                deaths.past_the_tail += 1;
                if behind_first {
                    deaths.behind_past_the_tail += 1;
                }
                let order = if behind_first { [1, 0] } else { [0, 1] };
                for index in order {
                    commit_in_both(
                        &alone,
                        &mut states,
                        &mut number,
                        &processes[index],
                        &[(rng.below(DIFFERENTIAL_KEYS), Some(vec![1]))],
                    );
                    let tail = processes[index].log_segment();
                    let segments = crate::engine::wal::segment_files(&fs, NAME).unwrap();
                    assert!(
                        segments.iter().all(|segment| *segment <= tail),
                        "seed {seed}, round {round}: a writer that took the tail over left a \
                         segment past its tail {tail} that a dead writer started: {segments:?}"
                    );
                }
                every_process_dies(&fs, &mut processes, &mut rng);
                deaths.of_every_process += 1;
                assert_eq!(
                    commit_seen(&read_as_the_graph_does(&processes[0])),
                    number,
                    "seed {seed}, round {round}: the session recovered another commit than the last"
                );
            }
        } else if dies {
            deaths.dealt += 1;
            let every = kind == 0 || (kind == 3 && rng.below(3) == 0);
            let victims: Vec<Engine<SimFs>> = if every {
                std::mem::take(&mut processes)
            } else {
                vec![processes.remove(rng.below(DIFFERENTIAL_PROCESSES as u64) as usize)]
            };
            let (point, hit) = match kind {
                0 => ("commit-durable", 1 + rng.below(2)),
                1 => ("commit-durable", 2 + rng.below(2)),
                2 => (
                    CHECKPOINT_POINTS[rng.below(CHECKPOINT_POINTS.len() as u64) as usize],
                    1,
                ),
                _ => (
                    DEATH_POINTS[rng.below(DEATH_POINTS.len() as u64) as usize],
                    1 + rng.below(3),
                ),
            };
            let fired = Arc::new(AtomicBool::new(false));
            let by_sync = kind == 3 && rng.below(3) == 0;
            if by_sync {
                fs.fail_sync_after(rng.below(16), Failure::FromThenOn);
            } else {
                let failing = fs.clone();
                let firing = Arc::clone(&fired);
                let death: crate::engine::crash_point::Death = if PANICKING_POINTS.contains(&point)
                {
                    Box::new(move || {
                        firing.store(true, Ordering::SeqCst);
                        panic!("a simulated process died at {point}")
                    })
                } else {
                    Box::new(move || {
                        firing.store(true, Ordering::SeqCst);
                        failing.fail_after(0, Failure::FromThenOn);
                    })
                };
                crate::engine::crash_point::die_at(Some((point, hit, death)));
            }
            let maintains = kind == 2 || rng.below(2) == 0;
            let steps = if kind == 3 { 1 + rng.below(8) } else { 8 };
            let mut attempted = Vec::new();
            let mut reported = 0;
            let victim = &victims[0];
            for step in 0..steps + 16 {
                if step >= steps && (by_sync || kind == 3 || fired.load(Ordering::SeqCst)) {
                    break;
                }
                let changes = random_changes(&mut rng);
                let attempt = number + attempted.len() as u64 + 1;
                attempted.push(changes);
                let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    try_commit(victim, attempt, attempted.last().unwrap())
                }));
                if fired.load(Ordering::SeqCst) || !matches!(committed, Ok(Ok(()))) {
                    if fired.load(Ordering::SeqCst) && CHECKPOINT_WORK.contains(&point) {
                        deaths.in_checkpoint += 1;
                    } else {
                        deaths.in_commit += 1;
                    }
                    break;
                }
                reported += 1;
                let maintained = match if maintains { step % 2 } else { 2 } {
                    0 => std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        victim.checkpoint()
                    })),
                    1 => {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| victim.compact()))
                    }
                    _ => Ok(Ok(())),
                };
                if fired.load(Ordering::SeqCst) || !matches!(maintained, Ok(Ok(()))) {
                    deaths.in_checkpoint += 1;
                    break;
                }
            }
            crate::engine::crash_point::die_at(None);
            if kind < 3 {
                assert!(
                    fired.load(Ordering::SeqCst),
                    "seed {seed}, round {round}: the death armed at {point}:{hit} never came"
                );
            }
            fs.fail_after(0, Failure::FromThenOn);
            for victim in victims {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(victim)));
            }
            fs.heal();
            if every {
                deaths.of_every_process += 1;
            }
            while processes.len() < DIFFERENTIAL_PROCESSES {
                processes.push(session_process(&fs, &mut rng));
            }
            let seen = commit_seen(&read_as_the_graph_does(&processes[0]));
            assert!(
                seen >= number + reported,
                "seed {seed}, round {round}: a writer that died lost a commit it reported: \
                 {seen} survived of {reported} reported after {number}"
            );
            assert!(
                seen <= number + attempted.len() as u64,
                "seed {seed}, round {round}: commit {seen} survived, past the {} attempted after \
                 {number}",
                attempted.len()
            );
            if seen > number + reported {
                deaths.durable_unreported += 1;
            }
            let unseen = attempted.split_off((seen - number) as usize);
            for changes in &attempted {
                number += 1;
                let mut write = alone.begin_write().unwrap();
                apply_commit(&mut write, number, changes);
                write.commit().unwrap();
                states.push(rows_of(&alone.begin_read().unwrap()));
            }
            pending = if every {
                None
            } else {
                unseen.into_iter().next()
            };
        } else if rng.below(3) == 0 {
            let index = rng.below(DIFFERENTIAL_PROCESSES as u64) as usize;
            processes.remove(index).close().unwrap();
            processes.push(session_process(&fs, &mut rng));
        }
    }
    for process in &processes {
        process.check().unwrap();
    }
    if kills {
        fs.fail_after(0, Failure::FromThenOn);
        for process in processes {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(process)));
        }
        fs.heal();
        deaths.of_every_process += 1;
    } else {
        for process in processes {
            process.close().unwrap();
        }
    }
    let reopened = Engine::open(Arc::new(fs), NAME, churning()).unwrap();
    let seen = commit_seen(&reopened.begin_read().unwrap());
    deaths.pending_back += settle_pending(&alone, &mut states, &mut number, &mut pending, seen);
    assert_eq!(
        rows_of(&reopened.begin_read().unwrap()),
        states[number as usize],
        "seed {seed}: the file reopened alone differs from the one process's tables"
    );
    reopened.check().unwrap();
    deaths
}

// ast-grep-ignore
// Deaths that never land inside a commit, a checkpoint, or the window between a durable record and its report test nothing the runs without deaths miss.
fn assert_deaths_landed(deaths: &Deaths) {
    assert!(
        deaths.in_commit > 0,
        "no death landed inside a commit: {deaths:?}"
    );
    assert!(
        deaths.in_checkpoint > 0,
        "no death landed inside a checkpoint: {deaths:?}"
    );
    assert!(
        deaths.durable_unreported > 0,
        "no death left a durable commit unreported: {deaths:?}"
    );
    assert!(
        deaths.behind_past_the_tail > 0 && deaths.behind_past_the_tail < deaths.past_the_tail,
        "no writer died once it started a segment past the tail, both before a writer at the \
         tail and before one behind it took the tail over: {deaths:?}"
    );
    assert!(
        deaths.of_every_process > 0,
        "no round killed every process: {deaths:?}"
    );
}

#[test]
fn a_commit_sequence_across_a_session_reads_as_it_does_in_one_process() {
    let seed = crate::test_scale::seed();
    let mut deaths = Deaths::default();
    for case in 0..u64::from(crate::test_scale::cases(4)) {
        let more = compare_one_process_with_a_session(seed.wrapping_add(case), 12, true);
        deaths.in_commit += more.in_commit;
        deaths.in_checkpoint += more.in_checkpoint;
        deaths.durable_unreported += more.durable_unreported;
        deaths.of_every_process += more.of_every_process;
        deaths.past_the_tail += more.past_the_tail;
        deaths.behind_past_the_tail += more.behind_past_the_tail;
        deaths.pending_back += more.pending_back;
        deaths.dealt += more.dealt;
    }
    assert_deaths_landed(&deaths);
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn long_seeded_runs_of_a_session_with_deaths_read_as_one_process_does() {
    let seed = crate::test_scale::seed();
    for case in 0..u64::from(crate::test_scale::cases(1).min(8)) {
        let deaths = compare_one_process_with_a_session(seed.wrapping_add(case), 200, true);
        assert_deaths_landed(&deaths);
    }
}

fn segmented() -> EngineOptions {
    EngineOptions {
        segment_target: 4096,
        checkpoint: crate::engine::store::CheckpointMode::Inline,
        ..EngineOptions::default()
    }
}

#[test]
fn a_catch_up_that_fails_after_it_applied_records_still_moves_the_follow_epoch() {
    let mut failed_after_applying = 0;
    for operations in 0..400 {
        let fs = SimFs::new();
        let writer = writer(&fs, segmented()).unwrap();
        put_round(&writer, 1, 64);
        let follower = reader(&fs, 0).unwrap();
        for round in 2..6 {
            put_round(&writer, round, 64);
        }
        let (epoch, position) = (follower.follow_epoch(), follower.position());
        fs.fail_after(operations, Failure::Once);
        let caught = follower.catch_up();
        fs.heal();
        if follower.position() != position {
            assert_ne!(
                follower.follow_epoch(),
                epoch,
                "a catch-up failing after {operations} operations applied records unannounced"
            );
            failed_after_applying += usize::from(caught.is_err());
        }
        drop(follower);
        drop(writer);
    }
    assert!(
        failed_after_applying > 0,
        "no catch-up failed after it applied records"
    );
}

// ast-grep-ignore
// A writer with large segments makes a commit durable past the published end of its segment and dies before it publishes it, and a writer with small segments takes the tail over and rolls into a new segment for its next commit, so the dead record stays where a follower of the old segment reads next.
fn a_survivor_rolls_past_a_dead_writers_record(fs: &SimFs) -> Rolled {
    let roomy = |target: u64| EngineOptions {
        segment_target: target,
        wal_limit: 64 << 20,
        memtable_limit: 64 << 20,
        ..churning()
    };
    let victim = writer(fs, roomy(4 << 20)).unwrap();
    let survivor = writer(fs, roomy(4096)).unwrap();
    let follower = writer(fs, roomy(4096)).unwrap();
    let big: Changes = (0..8).map(|key| (key, Some(vec![1; 300]))).collect();
    let mut before = (0, 0);
    for number in 1..=8 {
        try_commit(&victim, number, &big).unwrap();
        if number == 7 {
            let (_, lsn, chain) = victim.position();
            before = (lsn, chain);
        }
    }
    drop(read_as_the_graph_does(&follower));
    crate::engine::crash_point::die_at(Some((
        "commit-durable",
        1,
        Box::new(|| panic!("a simulated process died at commit-durable")),
    )));
    let dead: Changes = (0..8).map(|key| (key, Some(vec![0xDE; 300]))).collect();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        try_commit(&victim, 9, &dead)
    }));
    crate::engine::crash_point::die_at(None);
    assert!(died.is_err());
    let segment = victim.log_segment();
    fs.fail_after(0, Failure::FromThenOn);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(victim)));
    fs.heal();
    let left = segment_bytes(fs, segment);
    let live: Changes = (0..8).map(|key| (key, Some(vec![0x5A; 300]))).collect();
    try_commit(&survivor, 9, &live).unwrap();
    assert!(
        survivor.log_segment() > segment,
        "the survivor's commit must roll into a new segment, past the dead record"
    );
    Rolled {
        survivor,
        follower,
        segment,
        left,
        before,
    }
}

// ast-grep-ignore
// What a_survivor_rolls_past_a_dead_writers_record leaves: the two live processes, the segment the dead writer left its record in with that segment's bytes as it left them, and the LSN and chain hash of a commit before the last one ahead of its death, so changes served after it start in that segment.
struct Rolled {
    survivor: Engine<SimFs>,
    follower: Engine<SimFs>,
    segment: u64,
    left: Vec<u8>,
    before: (u64, u64),
}

// ast-grep-ignore
// The chain hash that the changes a process serves after `before` end at, so it matches that process's own only when it served its own records.
fn served_chain(process: &Engine<SimFs>, (lsn, chain): (u64, u64)) -> u64 {
    process
        .read_changes(lsn, chain, usize::MAX)
        .unwrap()
        .iter()
        .fold(chain, |chain, record| {
            crate::engine::wal_format::chain_after(chain, record)
        })
}

fn every_live_process_dies(fs: &SimFs, processes: Vec<Engine<SimFs>>) {
    fs.fail_after(0, Failure::FromThenOn);
    for process in processes {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(process)));
    }
    fs.heal();
}

fn sequence_of(read: &impl ReadTransaction) -> Option<u64> {
    read.get(Table::Nodes, SEQUENCE_KEY)
        .unwrap()
        .map(|value| u64::from_be_bytes(value.as_slice().try_into().unwrap()))
}

fn segment_bytes(fs: &SimFs, segment: u64) -> Vec<u8> {
    let file = fs
        .open(
            &crate::engine::wal::segment_name(NAME, segment),
            BlockSize::new(WAL_BLOCK).unwrap(),
        )
        .unwrap();
    let mut bytes = vec![0; usize::try_from(file.block_count().unwrap()).unwrap() * WAL_BLOCK];
    file.read(0, &mut bytes).unwrap();
    bytes
}

fn first_of_node(read: &impl ReadTransaction) -> Option<u8> {
    read.get(Table::Nodes, &0u64.to_be_bytes())
        .unwrap()
        .map(|value| value[0])
}

#[test]
fn a_follower_reads_the_survivors_commit_and_not_a_dead_writers_record_in_an_older_segment() {
    let fs = SimFs::new();
    let rolled = a_survivor_rolls_past_a_dead_writers_record(&fs);
    rolled.follower.catch_up().unwrap();
    assert_eq!(
        first_of_node(&read_as_the_graph_does(&rolled.follower)),
        Some(0x5A),
        "the follower read the dead writer's unreported commit in place of the reported one"
    );
    let joiner = reader(&fs, 0).unwrap();
    assert_eq!(
        first_of_node(&joiner.begin_read().unwrap()),
        Some(0x5A),
        "a joiner read the dead writer's unreported commit in place of the reported one"
    );
    assert_eq!(
        served_chain(&rolled.survivor, rolled.before),
        rolled.survivor.position().2,
        "the survivor served the dead writer's record as a change in place of its own"
    );
}

#[test]
fn a_writer_that_takes_the_tail_over_leaves_no_record_past_it_for_the_next_recovery() {
    let fs = SimFs::new();
    let rolled = a_survivor_rolls_past_a_dead_writers_record(&fs);
    for number in 10..=11 {
        let changes: Changes = vec![(0, Some(vec![number as u8; 300]))];
        try_commit(&rolled.survivor, number, &changes).unwrap();
    }
    every_live_process_dies(&fs, vec![rolled.survivor, rolled.follower]);
    let recovered = writer(&fs, churning()).unwrap();
    assert_eq!(
        sequence_of(&recovered.begin_read().unwrap()),
        Some(11),
        "a recovery after every process died read the dead writer's record past the tail it \
         left"
    );
    recovered.check().unwrap();
}

// ast-grep-ignore
// No segment follows the dead record here, so no bound on a segment keeps a recovery from reading it: only the write that began after the death and cleared it does.
#[test]
fn a_write_begun_after_a_death_clears_the_dead_record_even_when_it_commits_nothing() {
    let fs = SimFs::new();
    let roomy = EngineOptions {
        segment_target: 4 << 20,
        wal_limit: 64 << 20,
        memtable_limit: 64 << 20,
        ..churning()
    };
    let victim = writer(&fs, roomy).unwrap();
    let survivor = writer(&fs, roomy).unwrap();
    let big: Changes = (0..8).map(|key| (key, Some(vec![1; 300]))).collect();
    for number in 1..=8 {
        try_commit(&victim, number, &big).unwrap();
    }
    crate::engine::crash_point::die_at(Some((
        "commit-durable",
        1,
        Box::new(|| panic!("a simulated process died at commit-durable")),
    )));
    let dead: Changes = (0..8).map(|key| (key, Some(vec![0xDE; 300]))).collect();
    let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        try_commit(&victim, 9, &dead)
    }));
    crate::engine::crash_point::die_at(None);
    assert!(died.is_err());
    every_live_process_dies(&fs, vec![victim]);
    drop(survivor.begin_write().unwrap());
    every_live_process_dies(&fs, vec![survivor]);
    let recovered = writer(&fs, churning()).unwrap();
    assert_eq!(
        sequence_of(&recovered.begin_read().unwrap()),
        Some(8),
        "a recovery brought back a commit that a writer that died left past the tail, after a \
         write of the session began"
    );
    recovered.check().unwrap();
}

#[test]
fn every_reader_of_the_log_reads_no_record_of_a_segment_past_where_the_next_segment_starts() {
    let fs = SimFs::new();
    let rolled = a_survivor_rolls_past_a_dead_writers_record(&fs);
    let file = fs
        .open(
            &crate::engine::wal::segment_name(NAME, rolled.segment),
            BlockSize::new(WAL_BLOCK).unwrap(),
        )
        .unwrap();
    file.write(0, &rolled.left).unwrap();
    rolled.follower.catch_up().unwrap();
    assert_eq!(
        first_of_node(&read_as_the_graph_does(&rolled.follower)),
        Some(0x5A),
        "the follower read a record of an older segment at an LSN the next segment holds"
    );
    let joiner = reader(&fs, 0).unwrap();
    assert_eq!(
        first_of_node(&joiner.begin_read().unwrap()),
        Some(0x5A),
        "a joiner read a record of an older segment at an LSN the next segment holds"
    );
    assert_eq!(
        served_chain(&rolled.survivor, rolled.before),
        rolled.survivor.position().2,
        "the survivor served a record of an older segment at an LSN the next segment holds"
    );
    every_live_process_dies(&fs, vec![rolled.survivor, rolled.follower, joiner]);
    let recovered = writer(&fs, churning()).unwrap();
    assert_eq!(
        first_of_node(&recovered.begin_read().unwrap()),
        Some(0x5A),
        "a recovery read a record of an older segment at an LSN the next segment holds"
    );
    recovered.check().unwrap();
}

// ast-grep-ignore
// Commits of 64 values of 300 bytes, so the tree outgrows a stage and a checkpoint writes it in stages.
fn wide_changes(rng: &mut Rng) -> Vec<(u64, Option<Vec<u8>>)> {
    (0..64)
        .map(|_| {
            let key = rng.below(DIFFERENTIAL_KEYS);
            (key, Some(vec![rng.below(256) as u8; 300]))
        })
        .collect()
}

// ast-grep-ignore
// Arms a death at `point` that fails every later operation of the file system, as a death mid-checkpoint does, and says whether it came.
fn arm_failing_death(fs: &SimFs, point: &'static str) -> Arc<AtomicBool> {
    let failing = fs.clone();
    let fired = Arc::new(AtomicBool::new(false));
    let firing = Arc::clone(&fired);
    crate::engine::crash_point::die_at(Some((
        point,
        1,
        Box::new(move || {
            firing.store(true, Ordering::SeqCst);
            failing.fail_after(0, Failure::FromThenOn);
        }),
    )));
    fired
}

// ast-grep-ignore
// A writer dies after a stage of its checkpoint wrote a header that no other process adopts, the next process to checkpoint dies right after its trim, and then every process dies, so the file reopens from whichever header outranks the rest.
#[test]
fn every_process_dying_after_a_trim_over_a_dead_stage_leaves_a_file_that_opens() {
    for seed in 0..u64::from(crate::test_scale::cases(20)) {
        let fs = SimFs::new();
        let mut rng = Rng(seed + 1);
        let mut processes: Vec<Engine<SimFs>> = (0..DIFFERENTIAL_PROCESSES)
            .map(|_| session_process(&fs, &mut rng))
            .collect();
        let mut number = 0;
        let reported = std::cell::Cell::new(0);
        for _ in 0..60 {
            number += 1;
            try_commit(&processes[0], number, &wide_changes(&mut rng)).unwrap();
            reported.set(number);
        }
        processes[0].checkpoint().unwrap();
        let victim = processes.remove(0);
        let staged = arm_failing_death(&fs, "stage-written");
        for _ in 0..40 {
            if staged.load(Ordering::SeqCst) {
                break;
            }
            number += 1;
            let changes = wide_changes(&mut rng);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if try_commit(&victim, number, &changes).is_ok() {
                    reported.set(number);
                    let _ = victim.checkpoint();
                }
            }));
        }
        crate::engine::crash_point::die_at(None);
        fs.fail_after(0, Failure::FromThenOn);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(victim)));
        fs.heal();
        assert!(
            staged.load(Ordering::SeqCst),
            "seed {seed}: no checkpoint of the writer ran in stages"
        );
        let next = &processes[0];
        let trimmed = arm_failing_death(&fs, "checkpoint-trimmed");
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if try_commit(next, number + 1, &[(1, Some(vec![1]))]).is_ok() {
                reported.set(number + 1);
                let _ = next.checkpoint();
            }
        }));
        crate::engine::crash_point::die_at(None);
        assert!(
            trimmed.load(Ordering::SeqCst),
            "seed {seed}: the next checkpoint never reached its trim"
        );
        every_process_dies(&fs, &mut processes, &mut rng);
        for process in processes.drain(..) {
            process.close().unwrap();
        }
        let reopened = Engine::open(Arc::new(fs), NAME, churning()).unwrap();
        reopened.check().unwrap();
        assert!(
            commit_seen(&reopened.begin_read().unwrap()) >= reported.get(),
            "seed {seed}: the file opened without a commit reported before every process died"
        );
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(5), "never: {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

fn gate_held(side: &dyn SideFile) -> bool {
    let free = side.try_lock(SideLock::Gate, Lock::Exclusive).unwrap();
    if free {
        side.unlock(SideLock::Gate).unwrap();
    }
    !free
}

// ast-grep-ignore
// The last process holds the session lock exclusively from leave_last until it drops, while an open that holds the gate waits for that lock shared, so a closer that then waited for the gate would wait for that open forever.
#[test]
fn an_open_arriving_while_the_last_process_closes_never_deadlocks_with_it() {
    let fs = written(1);
    let (last, _file) = first_session(&fs);
    assert!(last.leave_last().unwrap(), "the only process is the last");
    let opener_fs = fs.clone();
    let (opened_tx, opened_rx) = mpsc::channel();
    thread::spawn(move || {
        let opened = Engine::open_read_only(Arc::new(opener_fs), NAME, EngineOptions::default())
            .map(|engine| engine.session_slot());
        let _ = opened_tx.send(opened.map_err(|error| error.to_string()));
    });
    let probe = fs.open_side(&side_name(NAME)).unwrap();
    wait_until("the gate is held", || gate_held(&*probe));
    let (closed_tx, closed_rx) = mpsc::channel();
    thread::spawn(move || {
        drop(last);
        let _ = closed_tx.send(());
    });
    assert!(
        closed_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the last process never finished closing: it waits for the gate the opener holds"
    );
    let opened = opened_rx.recv_timeout(Duration::from_secs(5));
    assert!(opened.is_ok(), "the opener never finished: {opened:?}");
}

// ast-grep-ignore
// The same over the operating system's open-file-description locks, where two OsFs of one directory in one test process stand for two processes, since such locks of two descriptions conflict.
#[cfg(target_os = "linux")]
#[test]
fn over_os_locks_an_open_arriving_while_the_last_process_closes_never_deadlocks_with_it() {
    use crate::engine::os_fs::OsFs;
    let directory = tempfile::tempdir().unwrap();
    let engine = Engine::open(
        Arc::new(OsFs::new(directory.path())),
        NAME,
        EngineOptions::default(),
    )
    .unwrap();
    engine.close().unwrap();
    let fs = OsFs::new(directory.path());
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a local directory takes side files");
    };
    let header = crate::engine::store::read_header(&file).unwrap().0;
    let identity = Identity {
        build: 0,
        database_id: header.database_id,
        file: file.identity().unwrap(),
    };
    let last = elected.finish(&file, identity, header.generation).unwrap();
    last.publish_header(&header);
    last.ready().unwrap();
    assert!(last.leave_last().unwrap(), "the only process is the last");
    let path = directory.path().to_owned();
    let (opened_tx, opened_rx) = mpsc::channel();
    thread::spawn(move || {
        let fs = OsFs::new(&path);
        let file = fs
            .open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap();
        let joined = join(&fs, NAME, &file).map(|joined| matches!(joined, Joined::Session(_)));
        let _ = opened_tx.send(joined.map_err(|error| error.to_string()));
    });
    let probe = OsFs::new(directory.path())
        .open_side(&side_name(NAME))
        .unwrap();
    wait_until("the gate is held", || gate_held(&*probe));
    let (closed_tx, closed_rx) = mpsc::channel();
    thread::spawn(move || {
        drop(last);
        let _ = closed_tx.send(());
    });
    assert!(
        closed_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the last process never finished closing: it waits for the gate the opener holds"
    );
    let opened = opened_rx.recv_timeout(Duration::from_secs(5));
    assert!(opened.is_ok(), "the opener never finished: {opened:?}");
}

// ast-grep-ignore
// The same through the engine: a read-only open arrives while the last writer of a session runs the checkpoint of its close.
#[test]
fn a_read_only_open_during_the_last_writers_closing_checkpoint_never_hangs_both() {
    let fs = written(1);
    let options = EngineOptions {
        checkpoint: crate::engine::store::CheckpointMode::Inline,
        ..EngineOptions::default()
    };
    let last = Engine::open_shared(Arc::new(fs.clone()), NAME, options).unwrap();
    let mut write = last.begin_write().unwrap();
    write.put(Table::Nodes, &[9], &[9]).unwrap();
    write.commit().unwrap();
    let (opened_tx, opened_rx) = mpsc::channel();
    let (closed_tx, closed_rx) = mpsc::channel();
    let closer_fs = fs.clone();
    thread::spawn(move || {
        let hook_fs = closer_fs.clone();
        crate::engine::crash_point::die_at(Some((
            "checkpoint-lock-taken",
            1,
            Box::new(move || {
                let opener_fs = hook_fs.clone();
                thread::spawn(move || {
                    let opened =
                        Engine::open_read_only(Arc::new(opener_fs), NAME, EngineOptions::default())
                            .map(|engine| engine.session_slot());
                    let _ = opened_tx.send(opened.map_err(|error| error.to_string()));
                });
                let probe = hook_fs.open_side(&side_name(NAME)).unwrap();
                wait_until("the gate is held", || gate_held(&*probe));
            }),
        )));
        drop(last);
        let _ = closed_tx.send(());
    });
    assert!(
        closed_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
        "the last writer never finished closing"
    );
    let opened = opened_rx.recv_timeout(Duration::from_secs(5));
    assert!(
        opened.is_ok(),
        "the read-only open never finished: {opened:?}"
    );
}

// ast-grep-ignore
// A writer that dies between publishing the tail and its last LSN leaves the session's last commit one record behind the tail, which every later writer must repair under the write lock rather than refuse as corrupt.
#[test]
fn a_writer_that_dies_between_the_tail_and_the_log_end_leaves_a_session_the_next_writer_goes_on_with()
 {
    let fs = SimFs::new();
    let roomy = EngineOptions {
        memtable_limit: 64 << 20,
        wal_limit: 64 << 20,
        ..churning()
    };
    let dying = writer(&fs, roomy).unwrap();
    put_round(&dying, 1, 4);
    let keeper = reader(&fs, 0).unwrap();
    put_round(&dying, 2, 4);
    let words = fs.open_side(&side_name(NAME)).unwrap().map(false).unwrap();
    let end = words.word(Field::LogEnd.index()).load(Ordering::SeqCst);
    words
        .word(Field::LogEnd.index())
        .store(end - 1, Ordering::SeqCst);
    drop(dying);
    let survivor = writer(&fs, roomy).unwrap();
    assert_eq!(round_in(&read_as_the_graph_does(&survivor), 4), 2);
    put_round(&survivor, 3, 4);
    let other = writer(&fs, roomy).unwrap();
    put_round(&other, 4, 4);
    assert_eq!(round_in(&read_as_the_graph_does(&survivor), 4), 4);
    assert_eq!(round_in(&read_as_the_graph_does(&keeper), 4), 4);
}

// ast-grep-ignore
// A joiner that loaded the published header and has not stored its generation yet sees another process publish newer checkpoints and compact, and still reads every commit whole, since the generation it claimed with its slot keeps every tree from it on.
#[test]
fn a_joiner_reads_every_commit_whole_when_checkpoints_land_between_loading_a_header_and_holding_it()
{
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, churning()).unwrap());
    for round in 1..5 {
        put_round(&writer_engine, round, 64);
    }
    writer_engine.checkpoint().unwrap();
    let churner = Arc::clone(&writer_engine);
    crate::engine::crash_point::die_at(Some((
        "header-loaded",
        1,
        Box::new(move || {
            for round in 5..9 {
                put_round(&churner, round, 64);
                churner.checkpoint().unwrap();
                churner.compact().unwrap();
            }
        }),
    )));
    let joined = reader(&fs, 0);
    crate::engine::crash_point::die_at(None);
    let joiner = joined.unwrap();
    joiner.catch_up().unwrap();
    assert_eq!(round_seen(&joiner, 64), 8);
    joiner.check().unwrap();
}

// ast-grep-ignore
// Rolls the log of `writer` over once more every time this thread reads the log's bounds, `left` more times, and counts the reads.
fn roll_at_every_bound_read(writer: Arc<Engine<SimFs>>, reads: Arc<AtomicU64>, left: u64) {
    if left == 0 {
        return;
    }
    crate::engine::crash_point::die_at(Some((
        "bound-read",
        1,
        Box::new(move || {
            let round = 100 + reads.fetch_add(1, Ordering::SeqCst);
            put_round(&writer, round, 64);
            roll_at_every_bound_read(writer, reads, left - 1);
        }),
    )));
}

// ast-grep-ignore
// A process reads the log's end before the published tail, so a tail that moves into a new segment between the two reads still bounds a scan that reaches that end.
#[test]
fn a_catch_up_whose_tail_moves_into_a_new_segment_between_its_bound_reads_completes_at_once() {
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, churning()).unwrap());
    put_round(&writer_engine, 1, 64);
    let follower = reader(&fs, 0).unwrap();
    put_round(&writer_engine, 2, 64);
    let reads = Arc::new(AtomicU64::new(0));
    roll_at_every_bound_read(Arc::clone(&writer_engine), Arc::clone(&reads), 20);
    let caught = follower.catch_up();
    crate::engine::crash_point::die_at(None);
    caught.unwrap();
    assert!(
        reads.load(Ordering::SeqCst) <= 2,
        "a catch-up read the log's bounds {} times while the tail moved between its reads",
        reads.load(Ordering::SeqCst)
    );
    assert!(round_seen(&follower, 64) >= 2);
}

// ast-grep-ignore
// A join reads the log's end before the published tail too, so a tail that moves into a new segment between the two reads still bounds the replay of a process that joins.
#[test]
fn a_join_whose_tail_moves_into_a_new_segment_between_its_bound_reads_completes_at_once() {
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, churning()).unwrap());
    put_round(&writer_engine, 1, 64);
    put_round(&writer_engine, 2, 64);
    let reads = Arc::new(AtomicU64::new(0));
    roll_at_every_bound_read(Arc::clone(&writer_engine), Arc::clone(&reads), 20);
    let joined = reader(&fs, 0);
    crate::engine::crash_point::die_at(None);
    assert!(
        joined.is_ok() && reads.load(Ordering::SeqCst) <= 2,
        "a join read the log's bounds {} times while the tail moved between its reads: {:?}",
        reads.load(Ordering::SeqCst),
        joined.err()
    );
}

// ast-grep-ignore
// A small log segment for each commit of a round, and no checkpoint but the ones a test asks for, so each checkpoint lets go of the segments of exactly the commits it covers.
fn checkpointed_by_hand() -> EngineOptions {
    EngineOptions {
        memtable_limit: u64::MAX / 4,
        wal_limit: u64::MAX / 4,
        ..churning()
    }
}

// ast-grep-ignore
// Commits a round to `writer`, checkpoints it, and commits again so the checkpoint lets its log go, every time this thread reads the log's bounds, `left` more times, and counts the reads.
fn release_at_every_bound_read(writer: Arc<Engine<SimFs>>, reads: Arc<AtomicU64>, left: u64) {
    if left == 0 {
        return;
    }
    crate::engine::crash_point::die_at(Some((
        "bound-read",
        1,
        Box::new(move || {
            let round = 100 + reads.fetch_add(1, Ordering::SeqCst);
            put_round(&writer, round, 64);
            writer.checkpoint().unwrap();
            put_round(&writer, round, 64);
            release_at_every_bound_read(writer, reads, left - 1);
        }),
    )));
}

// ast-grep-ignore
// A catch-up holds the log it reads in its slot, so a checkpoint that another process writes while it reads, and every one after, keeps that log, and the catch-up adopts at most the checkpoint that came before it held the log.
#[test]
fn a_catch_up_that_checkpoints_race_at_every_read_of_the_log_still_completes() {
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, checkpointed_by_hand()).unwrap());
    put_round(&writer_engine, 1, 64);
    let follower = reader(&fs, 0).unwrap();
    put_round(&writer_engine, 2, 64);
    let reads = Arc::new(AtomicU64::new(0));
    release_at_every_bound_read(Arc::clone(&writer_engine), Arc::clone(&reads), 20);
    let caught = follower.catch_up();
    crate::engine::crash_point::die_at(None);
    caught.unwrap();
    assert!(
        reads.load(Ordering::SeqCst) <= 2,
        "a catch-up read the log {} times while checkpoints let it go",
        reads.load(Ordering::SeqCst)
    );
    follower.check().unwrap();
}

// ast-grep-ignore
// A join holds the log it replays in its slot too, so checkpoints that race every replay cost it at most one more.
#[test]
fn a_join_that_checkpoints_race_at_every_replay_still_completes() {
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, checkpointed_by_hand()).unwrap());
    put_round(&writer_engine, 1, 64);
    put_round(&writer_engine, 2, 64);
    let reads = Arc::new(AtomicU64::new(0));
    release_at_every_bound_read(Arc::clone(&writer_engine), Arc::clone(&reads), 20);
    let joined = reader(&fs, 0);
    crate::engine::crash_point::die_at(None);
    assert!(
        joined.is_ok() && reads.load(Ordering::SeqCst) <= 2,
        "a join replayed the log {} times while checkpoints let it go: {:?}",
        reads.load(Ordering::SeqCst),
        joined.err()
    );
    joined.unwrap().check().unwrap();
}

// ast-grep-ignore
// Commits to `writer` and checkpoints it every time this thread has just pinned a checkpoint, `left` more times.
fn checkpoint_at_every_pin(writer: Arc<Engine<SimFs>>, left: u64) {
    if left == 0 {
        return;
    }
    crate::engine::crash_point::die_at(Some((
        "pin-taken",
        1,
        Box::new(move || {
            put_round(&writer, left % 200, 1);
            writer.checkpoint().unwrap();
            checkpoint_at_every_pin(writer, left - 1);
        }),
    )));
}

// ast-grep-ignore
// A pin that checkpoints outrun at every try gives up as a storage failure that a host may try again, since nothing is damaged.
#[test]
fn a_pin_that_checkpoints_outrun_at_every_try_fails_as_storage_not_corrupt_data() {
    let fs = SimFs::new();
    let writer_engine = Arc::new(writer(&fs, checkpointed_by_hand()).unwrap());
    put_round(&writer_engine, 1, 1);
    let follower = reader(&fs, 0).unwrap();
    let tries = crate::engine::store::JOIN_TRIES as u64;
    checkpoint_at_every_pin(Arc::clone(&writer_engine), tries + 1);
    let pinned = follower.pin().map(|_| ());
    crate::engine::crash_point::die_at(None);
    assert_eq!(kind(pinned.unwrap_err()), ErrorKind::Storage);
    assert!(follower.pin().is_ok());
}

// ast-grep-ignore
// A writer stores the tail's words before the log's end, so a process that reads between the two stores finds a tail at least as far as the end it reads.
#[test]
fn a_catch_up_between_the_two_stores_of_a_published_tail_completes() {
    let fs = SimFs::new();
    let writer_engine = writer(&fs, churning()).unwrap();
    put_round(&writer_engine, 1, 64);
    let follower = Arc::new(reader(&fs, 0).unwrap());
    let between = Arc::clone(&follower);
    let caught = Arc::new(std::sync::Mutex::new(None));
    let outcome = Arc::clone(&caught);
    crate::engine::crash_point::die_at(Some((
        "tail-words-written",
        1,
        Box::new(move || {
            *outcome.lock().unwrap() = Some(between.catch_up().map_err(|error| error.to_string()));
        }),
    )));
    put_round(&writer_engine, 2, 64);
    crate::engine::crash_point::die_at(None);
    let caught = caught.lock().unwrap().take();
    assert_eq!(
        caught,
        Some(Ok(())),
        "a catch-up between the tail's two stores failed"
    );
    follower.catch_up().unwrap();
    assert_eq!(round_seen(&follower, 64), 2);
}

// ast-grep-ignore
// A writer of the session pins the newest checkpoint for a snapshot, not its own older one, since another process may already have released the log after its own.
#[test]
fn a_snapshot_a_writer_takes_after_another_writers_checkpoint_keeps_the_log_after_it() {
    let options = EngineOptions {
        segment_target: 4096,
        memtable_limit: 1 << 30,
        wal_limit: 64 << 10,
        ..churning()
    };
    let fs = SimFs::new();
    let first = writer(&fs, options).unwrap();
    let second = writer(&fs, options).unwrap();
    for round in 1..=80 {
        put_round(&second, round, 8);
    }
    second.checkpoint().unwrap();
    second.compact().unwrap();
    let export = first.export(&[]).unwrap();
    let (lsn, chain) = (export.position(), export.chain());
    assert!(
        lsn > 0,
        "the snapshot pinned the writer's own first checkpoint"
    );
    second
        .read_changes(lsn, chain, usize::MAX)
        .unwrap_or_else(|error| {
            panic!("a replica of the snapshot at LSN {lsn} cannot follow: {error}")
        });
    drop(export);
    put_round(&first, 81, 8);
    second.catch_up().unwrap();
    assert_eq!(round_seen(&second, 8), 81);
}

#[test]
fn a_joiner_whose_identity_differs_from_the_side_file_names_what_differs() {
    let fs = SimFs::new();
    let first = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&first, 1, 4);
    let words = fs.open_side(&side_name(NAME)).unwrap().map(false).unwrap();
    for (field, named) in [
        (Field::Build, "another build or layout"),
        (Field::DatabaseLow, "another database"),
        (Field::FileLow, "another file"),
    ] {
        let word = words.word(field.index());
        let kept = word.load(Ordering::SeqCst);
        word.store(kept ^ 1, Ordering::SeqCst);
        let error = writer(&fs, EngineOptions::default()).unwrap_err();
        word.store(kept, Ordering::SeqCst);
        let message = error.to_string();
        assert_eq!(kind(error), ErrorKind::DatabaseAlreadyOpen);
        assert!(message.contains(named), "{field:?}: {message}");
    }
    put_round(&writer(&fs, EngineOptions::default()).unwrap(), 2, 4);
}

// ast-grep-ignore
// A writer of the session that died may have started the next segment's file, which the next writer removes once it takes the write lock, and its roll-over removes such a file again before it creates the segment, which a file laid there inside the write pins.
#[test]
fn a_session_writer_rolls_over_onto_a_number_a_file_already_holds() {
    let fs = SimFs::new();
    let options = EngineOptions {
        segment_target: 4096,
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        checkpoint: crate::engine::store::CheckpointMode::Inline,
        ..EngineOptions::default()
    };
    let engine = writer(&fs, options).unwrap();
    put_round(&engine, 0, 4);
    let active = *crate::engine::wal::segment_files(&fs, NAME)
        .unwrap()
        .last()
        .unwrap();
    let mut write = engine.begin_write().unwrap();
    let file = fs
        .create(
            &crate::engine::wal::segment_name(NAME, active + 1),
            BlockSize::new(WAL_BLOCK).unwrap(),
        )
        .unwrap();
    file.write(0, &vec![0xab; WAL_BLOCK]).unwrap();
    drop(file);
    for key in 0..64_u64 {
        write
            .put(Table::Nodes, &key.to_be_bytes(), &[7; 200])
            .unwrap();
    }
    write.commit().unwrap();
    let reached = *crate::engine::wal::segment_files(&fs, NAME)
        .unwrap()
        .last()
        .unwrap();
    assert!(reached > active, "the log never rolled over past {active}");
    engine.close().unwrap();
    let engine = writer(&fs, options).unwrap();
    let read = engine.begin_read().unwrap();
    assert_eq!(
        read.get(Table::Nodes, &63_u64.to_be_bytes()).unwrap(),
        Some(vec![7; 200])
    );
}

// ast-grep-ignore
// A tree an idle peer still reaches keeps every slot freed after it from reuse, so a copy of the live data then could free nothing and only grow the file, until the peer adopts the newer checkpoints.
#[test]
fn compactions_beside_a_peer_that_holds_an_older_tree_never_grow_the_file() {
    let blocks = |fs: &SimFs| {
        fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap()
            .block_count()
            .unwrap()
    };
    let alone = {
        let fs = SimFs::new();
        let a = writer(&fs, EngineOptions::default()).unwrap();
        put_round(&a, 0, 4);
        a.compact().unwrap();
        blocks(&fs)
    };
    let extent = u64::from(crate::engine::layout::EXTENT_BLOCKS);
    let fs = SimFs::new();
    let a = writer(&fs, EngineOptions::default()).unwrap();
    let b = Arc::new(writer(&fs, EngineOptions::default()).unwrap());
    let peer = Arc::clone(&b);
    let adopting: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = peer.catch_up();
    });
    a.on_adoption_wait(Some(Arc::clone(&adopting)));
    put_round(&a, 0, 4);
    a.compact().unwrap();
    let start = blocks(&fs);
    assert!(
        start <= alone + 64,
        "a compaction beside a peer that adopts its checkpoints left {start} blocks, where one \
         alone leaves {alone}"
    );
    let read = b.begin_read().unwrap();
    let mut held = Vec::new();
    for round in 1..=6 {
        put_round(&a, round, 4);
        a.compact().unwrap();
        held.push(blocks(&fs));
    }
    assert!(
        held.iter().all(|seen| *seen <= alone + 64),
        "compactions beside a peer's read grew the file from {alone} blocks: {held:?}"
    );
    drop(read);
    a.on_adoption_wait(None);
    let mut late = Vec::new();
    for round in 7..=14 {
        put_round(&a, round, 4);
        b.catch_up().unwrap();
        let unadopted = b.hold_catch_up();
        a.compact().unwrap();
        drop(unadopted);
        late.push(blocks(&fs));
    }
    assert!(
        late.iter().all(|seen| *seen <= alone + 2 * extent + 64),
        "compactions beside a peer that adopted nothing while they ran grew the file past two \
         extents from {alone}: {late:?}"
    );
    assert!(
        late[4..].iter().max() <= late[..4].iter().max(),
        "compactions beside a peer that adopted nothing while they ran kept growing the file: {late:?}"
    );
    a.on_adoption_wait(Some(adopting));
    let mut prompt = Vec::new();
    for round in 15..=20 {
        put_round(&a, round, 4);
        a.compact().unwrap();
        prompt.push(blocks(&fs));
    }
    a.on_adoption_wait(None);
    assert!(
        prompt.iter().all(|seen| *seen <= alone + 64),
        "compactions beside a peer that adopted each of their checkpoints kept more of the file \
         than one alone, {alone} blocks: {prompt:?}"
    );
    b.catch_up().unwrap();
    assert_eq!(round_seen(&b, 4), 20);
    a.check().unwrap();
}

// ast-grep-ignore
// A peer whose follow thread runs late adopts each copy only after half the wait's pauses, which is no reason to give up on it, so the compaction still shrinks the file as far as one alone.
#[test]
fn compactions_beside_a_peer_that_adopts_late_shrink_the_file_as_far_as_one_alone() {
    let blocks = |fs: &SimFs| {
        fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap()
            .block_count()
            .unwrap()
    };
    let alone = {
        let fs = SimFs::new();
        let a = writer(&fs, EngineOptions::default()).unwrap();
        put_round(&a, 0, 4);
        a.compact().unwrap();
        blocks(&fs)
    };
    let fs = SimFs::new();
    let a = writer(&fs, EngineOptions::default()).unwrap();
    let b = writer(&fs, EngineOptions::default()).unwrap();
    let (ask, asked) = mpsc::channel::<mpsc::Sender<()>>();
    let pauses = std::sync::atomic::AtomicU32::new(0);
    a.on_adoption_wait(Some(Arc::new(move || {
        if pauses.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
            > crate::engine::store::ADOPTION_PAUSES / 2
        {
            let (done, adopted) = mpsc::channel();
            ask.send(done).unwrap();
            adopted.recv().unwrap();
            pauses.store(0, std::sync::atomic::Ordering::Relaxed);
        }
    })));
    let mut seen = Vec::new();
    for round in 0..4 {
        put_round(&a, round, 4);
        b.catch_up().unwrap();
        thread::scope(|scope| {
            let mut held = b.hold_catch_up();
            let compaction = scope.spawn(|| a.compact().unwrap());
            while !compaction.is_finished() {
                if let Ok(done) = asked.recv_timeout(Duration::from_millis(1)) {
                    drop(held);
                    b.catch_up().unwrap();
                    held = b.hold_catch_up();
                    done.send(()).unwrap();
                }
            }
        });
        seen.push(blocks(&fs));
    }
    a.on_adoption_wait(None);
    assert!(
        seen.iter().all(|blocks| *blocks <= alone + 64),
        "compactions beside a peer that adopted each copy late left more of the file than one \
         alone, {alone} blocks: {seen:?}"
    );
    a.check().unwrap();
}

// ast-grep-ignore
// A process that waits for the checkpoint lock adopts no checkpoint before it takes the lock, so the compaction that holds the lock must not wait for it to adopt one, or the two wait for each other until the compaction's bound runs out.
#[test]
fn a_process_that_waits_for_the_checkpoint_lock_counts_as_adopted_until_it_takes_it() {
    let fs = written(1);
    let (holder, _file) = first_session(&fs);
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(&fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    let header = crate::engine::store::read_header(&file).unwrap().0;
    let identity = Identity {
        build: 0,
        database_id: header.database_id,
        file: file.identity().unwrap(),
    };
    let waiter = elected.finish(&file, identity, header.generation).unwrap();
    let later = header.generation + 1;
    assert!(!holder.others_adopted(later));
    assert!(holder.lock_checkpoint(false).unwrap());
    thread::scope(|scope| {
        let waiting = scope.spawn(|| waiter.lock_checkpoint(true).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !holder.others_adopted(later) && Instant::now() < deadline {
            thread::yield_now();
        }
        let counted = holder.others_adopted(later);
        holder.unlock_checkpoint().unwrap();
        assert!(waiting.join().unwrap());
        assert!(
            counted,
            "a process waiting for the checkpoint lock still held up the holder's wait"
        );
    });
    assert!(
        !holder.others_adopted(later),
        "a process that took the checkpoint lock still counted as waiting for it"
    );
    waiter.unlock_checkpoint().unwrap();
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_steady_session_of_two_writers_and_a_reader_keeps_its_files_bounded() {
    let fs = SimFs::new();
    let options = EngineOptions {
        segment_target: 16 << 10,
        memtable_limit: 32 << 10,
        wal_limit: 128 << 10,
        checkpoint: crate::engine::store::CheckpointMode::Inline,
        cache_bytes: 64 * BLOCK,
        ..EngineOptions::default()
    };
    let writers = [writer(&fs, options).unwrap(), writer(&fs, options).unwrap()];
    let reader = Engine::open_read_only(Arc::new(fs.clone()), NAME, options).unwrap();
    let rounds = u64::from(crate::test_scale::cases(300));
    let mut used = Vec::new();
    for round in 0..rounds {
        let held = (round % 3 == 0).then(|| reader.begin_read().unwrap());
        for (index, engine) in writers.iter().enumerate() {
            let mut write = engine.begin_write().unwrap();
            for key in 0..48_u64 {
                write
                    .put(
                        Table::Nodes,
                        &(key * 2 + index as u64).to_be_bytes(),
                        &vec![round as u8; 100 + (key as usize * 37) % 900],
                    )
                    .unwrap();
            }
            write.commit().unwrap();
        }
        if round % 5 == 4 {
            writers[(round / 5) as usize % 2].compact().unwrap();
        }
        if round % 7 == 6 {
            writers[(round / 7) as usize % 2].checkpoint().unwrap();
        }
        drop(held);
        reader.catch_up().unwrap();
        used.push(fs.used());
    }
    let third = used.len() / 3;
    let middle = *used[third..2 * third].iter().max().unwrap();
    let last = *used[2 * third..].iter().max().unwrap();
    eprintln!("session files: middle peak {middle}, last peak {last}");
    for engine in &writers {
        engine.check().unwrap();
    }
}

// ast-grep-ignore
// Beside a peer that cannot adopt while a compaction runs, the first copy must take the free slots it may reuse, since the second copy cannot reuse what the first emptied, or the copy lands above all the old data and the file holds a third extent.
#[test]
fn a_first_copy_beside_a_peer_that_adopts_nothing_takes_the_free_slots_it_may_reuse() {
    let fs = SimFs::new();
    let blocks = || {
        fs.open(NAME, crate::engine::store::block_size().unwrap())
            .unwrap()
            .block_count()
            .unwrap()
    };
    let extent = u64::from(crate::engine::layout::EXTENT_BLOCKS);
    let a = writer(&fs, EngineOptions::default()).unwrap();
    let b = writer(&fs, EngineOptions::default()).unwrap();
    put_round(&a, 0, 4);
    a.compact().unwrap();
    b.catch_up().unwrap();
    let alone = blocks();
    let mut seen = Vec::new();
    for round in 1..=6 {
        put_round(&a, round, 4);
        a.checkpoint().unwrap();
        b.catch_up().unwrap();
        let unadopted = b.hold_catch_up();
        a.compact().unwrap();
        drop(unadopted);
        seen.push(blocks());
        b.catch_up().unwrap();
    }
    assert!(
        seen.iter().all(|seen| *seen <= alone + 2 * extent + 64),
        "compactions beside a peer that adopted nothing while they ran took a third extent from \
         {alone} blocks: {seen:?}"
    );
    assert_eq!(round_seen(&b, 4), 6);
    a.check().unwrap();
}

fn with_corrupt_headers(fs: &SimFs) {
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    for slot in 0..2 {
        file.write(slot, &[7; BLOCK]).unwrap();
    }
}

#[test]
fn a_first_process_that_fails_before_it_finishes_leaves_no_side_file() {
    let fs = written(1);
    with_corrupt_headers(&fs);
    assert_eq!(kind(reader(&fs, 0).unwrap_err()), ErrorKind::CorruptData);
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "a read-only open left a side file"
    );
    assert_eq!(
        kind(writer(&fs, EngineOptions::default()).unwrap_err()),
        ErrorKind::CorruptData
    );
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "an open with multi-process access left a side file"
    );
}

#[test]
fn a_joiner_that_fails_before_it_finishes_leaves_the_session_to_its_members() {
    let fs = written(1);
    let member = reader(&fs, 0).unwrap();
    assert_eq!(
        kind(reader(&fs, 1).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
    assert!(fs.names().unwrap().contains(&side_name(NAME)));
    let second = reader(&fs, 0).unwrap();
    assert_eq!(second.session_slot(), Some(1));
    drop((member, second));
    assert!(!fs.names().unwrap().contains(&side_name(NAME)));
}

#[test]
fn a_first_process_that_cannot_lock_the_database_file_removes_the_side_file_it_elected_over() {
    let fs = written(1);
    fs.create(
        &side_name(NAME),
        crate::engine::store::block_size().unwrap(),
    )
    .unwrap();
    let holder = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    holder.lock().unwrap();
    assert_eq!(
        kind(reader(&fs, 0).unwrap_err()),
        ErrorKind::DatabaseAlreadyOpen
    );
    assert!(
        !fs.names().unwrap().contains(&side_name(NAME)),
        "left the side file"
    );
}
