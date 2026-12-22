mod support;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

#[test]
fn maintenance_fails_on_the_thread_that_holds_the_write_transaction() {
    let db = db();
    let write = db.begin_write().unwrap();
    assert_eq!(
        db.compact().unwrap_err().kind(),
        ErrorKind::WriteTransactionOnThisThread
    );
    assert_eq!(
        db.check().unwrap_err().kind(),
        ErrorKind::WriteTransactionOnThisThread
    );
    drop(write);
}

#[test]
fn a_check_passes_after_one_statement_deletes_every_relationship_of_a_hub_and_its_neighbours() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    let db = Database::open(&path).unwrap();
    run(&db, "UNWIND range(1, 560) AS i CREATE (:N {i: i})");
    run(
        &db,
        "MATCH (h:N {i: 1}) MATCH (n:N) WHERE n.i > 100 CREATE (h)-[:V]->(n)",
    );
    run(
        &db,
        "MATCH (a:N) WHERE a.i >= 2 AND a.i <= 7 MATCH (b:N {i: 100}) CREATE (a)-[:V]->(b)",
    );
    db.check().unwrap();
    run(&db, "MATCH ()-[r:V]->() DELETE r");
    db.check().unwrap();
    assert_eq!(
        single(&db, "MATCH ()-[r]->() RETURN count(r)"),
        Value::Integer(0)
    );
    drop(db);
    let reopened = Database::open(&path).unwrap();
    reopened.check().unwrap();
    run(
        &reopened,
        "MATCH (a:N {i: 9}), (b:N {i: 10}) CREATE (a)-[:V]->(b)",
    );
    reopened.check().unwrap();
    assert_eq!(
        single(&reopened, "MATCH ()-[r]->() RETURN count(r)"),
        Value::Integer(1)
    );
}

fn count(db: &Database) -> Value {
    single(db, "MATCH (n) RETURN count(*)")
}

fn fill(db: &Database) {
    run(
        db,
        "UNWIND range(1, 20000) AS i CREATE (:Item {i: i, text: 'item number ' + toString(i), pad: 'x' + toString(i * 7919)})",
    );
}

fn fill_with_long_values(db: &Database) {
    let long = Value::String("v".repeat(3000));
    db.execute(
        "UNWIND range(1, 4000) AS i CREATE (:Doc {i: i, body: $long + toString(i)})",
        &Parameters::from([("long".to_owned(), long)]),
    )
    .unwrap();
}

#[test]
fn compacting_gives_back_the_space_of_deleted_values_and_keeps_every_node() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    let db = Database::open(&path).unwrap();
    fill_with_long_values(&db);
    db.compact().unwrap();
    let full = db.stats().unwrap();
    run(&db, "MATCH (n:Doc) WHERE n.i % 100 <> 0 DETACH DELETE n");
    db.compact().unwrap();
    let compacted = db.stats().unwrap();
    assert!(
        compacted.file_bytes * 2 < full.file_bytes,
        "{full:?} then {compacted:?}"
    );
    assert!(
        compacted.live_bytes * 10 < full.live_bytes,
        "{full:?} then {compacted:?}"
    );
    assert!(
        compacted.live_extents < full.live_extents,
        "{full:?} then {compacted:?}"
    );
    assert_eq!(compacted.free_extents, 0, "{compacted:?}");
    assert_eq!(count(&db), Value::Integer(40));
    assert_eq!(
        single(&db, "MATCH (n:Doc {i: 300}) RETURN size(n.body)"),
        Value::Integer(3003)
    );
    db.check().unwrap();
    drop(db);
    let reopened = Database::open(&path).unwrap();
    reopened.check().unwrap();
    assert_eq!(count(&reopened), Value::Integer(40));
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        compacted.file_bytes
    );
}

#[test]
fn closing_after_deleting_nearly_everything_gives_the_space_back_and_keeps_the_rest() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    {
        let db = Database::open(&path).unwrap();
        fill_with_long_values(&db);
    }
    let loaded = std::fs::metadata(&path).unwrap().len();
    {
        let db = Database::open(&path).unwrap();
        run(&db, "MATCH (n:Doc) WHERE n.i % 100 <> 0 DETACH DELETE n");
    }
    let closed = std::fs::metadata(&path).unwrap().len();
    assert!(
        closed * 4 < loaded,
        "the file kept {closed} of {loaded} bytes after the deletes"
    );
    let db = Database::open(&path).unwrap();
    db.check().unwrap();
    assert_eq!(count(&db), Value::Integer(40));
    assert_eq!(
        single(&db, "MATCH (n:Doc {i: 300}) RETURN size(n.body)"),
        Value::Integer(3003)
    );
}

#[test]
fn stats_answer_on_the_thread_that_holds_the_write_transaction() {
    let db = db();
    let mut write = db.begin_write().unwrap();
    write
        .execute("CREATE (:Item {i: 1})", &Parameters::new())
        .unwrap();
    assert!(db.stats().is_ok());
    write.commit().unwrap();
}

#[test]
fn stats_count_the_log_and_the_cache() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path().join("graph.db")).unwrap();
    run(&db, "CREATE (:Item {i: 1})");
    let written = db.stats().unwrap();
    assert!(written.wal_bytes > 0, "{written:?}");
    fill(&db);
    db.compact().unwrap();
    let compacted = db.stats().unwrap();
    assert!(compacted.live_extents > 0, "{compacted:?}");
    assert!(compacted.file_bytes > 0, "{compacted:?}");
    for _ in 0..3 {
        assert_eq!(count(&db), Value::Integer(20001));
    }
    let read = db.stats().unwrap();
    assert!(read.cache_hits > compacted.cache_hits, "{read:?}");
}

#[test]
fn reads_on_other_threads_see_every_node_while_compactions_run() {
    let db = db();
    fill(&db);
    run(&db, "MATCH (n:Item) WHERE n.i % 2 = 0 DETACH DELETE n");
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    assert_eq!(count(&db), Value::Integer(10000));
                    assert_eq!(
                        single(&db, "MATCH (n:Item {i: 9999}) RETURN n.text"),
                        Value::String("item number 9999".to_owned())
                    );
                }
            });
        }
        for _ in 0..4 {
            db.compact().unwrap();
            db.check().unwrap();
        }
        done.store(true, Ordering::Relaxed);
    });
}

#[test]
fn a_writer_on_another_thread_waits_for_a_compaction_and_both_land() {
    let db = db();
    fill(&db);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for i in 0..50 {
                run(&db, &format!("CREATE (:Late {{i: {i}}})"));
            }
        });
        for _ in 0..3 {
            db.compact().unwrap();
        }
        writer.join().unwrap();
    });
    db.check().unwrap();
    assert_eq!(count(&db), Value::Integer(20050));
}

#[test]
fn a_check_finds_a_damaged_page_that_no_query_read() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    {
        let db = Database::open(&path).unwrap();
        fill(&db);
        db.compact().unwrap();
    }
    let pristine = std::fs::read(&path).unwrap();
    let written: Vec<usize> = pristine
        .chunks(4096)
        .enumerate()
        .skip(2)
        .filter(|(_, block)| block.iter().any(|byte| *byte != 0))
        .map(|(block, _)| block)
        .collect();
    assert!(written.len() > 8, "{} blocks written", written.len());
    let step = written.len().div_ceil(24);
    let mut refused = 0;
    for block in written.iter().step_by(step) {
        let copy = directory.path().join(format!("damaged-{block}.db"));
        let mut bytes = pristine.clone();
        bytes[block * 4096 + 100] ^= 0x40;
        std::fs::write(&copy, &bytes).unwrap();
        match Database::open(&copy) {
            Err(error) => assert_eq!(error.kind(), ErrorKind::CorruptData, "block {block}"),
            Ok(db) => {
                assert_eq!(
                    db.check().unwrap_err().kind(),
                    ErrorKind::CorruptData,
                    "block {block}"
                );
                refused += 1;
            }
        }
    }
    assert!(refused > 0);
}

#[test]
fn a_graph_whose_nodes_come_and_go_stays_the_same_size() {
    let db = db();
    let text = Parameters::from([("text".to_owned(), Value::String("t".repeat(200)))]);
    let sizes: Vec<u64> = (0..12)
        .map(|_| {
            db.execute(
                "UNWIND range(1, 4096) AS i CREATE (:Churn {i: i, text: $text + toString(i)})",
                &text,
            )
            .unwrap();
            run(&db, "MATCH (n:Churn) WHERE n.i <= 4032 DELETE n");
            run(&db, "MATCH (n:Churn) DELETE n");
            db.compact().unwrap();
            db.stats().unwrap().live_bytes
        })
        .collect();
    assert!(sizes[11] <= sizes[3] + (16 << 10), "{sizes:?}");
    db.check().unwrap();
}

#[test]
fn a_graph_whose_nodes_change_labels_over_and_over_stays_the_same_size() {
    let db = db();
    run(&db, "UNWIND range(0, 1999) AS i CREATE (:Base {i: i})");
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut below = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let sizes: Vec<u64> = (0..20)
        .map(|_| {
            for label in 0..16 {
                run(&db, &format!("MATCH (n:L{label}) REMOVE n:L{label}"));
            }
            for _ in 0..200 {
                let label = below(16);
                let from = below(1995);
                run(
                    &db,
                    &format!(
                        "MATCH (n:Base) WHERE n.i >= {from} AND n.i < {from} + 5 SET n:L{label}"
                    ),
                );
            }
            db.compact().unwrap();
            db.stats().unwrap().live_bytes
        })
        .collect();
    assert!(sizes[19] <= sizes[4] + (4 << 10), "{sizes:?}");
    db.check().unwrap();
}

fn long_values(db: &Database, bytes: usize, count: i64, round: i64) {
    for i in 0..count {
        let value = format!("{round:04}{i:04}{}", "v".repeat(bytes - 8));
        db.execute(
            "MERGE (b:Blob {i: $i}) SET b.v = $v",
            &Parameters::new().with("i", i).with("v", value),
        )
        .unwrap();
    }
}

#[test]
fn values_of_any_length_around_an_extent_pack_and_a_compaction_never_grows_the_file() {
    const MIB: usize = 1 << 20;
    const EXTENT: u64 = 4 << 20;
    let packed = |stats: &rhizodb::DatabaseStats, bytes: usize, when: &str| {
        assert!(
            stats.file_bytes * 100 <= stats.live_bytes * 115 + EXTENT * 100,
            "{bytes} bytes {when}: a file of {} for {} live",
            stats.file_bytes,
            stats.live_bytes
        );
    };
    for bytes in [
        1000 << 10,
        1500 << 10,
        2 * MIB,
        2 * MIB + 1,
        3000 << 10,
        4 * MIB,
        4 * MIB + 1,
        8 * MIB,
    ] {
        let db = Database::in_memory().unwrap();
        let count = (16 * MIB / bytes).max(4) as i64;
        long_values(&db, bytes, count, 0);
        db.compact().unwrap();
        packed(&db.stats().unwrap(), bytes, "after a load");
        long_values(&db, bytes, count, 1);
        let before = db.stats().unwrap().file_bytes;
        db.compact().unwrap();
        let rewritten = db.stats().unwrap();
        assert!(
            rewritten.file_bytes <= before,
            "{bytes} bytes: compacting grew the file from {before} to {}",
            rewritten.file_bytes
        );
        packed(&rewritten, bytes, "after a rewrite");
        db.check().unwrap();
    }
}

#[test]
fn a_compaction_over_a_log_of_overwrites_and_deletes_leaves_no_free_extent_below_its_data() {
    let ops: &[(&str, i64, usize)] = &[
        ("delete", 9, 0),
        ("delete", 10, 0),
        ("delete", 9, 0),
        ("put", 4, 2_101_248),
        ("put", 2, 6_291_456),
        ("put", 8, 2_097_153),
        ("put", 9, 4_194_304),
        ("compact", 0, 0),
        ("put", 10, 2_093_056),
        ("compact", 0, 0),
        ("delete", 3, 0),
        ("compact", 0, 0),
        ("put", 9, 3_145_728),
        ("put", 2, 2_093_056),
        ("delete", 8, 0),
        ("compact", 0, 0),
        ("put", 0, 2_101_248),
        ("put", 3, 3_145_728),
        ("delete", 1, 0),
        ("put", 4, 3_145_728),
        ("put", 8, 4_194_305),
        ("compact", 0, 0),
    ];
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path().join("graph.rhizodb")).unwrap();
    for (at, (op, key, size)) in ops.iter().enumerate() {
        match *op {
            "delete" => {
                db.execute(
                    "MATCH (b:Blob {i: $i}) DELETE b",
                    &Parameters::new().with("i", *key),
                )
                .unwrap();
            }
            "put" => {
                let value = format!("{at:06}{}", "x".repeat(size - 6));
                db.execute(
                    "MERGE (b:Blob {i: $i}) SET b.v = $v",
                    &Parameters::new().with("i", *key).with("v", value),
                )
                .unwrap();
            }
            _ => db.compact().unwrap(),
        }
    }
    let stats = db.stats().unwrap();
    assert_eq!(
        stats.free_extents, 0,
        "the compaction left {} free extents beside {} live ones in a file of {} bytes",
        stats.free_extents, stats.live_extents, stats.file_bytes
    );
    db.check().unwrap();
}

const ERASED: &str = "ErasedValue7Marker";

fn erased(db: &Database, query: &str) {
    db.execute(
        query,
        &Parameters::from([("s".to_owned(), Value::String(ERASED.repeat(4)))]),
    )
    .unwrap();
}

fn files_holding_erased(directory: &std::path::Path) -> Vec<String> {
    holding_erased(directory, |_| true)
}

// ast-grep-ignore
// Windows refuses every read of a database file that an open database locks, so there only its log segments are read while it is open, and the file itself once it is closed.
fn open_files_holding_erased(directory: &std::path::Path) -> Vec<String> {
    holding_erased(directory, |name| !cfg!(windows) || name != "graph.db")
}

fn holding_erased(directory: &std::path::Path, read: impl Fn(&str) -> bool) -> Vec<String> {
    let marker = ERASED.to_lowercase().into_bytes();
    let mut holding = Vec::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !read(&name) {
            continue;
        }
        let bytes = std::fs::read(entry.path()).unwrap().to_ascii_lowercase();
        if bytes.windows(marker.len()).any(|window| window == marker) {
            holding.push(name);
        }
    }
    holding
}

fn group_of_settled_nodes(db: &Database) {
    run(
        db,
        "UNWIND range(1, 5000) AS i CREATE (:Item {i: i, text: 'item ' + toString(i)})",
    );
}

#[test]
fn compacting_leaves_no_byte_of_a_removed_value_in_any_file() {
    let cases = [
        ("CREATE (:Secret {s: $s})", "MATCH (n:Secret) DELETE n"),
        (
            "CREATE (:Secret {s: $s})",
            "MATCH (n:Secret) SET n.s = null",
        ),
        (
            "CREATE (:Secret {s: $s})",
            "MATCH (n:Secret) SET n.s = 'plain'",
        ),
        (
            "CREATE (:Secret {s: $s + ' among words'})",
            "MATCH (n:Secret) DETACH DELETE n",
        ),
        (
            "MATCH (a:Item {i: 5}), (b:Item {i: 6}) CREATE (a)-[:Knows {s: $s}]->(b)",
            "MATCH ()-[r:Knows]->() DELETE r",
        ),
    ];
    for (write, remove) in cases {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.db");
        let db = Database::open(&path).unwrap();
        db.create_keyword_index("secrets", rhizodb::IndexTarget::Label("Secret"), &["s"])
            .unwrap();
        db.create_property_index("by_s", rhizodb::IndexTarget::Label("Secret"), "s")
            .unwrap();
        group_of_settled_nodes(&db);
        erased(&db, write);
        assert!(
            !open_files_holding_erased(directory.path()).is_empty(),
            "{write}"
        );
        group_of_settled_nodes(&db);
        db.compact().unwrap();
        run(&db, remove);
        db.compact().unwrap();
        assert_eq!(
            open_files_holding_erased(directory.path()),
            Vec::<String>::new(),
            "{write} then {remove}"
        );
        assert_eq!(
            single(&db, "MATCH (n:Item) RETURN count(*)"),
            Value::Integer(10000)
        );
        db.check().unwrap();
        drop(db);
        assert_eq!(
            files_holding_erased(directory.path()),
            Vec::<String>::new(),
            "{write} then {remove}, closed"
        );
        let reopened = Database::open(&path).unwrap();
        reopened.check().unwrap();
        assert_eq!(
            single(&reopened, "MATCH (n:Item) RETURN count(*)"),
            Value::Integer(10000)
        );
    }
}

#[test]
fn compacting_leaves_no_byte_of_a_removed_value_in_a_file_of_several_extents() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    let db = Database::open(&path).unwrap();
    for _ in 0..10 {
        db.execute(
            "UNWIND range(1, 2000) AS i CREATE (:Secret {i: i, s: $s + toString(i)})",
            &Parameters::from([("s".to_owned(), Value::String(ERASED.repeat(40)))]),
        )
        .unwrap();
    }
    for index in 0..12 {
        let text: String = (0..600_000)
            .map(|at| char::from(b'a' + ((at + index) % 23) as u8))
            .collect();
        db.execute(
            "CREATE (:Keeper {text: $text})",
            &Parameters::from([("text".to_owned(), Value::String(text))]),
        )
        .unwrap();
    }
    db.compact().unwrap();
    run(&db, "MATCH (n:Secret) DETACH DELETE n");
    db.compact().unwrap();
    let stats = db.stats().unwrap();
    assert!(stats.live_extents > 1, "{stats:?}");
    assert_eq!(
        open_files_holding_erased(directory.path()),
        Vec::<String>::new()
    );
    assert_eq!(
        single(&db, "MATCH (n:Keeper) RETURN count(*)"),
        Value::Integer(12)
    );
    db.check().unwrap();
    drop(db);
    assert_eq!(files_holding_erased(directory.path()), Vec::<String>::new());
    let reopened = Database::open(&path).unwrap();
    reopened.check().unwrap();
    assert_eq!(
        single(&reopened, "MATCH (n:Keeper) RETURN sum(size(n.text))"),
        Value::Integer(7_200_000)
    );
}

#[test]
fn compacting_erases_the_values_of_many_nodes_deleted_at_once_after_later_writes_fold_their_group()
{
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.db");
    let db = Database::open(&path).unwrap();
    erased(
        &db,
        "UNWIND range(1, 200) AS i CREATE (:Secret {i: i, s: $s})",
    );
    group_of_settled_nodes(&db);
    db.compact().unwrap();
    run(&db, "MATCH (n:Secret) DETACH DELETE n");
    run(&db, "MATCH (n:Item) WHERE n.i <= 100 SET n.text = 'folded'");
    db.check().unwrap();
    assert_eq!(
        single(&db, "MATCH (n:Secret) RETURN count(*)"),
        Value::Integer(0)
    );
    db.compact().unwrap();
    assert_eq!(
        open_files_holding_erased(directory.path()),
        Vec::<String>::new()
    );
    assert_eq!(
        single(
            &db,
            "MATCH (n:Item) WHERE n.text = 'folded' RETURN count(*)"
        ),
        Value::Integer(100)
    );
    db.check().unwrap();
    drop(db);
    assert_eq!(files_holding_erased(directory.path()), Vec::<String>::new());
    Database::open(&path).unwrap().check().unwrap();
}

#[test]
fn compacting_keeps_a_removed_value_in_the_log_a_peer_holds_until_the_peer_is_forgotten() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path().join("graph.db")).unwrap();
    group_of_settled_nodes(&db);
    db.acknowledge(b"peer", &db.position()).unwrap();
    erased(&db, "CREATE (:Secret {s: $s})");
    run(&db, "MATCH (n:Secret) DELETE n");
    db.compact().unwrap();
    assert_eq!(
        open_files_holding_erased(directory.path()).len(),
        1,
        "the log kept for the peer holds the value"
    );
    assert!(db.forget_peer(b"peer").unwrap());
    db.compact().unwrap();
    assert_eq!(
        open_files_holding_erased(directory.path()),
        Vec::<String>::new()
    );
    drop(db);
    assert_eq!(files_holding_erased(directory.path()), Vec::<String>::new());
}

#[test]
fn compacting_keeps_a_removed_value_that_a_snapshot_reads_until_it_is_dropped() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path().join("graph.db")).unwrap();
    group_of_settled_nodes(&db);
    erased(&db, "CREATE (:Secret {s: $s})");
    db.compact().unwrap();
    let snapshot = db.snapshot().unwrap();
    run(&db, "MATCH (n:Secret) DELETE n");
    db.compact().unwrap();
    assert!(db.stats().unwrap().held_bytes > 0);
    drop(snapshot);
    db.compact().unwrap();
    assert_eq!(
        open_files_holding_erased(directory.path()),
        Vec::<String>::new()
    );
    assert_eq!(db.stats().unwrap().held_bytes, 0);
    drop(db);
    assert_eq!(files_holding_erased(directory.path()), Vec::<String>::new());
}

#[test]
fn a_second_compaction_commits_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let db = Database::open(directory.path().join("graph.db")).unwrap();
    group_of_settled_nodes(&db);
    run(
        &db,
        "MATCH (n:Item) WHERE n.i % 7 = 0 SET n.text = 'changed'",
    );
    run(&db, "MATCH (n:Item) WHERE n.i % 11 = 0 DELETE n");
    db.compact().unwrap();
    let wal_bytes = db.stats().unwrap().wal_bytes;
    let position = db.position();
    db.compact().unwrap();
    assert_eq!(db.position(), position);
    assert_eq!(db.stats().unwrap().wal_bytes, wal_bytes);
}
