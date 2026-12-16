mod support;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

#[test]
fn database_is_shareable_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Database>();
}

#[test]
fn committed_data_survives_reopening_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("graph.rhizodb");
    {
        let db = Database::open(&path).unwrap();
        run(
            &db,
            "CREATE (:Person {name: 'Ada'})-[:KNOWS {since: 1843}]->(:Person {name: 'Charles'})",
        );
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(
        run(
            &db,
            "MATCH (a)-[r:KNOWS]->(b) RETURN a.name, r.since, b.name"
        ),
        [vec![string("Ada"), int(1843), string("Charles")]]
    );
    run(&db, "CREATE (:Person {name: 'Grace'})");
    let ids = run(&db, "MATCH (n) RETURN id(n) ORDER BY id(n)");
    assert_eq!(ints(&ids), [0, 1, 2]);
}

#[test]
fn a_failing_write_query_leaves_no_trace() {
    let db = db();
    run(&db, "CREATE (:Keep)");
    assert_eq!(
        error_kind(
            &db,
            "MATCH (k:Keep) SET k.x = 1 CREATE (:New) WITH k RETURN 1 / 0"
        ),
        ErrorKind::DivisionByZero
    );
    assert_eq!(
        run(&db, "MATCH (n) RETURN labels(n), keys(n)"),
        [vec![list([string("Keep")]), list([])]]
    );
    run(&db, "CREATE (:Second)");
    assert_eq!(
        ints(&run(&db, "MATCH (n) RETURN id(n) ORDER BY id(n)")),
        [0, 1],
        "the failed query's node ID was rolled back with it"
    );
}

#[test]
fn readers_see_a_write_completely_or_not_at_all() {
    const NODES: i64 = 5_000;
    let db = Arc::new(db());
    let done = Arc::new(AtomicBool::new(false));
    let reader = {
        let db = Arc::clone(&db);
        let done = Arc::clone(&done);
        thread::spawn(move || {
            let mut seen = Vec::new();
            while !done.load(Ordering::Acquire) {
                seen.push(single(&db, "MATCH (n) RETURN count(n)"));
            }
            seen.push(single(&db, "MATCH (n) RETURN count(n)"));
            seen
        })
    };
    run(
        &db,
        &format!("UNWIND range(1, {NODES}) AS i CREATE ({{i: i}})"),
    );
    done.store(true, Ordering::Release);
    let seen = reader.join().unwrap();
    assert!(
        seen.iter()
            .all(|count| *count == int(0) || *count == int(NODES)),
        "a reader saw a partial write: {:?}",
        seen.iter()
            .find(|count| **count != int(0) && **count != int(NODES))
    );
    assert_eq!(seen.last(), Some(&int(NODES)));
}

#[test]
fn results_carry_element_ids_labels_and_properties() {
    let db = db();
    let value = single(&db, "CREATE (n:A:B {x: 1}) RETURN n");
    let Value::Node(node) = value else {
        panic!("expected a node, got {value:?}");
    };
    assert_eq!(node.id().as_u64(), 0);
    assert_eq!(
        node.labels().iter().map(String::as_str).collect::<Vec<_>>(),
        ["A", "B"]
    );
    assert_eq!(node.properties()["x"], int(1));
    let value = single(&db, "MATCH (n:A) CREATE (n)-[r:R {w: 2}]->(m) RETURN r");
    let Value::Relationship(relationship) = value else {
        panic!("expected a relationship, got {value:?}");
    };
    assert_eq!(relationship.relationship_type(), "R");
    assert_eq!(relationship.start(), node.id());
    assert_ne!(relationship.end(), node.id());
    assert_eq!(relationship.properties()["w"], int(2));
}

#[test]
fn a_node_returned_earlier_can_be_passed_back_as_a_parameter() {
    let db = db();
    let node = single(&db, "CREATE (n {name: 'Ada'}) RETURN n");
    let mut parameters = Parameters::new();
    parameters.insert("n".to_owned(), node);
    let result = db
        .execute("MATCH (m) WHERE m = $n RETURN m.name", &parameters)
        .unwrap();
    assert_eq!(result.rows(), [vec![string("Ada")]]);
}

#[test]
fn a_deleted_node_passed_as_a_parameter_can_still_be_returned() {
    let db = db();
    let node = single(&db, "CREATE (n {name: 'Ada'}) RETURN n");
    let mut parameters = Parameters::new();
    parameters.insert("n".to_owned(), node.clone());
    let result = db
        .execute(
            "MATCH (m) WHERE m = $n DELETE m RETURN $n AS gone",
            &parameters,
        )
        .unwrap();
    assert_eq!(result.rows(), [vec![node]]);
    assert_eq!(single(&db, "MATCH (n) RETURN count(*)"), int(0));
}

#[test]
fn a_node_deleted_by_an_earlier_commit_and_passed_as_a_parameter_reads_no_property() {
    let db = db();
    let node = single(
        &db,
        "UNWIND range(0, 9) AS i CREATE (n:Doc {x: i, s: 'secret' + toString(i)}) WITH n WHERE n.x = 0 RETURN n",
    );
    db.execute(
        "MATCH (n:Doc) WHERE n.x < 2 DETACH DELETE n",
        &Parameters::new(),
    )
    .unwrap();
    let mut parameters = Parameters::new();
    parameters.insert("n".to_owned(), node);
    for query in [
        "RETURN $n.x",
        "RETURN $n.s",
        "WITH $n AS n RETURN n.x",
        "UNWIND [1, 2] AS i RETURN i ORDER BY $n.x",
        "RETURN max($n.x)",
    ] {
        let error = db.execute(query, &parameters).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DeletedEntityAccess, "{query}");
    }
    let mut transaction = db.begin_write().unwrap();
    transaction
        .execute("MATCH (n:Doc {x: 5}) DELETE n", &Parameters::new())
        .unwrap();
    let error = transaction.execute("RETURN $n.x", &parameters).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DeletedEntityAccess);
}

#[test]
fn a_query_run_again_reads_the_parameters_of_each_run() {
    let db = db();
    let query = "UNWIND $xs AS x RETURN x + $y AS z, $y AS y";
    let run_with = |xs: Vec<i64>, y: i64| {
        let mut parameters = Parameters::new();
        parameters.insert("xs".to_owned(), list(xs.into_iter().map(int)));
        parameters.insert("y".to_owned(), int(y));
        db.execute(query, &parameters).unwrap().rows().to_vec()
    };
    assert_eq!(
        run_with(vec![1, 2], 10),
        [vec![int(11), int(10)], vec![int(12), int(10)]]
    );
    assert_eq!(run_with(vec![5], 1), [vec![int(6), int(1)]]);
    let transaction = db.begin_read().unwrap();
    let mut parameters = Parameters::new();
    parameters.insert("xs".to_owned(), list([int(0)]));
    parameters.insert("y".to_owned(), int(3));
    assert_eq!(
        transaction.execute(query, &parameters).unwrap().rows(),
        [vec![int(3), int(3)]]
    );
}

#[test]
fn a_query_run_again_without_a_parameter_it_reads_fails() {
    let db = db();
    let mut parameters = Parameters::new();
    parameters.insert("y".to_owned(), int(1));
    let query = "RETURN $y AS y";
    assert_eq!(
        db.execute(query, &parameters).unwrap().rows(),
        [vec![int(1)]]
    );
    let error = db.execute(query, &Parameters::new()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::MissingParameter);
}

#[test]
fn a_query_run_again_finds_the_names_written_after_its_first_run() {
    let db = db();
    let query = "MATCH (a:Later)-[:LINKS]->(b) RETURN b.mark AS mark";
    assert!(
        db.execute(query, &Parameters::new())
            .unwrap()
            .rows()
            .is_empty()
    );
    db.execute("CREATE (:Later)-[:LINKS]->({mark: 7})", &Parameters::new())
        .unwrap();
    assert_eq!(
        db.execute(query, &Parameters::new()).unwrap().rows(),
        [vec![int(7)]]
    );
}

#[test]
fn a_query_run_again_forgets_the_names_a_rolled_back_transaction_wrote() {
    let db = db();
    let property = "MATCH (n) RETURN n.lost AS lost";
    let label = "MATCH (n:Gone) RETURN count(n) AS gone";
    let mut transaction = db.begin_write().unwrap();
    transaction
        .execute("CREATE (:Gone {lost: 1})", &Parameters::new())
        .unwrap();
    assert_eq!(
        transaction
            .execute(property, &Parameters::new())
            .unwrap()
            .rows(),
        [vec![int(1)]]
    );
    assert_eq!(
        transaction
            .execute(label, &Parameters::new())
            .unwrap()
            .rows(),
        [vec![int(1)]]
    );
    transaction.rollback().unwrap();
    db.execute("CREATE (:Kept {held: 2})", &Parameters::new())
        .unwrap();
    assert_eq!(
        db.execute(property, &Parameters::new()).unwrap().rows(),
        [vec![Value::Null]]
    );
    assert_eq!(
        db.execute(label, &Parameters::new()).unwrap().rows(),
        [vec![int(0)]]
    );
}

#[test]
fn opening_without_create_refuses_an_empty_file_and_leaves_it_empty() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    std::fs::File::create(&path).unwrap();
    let refused = rhizodb::OpenOptions::new()
        .create(false)
        .open(&path)
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::DatabaseNotFound);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
}

#[test]
fn a_cache_smaller_than_the_graph_misses_on_a_second_scan_and_the_default_one_does_not() {
    let second_scan_misses = |options: OpenOptions| {
        let db = options.in_memory().unwrap();
        db.execute(
            "UNWIND range(1, 20000) AS i INSERT (:N {i: i, bio: 'a biography long enough to fill pages ' + toString(i)})",
            &Parameters::new(),
        )
        .unwrap();
        db.compact().unwrap();
        let scan = "MATCH (n:N) RETURN sum(size(n.bio))";
        db.execute(scan, &Parameters::new()).unwrap();
        let before = db.stats().unwrap().cache_misses;
        db.execute(scan, &Parameters::new()).unwrap();
        db.stats().unwrap().cache_misses - before
    };
    assert_eq!(second_scan_misses(OpenOptions::new()), 0);
    assert!(second_scan_misses(OpenOptions::new().cache_bytes(256 << 10)) > 0);
}

#[test]
fn scans_and_point_reads_agree_beside_scattered_updates_that_leave_column_deltas() {
    let db = OpenOptions::new().in_memory().unwrap();
    let none = Parameters::new();
    db.execute(
        "UNWIND range(0, 8191) AS i INSERT (:N {id: i, v: i})",
        &none,
    )
    .unwrap();
    db.compact().unwrap();
    let mut expected: Vec<i64> = (0..8192).collect();
    for (round, stride) in [(1, 97), (2, 61), (3, 13)] {
        let ids: Vec<i64> = (0..8192)
            .step_by(stride)
            .map(|i| (i * 31 + round) % 8192)
            .collect();
        for id in &ids {
            expected[*id as usize] = -(id * 10 + round);
        }
        db.execute(
            "UNWIND $ids AS i MATCH (n:N {id: i}) SET n.v = -(i * 10 + $round)",
            &Parameters::new()
                .with(
                    "ids",
                    Value::List(ids.into_iter().map(Value::Integer).collect()),
                )
                .with("round", round),
        )
        .unwrap();
        let scanned = db
            .execute("MATCH (n:N) WHERE n.v < 0 RETURN count(n), sum(n.v)", &none)
            .unwrap();
        let negative: Vec<i64> = expected.iter().copied().filter(|v| *v < 0).collect();
        assert_eq!(
            scanned.rows(),
            [vec![
                Value::Integer(negative.len() as i64),
                Value::Integer(negative.iter().sum()),
            ]],
            "round {round}"
        );
        for id in (0..8192).step_by(41) {
            let read = db
                .execute(
                    "MATCH (n:N {id: $id}) RETURN n.v",
                    &Parameters::new().with("id", id),
                )
                .unwrap();
            assert_eq!(
                read.rows(),
                [vec![Value::Integer(expected[id as usize])]],
                "node {id}"
            );
        }
    }
    db.check().unwrap();
}
