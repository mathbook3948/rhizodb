use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use super::*;
use crate::engine::any_fs::AnyFs;
use crate::engine::sim_fs::SimFs;
use crate::engine::store::Engine;
use crate::engine::store::EngineOptions;
use crate::graph::Access;
use crate::graph::Graph;
use crate::graph::NodeRecord;
use crate::graph::PropertyKey;
use crate::graph::RelationshipType;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::Table;
use crate::storage::WriteTransaction;
use crate::value::PropertyValue;

const NAME: &str = "graph.rhizo";

fn writer(fs: &SimFs) -> Result<Engine<SimFs>, EngineError> {
    Engine::open_shared(Arc::new(fs.clone()), NAME, EngineOptions::default())
}

fn put(engine: &Engine<SimFs>, key: u8) {
    let mut write = engine.begin_write().unwrap();
    write.put(Table::Nodes, &[key], &[key]).unwrap();
    write.commit().unwrap();
}

fn has(engine: &Engine<SimFs>, key: u8) -> bool {
    engine
        .begin_read()
        .unwrap()
        .get(Table::Nodes, &[key])
        .unwrap()
        .is_some()
}

// ast-grep-ignore
// A process of the session that holds nothing but its slot, so the session outlives the writers a test closes.
fn bystander(fs: &SimFs) -> Session {
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    assert!(!elected.is_first());
    let header = elected.published_header().unwrap().unwrap();
    let identity = Identity {
        build: 0,
        database_id: header.database_id,
        file: file.identity().unwrap(),
    };
    elected.finish(&file, identity, header.generation).unwrap()
}

// ast-grep-ignore
// A writer killed between publishing the tail and the log end leaves the tail naming a durable record that the log end does not reach yet, and the next writer must still open and write.
#[test]
fn a_writer_killed_between_its_tail_and_its_log_end_leaves_the_session_writable() {
    let fs = SimFs::new();
    let first = writer(&fs).unwrap();
    put(&first, 1);
    let keeper = bystander(&fs);
    let end_before = keeper.log_end();
    put(&first, 2);
    let tail = keeper.published_tail().unwrap();
    assert_eq!(tail.next_lsn, end_before + 2);
    drop(first);
    keeper
        .words
        .word(Field::LogEnd.index())
        .store(end_before, Ordering::Release);
    let next = writer(&fs)
        .unwrap_or_else(|error| panic!("the next writer of the session cannot open: {error}"));
    let mut write = next.begin_write().unwrap_or_else(|error| {
        panic!("the next writer of the session cannot begin a write: {error}")
    });
    write.put(Table::Nodes, &[3], &[3]).unwrap();
    write.commit().unwrap();
    assert!(has(&next, 3));
}

// ast-grep-ignore
// The same for a writer that was open all along, whose follower may or may not have caught up with the dead writer's last commit before the log end went back.
#[test]
fn a_surviving_writer_goes_on_after_another_writer_is_killed_between_its_tail_and_its_log_end() {
    let fs = SimFs::new();
    let first = writer(&fs).unwrap();
    put(&first, 1);
    let survivor = writer(&fs).unwrap();
    let keeper = bystander(&fs);
    let end_before = keeper.log_end();
    put(&first, 2);
    drop(first);
    keeper
        .words
        .word(Field::LogEnd.index())
        .store(end_before, Ordering::Release);
    thread::sleep(Duration::from_millis(250));
    let outcome = survivor.begin_write().map(|mut write| {
        write.put(Table::Nodes, &[3], &[3]).unwrap();
        write.commit()
    });
    match outcome {
        Ok(Ok(())) => {}
        Ok(Err(error)) => panic!("the survivor cannot commit: {error}"),
        Err(error) => panic!("the survivor cannot begin a write: {error}"),
    }
}

fn old_format_database(fs: &SimFs, format: u32) {
    let engine = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
    let graph = Graph::open_as(engine, Access::Writer).unwrap();
    relationships(&graph);
    let mut previous = graph.storage().begin_write().unwrap();
    crate::graph::tests::store_as_format(format, &mut previous);
    previous.commit().unwrap();
    drop(graph);
}

fn relationships(graph: &Graph<Engine<SimFs>>) {
    let mut write = graph.write().unwrap();
    let rel_type = write.intern_token::<RelationshipType>("R").unwrap();
    let key = write.intern_token::<PropertyKey>("k").unwrap();
    let nodes: Vec<_> = (0..40)
        .map(|_| {
            write
                .create_node(NodeRecord {
                    labels: BTreeSet::new(),
                    properties: BTreeMap::new(),
                })
                .unwrap()
        })
        .collect();
    for index in 0..20_000usize {
        let mut record = crate::graph::RelationshipRecord {
            rel_type,
            source: nodes[index % nodes.len()],
            target: nodes[index * 7 % nodes.len()],
            properties: BTreeMap::new(),
        };
        record
            .properties
            .insert(key, PropertyValue::Integer(index as i64));
        write.create_relationship(&record).unwrap();
    }
    write.commit().unwrap();
}

fn held_out() -> EngineOptions {
    EngineOptions {
        admit_after_open: true,
        ..EngineOptions::default()
    }
}

fn shared_writer(fs: &SimFs) -> Result<Engine<AnyFs>, EngineError> {
    Engine::open_shared(Arc::new(AnyFs::Sim(fs.clone())), NAME, held_out())
}

// ast-grep-ignore
// The first process keeps the gate through the graph upgrade it runs at open, so a read-only open that arrives meanwhile waits and then reads the upgraded graph instead of refusing it.
#[test]
fn a_read_only_open_waits_for_the_first_writers_upgrade_at_open() {
    let fs = SimFs::new();
    old_format_database(&fs, 15);
    let first = shared_writer(&fs).unwrap();
    let waiting = {
        let fs = fs.clone();
        thread::spawn(move || {
            let engine = Engine::open_read_only(Arc::new(AnyFs::Sim(fs)), NAME, held_out())
                .map_err(|error| error.to_string())?;
            crate::database::graph_on(engine, false)
                .map(drop)
                .map_err(|error| error.to_string())
        })
    };
    thread::sleep(Duration::from_millis(200));
    let joined_early = waiting.is_finished();
    let graph = crate::database::graph_on(first, false).unwrap();
    let outcome = waiting.join().unwrap();
    drop(graph);
    assert!(
        !joined_early,
        "a read-only open joined before the first writer's upgrade at open ended: {outcome:?}"
    );
    outcome.unwrap();
}

// ast-grep-ignore
// A second writer that opens while the first upgrades waits at the gate rather than resuming the same upgrade beside it, and the file ends upgraded and whole.
#[test]
fn two_writers_opening_an_old_format_at_once_leave_it_upgraded_and_whole() {
    for round in 0..6 {
        let fs = SimFs::new();
        old_format_database(&fs, 15);
        let first = shared_writer(&fs).unwrap();
        let other = {
            let fs = fs.clone();
            thread::spawn(move || {
                let second = shared_writer(&fs).map_err(|error| error.to_string())?;
                crate::database::graph_on(second, false).map_err(|error| error.to_string())
            })
        };
        let mine = crate::database::graph_on(first, false).map_err(|error| error.to_string());
        let theirs = other.join().unwrap();
        let mine = mine.unwrap_or_else(|error| panic!("round {round}: first: {error}"));
        let theirs = theirs.unwrap_or_else(|error| panic!("round {round}: second: {error}"));
        drop(theirs);
        mine.read()
            .unwrap()
            .check_integrity()
            .map(|violations| assert_eq!(violations, vec![], "round {round}"))
            .unwrap();
        mine.check_relationship_chunks()
            .unwrap_or_else(|error| panic!("round {round}: {error}"));
        drop(mine);
        let alone = Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap();
        let graph = Graph::open_as(alone, Access::Writer)
            .unwrap_or_else(|error| panic!("round {round}: reopen: {error}"));
        graph.check_relationship_chunks().unwrap();
        let format = graph
            .storage()
            .begin_read()
            .unwrap()
            .get(Table::Metadata, b"format_version")
            .unwrap()
            .unwrap();
        assert_eq!(
            u32::from_be_bytes(format.try_into().unwrap()),
            crate::graph::FORMAT_VERSION,
            "round {round}"
        );
    }
}

fn alone_session(fs: &SimFs) -> (Session, <SimFs as FileSystem>::File) {
    let file = fs
        .open(NAME, crate::engine::store::block_size().unwrap())
        .unwrap();
    let Joined::Session(elected) = join(fs, NAME, &file).unwrap() else {
        panic!("a sim directory takes side files");
    };
    assert!(elected.is_first());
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

fn bounded<T: Send + 'static>(what: &str, run: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, finished) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(run());
    });
    finished
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("{what} hung"))
}

// ast-grep-ignore
// The last process of a session holds the session lock exclusively from leave_last on, so an open that waits for the gate meanwhile and the last process's drop must both finish rather than each wait for the other.
#[test]
fn an_open_during_the_last_writers_close_and_that_close_both_finish() {
    let fs = SimFs::new();
    drop(Engine::open(Arc::new(fs.clone()), NAME, EngineOptions::default()).unwrap());
    let (last, file) = alone_session(&fs);
    assert!(last.leave_last().unwrap(), "the only process is the last");
    let opening = {
        let fs = fs.clone();
        thread::spawn(move || {
            let file = fs
                .open(NAME, crate::engine::store::block_size().unwrap())
                .unwrap();
            join(&fs, NAME, &file).map(|joined| matches!(joined, Joined::Session(_)))
        })
    };
    thread::sleep(Duration::from_millis(50));
    bounded(
        "the last process's drop beside an open waiting at the gate",
        move || {
            drop(file);
            drop(last);
        },
    );
    let opened = opening.join().unwrap();
    assert!(
        matches!(opened, Ok(true)),
        "the open that waited at the gate starts the next session: {opened:?}"
    );
}

// ast-grep-ignore
// The same through the engine: a writer that closes as the last process of its session while a read-only open arrives at a different moment of that close in each round.
#[test]
fn a_reader_opening_while_the_last_writer_closes_never_hangs() {
    for round in 0..40 {
        let fs = SimFs::new();
        let options = EngineOptions {
            checkpoint: crate::engine::store::CheckpointMode::Inline,
            ..EngineOptions::default()
        };
        let writer = Engine::open_shared(Arc::new(fs.clone()), NAME, options).unwrap();
        for key in 0..=200u8 {
            put(&writer, key);
        }
        let opener = {
            let fs = fs.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_micros(200 * round));
                drop(Engine::open_read_only(
                    Arc::new(fs),
                    NAME,
                    EngineOptions::default(),
                ));
            })
        };
        bounded(
            &format!("round {round}: the last writer's close"),
            move || {
                drop(writer);
            },
        );
        bounded(&format!("round {round}: the read-only open"), move || {
            opener.join().unwrap();
        });
    }
}
