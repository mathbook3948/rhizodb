use std::time::Duration;
use std::time::Instant;

use crate::Database;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::Procedure;
use crate::ProcedureOutput;
use crate::Value;

fn none() -> Parameters {
    Parameters::new()
}

fn kind(db: &Database, text: &str) -> Option<ErrorKind> {
    db.execute(text, &none()).err().map(|error| error.kind())
}

fn complete_digraph(options: OpenOptions) -> Database {
    let db = options.in_memory().unwrap();
    db.execute("UNWIND range(0, 29) AS i CREATE (:N {i: i})", &none())
        .unwrap();
    db.execute(
        "MATCH (a:N), (b:N) WHERE a <> b CREATE (a)-[:E]->(b)",
        &none(),
    )
    .unwrap();
    db
}

const ENDLESS: &str = "MATCH (a:N {i: 0})-[*]->(b) RETURN count(*)";

#[test]
fn a_zero_time_fails_every_query_before_it_reads_anything() {
    let db = OpenOptions::new()
        .max_query_time(Duration::ZERO)
        .in_memory()
        .unwrap();
    assert_eq!(kind(&db, "RETURN 1"), Some(ErrorKind::QueryTimedOut));
    assert_eq!(kind(&db, "CREATE (:X)"), Some(ErrorKind::QueryTimedOut));
    let read = db.begin_read().unwrap();
    assert_eq!(
        read.execute("RETURN 1", &none()).unwrap_err().kind(),
        ErrorKind::QueryTimedOut
    );
}

#[test]
fn a_query_that_runs_past_its_time_fails_as_timed_out() {
    for threads in [1, 4] {
        let db = complete_digraph(
            OpenOptions::new()
                .threads(threads)
                .max_query_time(Duration::from_millis(50)),
        );
        let started = Instant::now();
        assert_eq!(kind(&db, ENDLESS), Some(ErrorKind::QueryTimedOut));
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(
            kind(&db, "MATCH (a:N {i: 0})-[*1..2]->(b) RETURN count(*)"),
            None
        );
    }
}

#[test]
fn an_interrupt_stops_the_queries_running_then_and_no_later_one() {
    let db = complete_digraph(OpenOptions::new());
    db.interrupt();
    assert_eq!(kind(&db, "MATCH (n) RETURN count(n)"), None);
    let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
    std::thread::scope(|scope| {
        let running = scope.spawn(|| kind(&db, ENDLESS));
        while steps.load(std::sync::atomic::Ordering::Relaxed) == i64::MAX {
            std::thread::yield_now();
        }
        db.interrupt();
        assert_eq!(running.join().unwrap(), Some(ErrorKind::QueryInterrupted));
    });
    db.interrupt_after(None);
    assert_eq!(kind(&db, "MATCH (n) RETURN count(n)"), None);
}

#[test]
fn an_interrupted_write_rolls_back() {
    let db = Database::in_memory().unwrap();
    db.interrupt_after(Some(100));
    assert_eq!(
        kind(&db, "UNWIND range(1, 10000) AS i CREATE (:X {i: i})"),
        Some(ErrorKind::QueryInterrupted)
    );
    db.interrupt_after(None);
    let count = db.execute("MATCH (x:X) RETURN count(*)", &none()).unwrap();
    assert_eq!(count.rows(), [vec![Value::Integer(0)]]);
    let mut write = db.begin_write().unwrap();
    db.interrupt_after(Some(100));
    let error = write
        .execute("UNWIND range(1, 10000) AS i CREATE (:X {i: i})", &none())
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::QueryInterrupted);
    db.interrupt_after(None);
    assert_eq!(
        write.execute("RETURN 1", &none()).unwrap_err().kind(),
        ErrorKind::TransactionAborted
    );
}

#[test]
fn an_interrupt_stops_a_host_procedure_between_the_rows_it_returns() {
    let db = Database::in_memory().unwrap();
    db.register_procedure(
        Procedure::new("test.many", |_| {
            Ok((0..100_000)
                .map(|i| vec![Value::Integer(i)])
                .collect::<ProcedureOutput>())
        })
        .output("i"),
    )
    .unwrap();
    let steps = db.interrupt_after(Some(50)).unwrap();
    assert_eq!(
        kind(&db, "CALL test.many() YIELD i RETURN i"),
        Some(ErrorKind::QueryInterrupted)
    );
    assert!(steps.load(std::sync::atomic::Ordering::Relaxed) <= 0);
    db.interrupt_after(None);
    assert_eq!(
        db.execute("CALL test.many() YIELD i RETURN count(*)", &none())
            .unwrap()
            .rows(),
        [vec![Value::Integer(100_000)]]
    );
}

#[test]
fn a_query_interrupted_in_a_step_that_runs_to_its_end_fails_before_it_returns() {
    let db = Database::in_memory().unwrap();
    let gate = std::sync::Arc::new((std::sync::Mutex::new(0), std::sync::Condvar::new()));
    let inside = std::sync::Arc::clone(&gate);
    db.register_procedure(
        Procedure::new("test.held", move |_| {
            let (state, changed) = &*inside;
            let mut state = state.lock().unwrap();
            *state = 1;
            changed.notify_all();
            while *state != 2 {
                state = changed.wait(state).unwrap();
            }
            Ok((0..3)
                .map(|i| vec![Value::Integer(i)])
                .collect::<ProcedureOutput>())
        })
        .output("i"),
    )
    .unwrap();
    for text in [
        "CALL test.held() YIELD i RETURN i ORDER BY i DESC",
        "CALL test.held() YIELD i CREATE (:Held {i: i}) RETURN i",
    ] {
        std::thread::scope(|scope| {
            let running = scope.spawn(|| kind(&db, text));
            let (state, changed) = &*gate;
            let mut state = state.lock().unwrap();
            while *state != 1 {
                state = changed.wait(state).unwrap();
            }
            db.interrupt();
            *state = 2;
            changed.notify_all();
            drop(state);
            assert_eq!(
                running.join().unwrap(),
                Some(ErrorKind::QueryInterrupted),
                "{text}"
            );
        });
        *gate.0.lock().unwrap() = 0;
    }
    let count = db
        .execute("MATCH (h:Held) RETURN count(*)", &none())
        .unwrap();
    assert_eq!(count.rows(), [vec![Value::Integer(0)]]);
}

#[test]
fn every_kind_of_unbounded_loop_counts_its_steps() {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(1, 100) AS i CREATE (a:A {k: i})-[:R]->(:B {k: i})",
        &none(),
    )
    .unwrap();
    for (text, at_least) in [
        ("MATCH (a:A)-[*1..2]->(b) RETURN a.k, b.k", 200),
        ("MATCH (a:A) WHERE a.k > 0 RETURN a.k", 100),
        ("MATCH (a:A)-->(b) WHERE b.k > 0 RETURN a.k, b.k", 100),
        ("MATCH (:A)-[r:R]->() RETURN count(r)", 100),
        ("UNWIND range(1, 1000) AS i RETURN count(*)", 1000),
        ("UNWIND [1, 2, 3, 4, 5, 6, 7, 8, 9, 10] AS i RETURN i", 10),
        ("RETURN [x IN range(1, 1000) | x * 2] AS l", 1000),
        (
            "RETURN reduce(s = 0, x IN range(1, 1000) | s + x) AS s",
            1000,
        ),
        ("RETURN any(x IN range(1, 1000) WHERE x < 0) AS b", 1000),
        (lets(2000).as_str(), 2000),
    ] {
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute(text, &none()).unwrap();
        let taken = i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed);
        assert!(taken >= at_least, "{text} took {taken} steps");
    }
    db.interrupt_after(None);
}

fn lets(count: usize) -> String {
    let chain: String = (1..count)
        .map(|i| format!(" LET x{i} = x{} + 1", i - 1))
        .collect();
    format!("UNWIND [0] AS x0{chain} RETURN x{}", count - 1)
}

#[test]
fn an_interrupt_stops_a_long_chain_of_clauses_over_one_row_between_its_clauses() {
    let db = Database::in_memory().unwrap();
    let steps = db.interrupt_after(Some(100)).unwrap();
    assert_eq!(kind(&db, &lets(16_000)), Some(ErrorKind::QueryInterrupted));
    let left = steps.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        (-1..=0).contains(&left),
        "the chain went on for {} steps past the interrupt",
        -left
    );
    db.interrupt_after(None);
}

fn stops_within_a_step_of_an_interrupt(text: &str) {
    let db = Database::in_memory().unwrap();
    let steps = db.interrupt_after(Some(100)).unwrap();
    assert_eq!(
        kind(&db, text),
        Some(ErrorKind::QueryInterrupted),
        "{}",
        &text[..text.len().min(80)]
    );
    let left = steps.load(std::sync::atomic::Ordering::Relaxed);
    assert!(
        (-1..=0).contains(&left),
        "{} went on for {} steps past the interrupt",
        &text[..text.len().min(80)],
        -left
    );
    db.interrupt_after(None);
}

#[test]
fn an_interrupt_stops_a_long_streamed_chain_of_clauses_between_its_clauses() {
    let lets: String = (1..16_000)
        .map(|i| format!(" LET x{i} = x{} + 1", i - 1))
        .collect();
    let withs = " WITH x WHERE x = 0".repeat(16_000);
    for text in [
        format!("UNWIND [0] AS x0{lets} RETURN count(*)"),
        format!("UNWIND [0] AS x0{lets} RETURN x0 LIMIT 1"),
        format!("UNWIND [0] AS x{withs} RETURN count(*)"),
        format!("UNWIND [0] AS x{withs} RETURN x LIMIT 1"),
    ] {
        stops_within_a_step_of_an_interrupt(&text);
    }
}

#[test]
fn an_interrupt_stops_a_long_chain_of_correlated_calls_between_them() {
    let calls = " CALL { WITH x RETURN x + 1 AS y } WITH y AS x".repeat(4000);
    for text in [
        format!("UNWIND [0] AS x{calls} RETURN x"),
        format!("UNWIND [0] AS x{calls} RETURN count(*)"),
    ] {
        stops_within_a_step_of_an_interrupt(&text);
    }
}

fn steps_taken(db: &Database, text: &str) -> i64 {
    let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
    db.execute(text, &none()).unwrap();
    let taken = i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed);
    db.interrupt_after(None);
    taken
}

#[test]
fn a_clause_applied_in_turn_counts_a_step_for_each_row_it_reads() {
    let db = Database::in_memory().unwrap();
    let lets: String = (1..=100).map(|i| format!(" LET m{i} = n")).collect();
    for chain in [
        " WITH n".repeat(100),
        " WITH n WHERE n > 0".repeat(100),
        lets,
    ] {
        let text = format!("UNWIND range(1, 1000) AS n{chain} RETURN count(*)");
        let taken = steps_taken(&db, &text);
        assert!(taken >= 100_000, "{} took {taken} steps", &chain[..20]);
    }
}

#[test]
fn an_updating_clause_counts_a_step_for_each_row_it_writes() {
    let db = Database::in_memory().unwrap();
    db.execute("UNWIND range(1, 1000) AS i CREATE (:W {i: i})", &none())
        .unwrap();
    for chain in [
        " SET n.x = 1",
        " REMOVE n.x",
        " SET n:L",
        " REMOVE n:L",
        " CREATE (:Made)",
    ] {
        let text = format!("MATCH (n:W){} RETURN count(*)", chain.repeat(50));
        let taken = steps_taken(&db, &text);
        assert!(taken >= 50_000, "{chain} took {taken} steps");
    }
}

#[test]
fn a_write_query_that_alternates_reads_and_updates_looks_at_its_time_as_one_count() {
    let db = OpenOptions::new()
        .max_query_time(Duration::from_millis(50))
        .in_memory()
        .unwrap();
    db.execute("CREATE (:One)", &none()).unwrap();
    let round = " UNWIND range(1, 3000) AS i WITH n, count(*) AS c SET n.c = c WITH n";
    let text = format!("MATCH (n:One){} RETURN n.c", round.repeat(300));
    let started = Instant::now();
    assert_eq!(kind(&db, &text), Some(ErrorKind::QueryTimedOut));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the query ran {:?} past a limit of 50 ms",
        started.elapsed()
    );
}

#[test]
fn a_write_query_counts_the_work_of_the_expressions_it_writes_toward_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("writes.rhizodb");
    Database::open(&path)
        .unwrap()
        .execute("UNWIND range(1, 20000) AS i CREATE (:W {i: i})", &none())
        .unwrap();
    let db = OpenOptions::new()
        .max_query_time(Duration::from_millis(50))
        .open(&path)
        .unwrap();
    let list = Value::List((0..1000).map(Value::Integer).collect());
    let parameters = Parameters::from([("list".to_owned(), list)]);
    let started = Instant::now();
    let error = db
        .execute(
            "MATCH (n:W) SET n.s = reduce(s = n.i, x IN $list | s + x)",
            &parameters,
        )
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::QueryTimedOut);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the query ran {:?} past a limit of 50 ms",
        started.elapsed()
    );
}

fn procedures_returning_many_values() -> Database {
    let db = Database::in_memory().unwrap();
    db.register_procedure(
        Procedure::new("test.rows", |_| {
            Ok((0..100_000)
                .map(|i| vec![Value::Integer(i)])
                .collect::<ProcedureOutput>())
        })
        .output("i"),
    )
    .unwrap();
    db.register_procedure(
        Procedure::new("test.list", |_| {
            Ok(vec![vec![Value::List(
                (0..100_000).map(Value::Integer).collect(),
            )]]
            .into())
        })
        .output("l"),
    )
    .unwrap();
    db
}

#[test]
fn reading_in_what_a_host_procedure_returns_counts_a_step_for_each_value() {
    let db = procedures_returning_many_values();
    for text in [
        "CALL test.rows() YIELD i RETURN count(*)",
        "CALL test.list() YIELD l RETURN size(l)",
    ] {
        let taken = steps_taken(&db, text);
        assert!(taken >= 100_000, "{text} took {taken} steps");
    }
}

#[test]
fn an_interrupt_stops_reading_in_what_a_host_procedure_returns() {
    let db = procedures_returning_many_values();
    for text in [
        "CALL test.rows() YIELD i RETURN count(*)",
        "CALL test.list() YIELD l RETURN size(l)",
    ] {
        let steps = db.interrupt_after(Some(1000)).unwrap();
        assert_eq!(kind(&db, text), Some(ErrorKind::QueryInterrupted), "{text}");
        let left = steps.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            (-i64::from(crate::query::datum::PACE)..=0).contains(&left),
            "{text} went on for {} steps past the interrupt",
            -left
        );
    }
    db.interrupt_after(None);
    assert_eq!(
        db.execute("CALL test.list() YIELD l RETURN size(l)", &none())
            .unwrap()
            .rows(),
        [vec![Value::Integer(100_000)]]
    );
}

const HELD: &str = "UNWIND range(1, 1000) AS i WITH i, [i] AS l";

fn passes_over_held_rows() -> Vec<(String, String)> {
    let branches = |kind: &str| {
        format!(
            "UNWIND range(1, 1000) AS i RETURN [i] AS l \
             {kind} UNWIND range(1001, 2000) AS i RETURN [i] AS l"
        )
    };
    vec![
        (
            format!("{HELD} RETURN l"),
            format!("{HELD} RETURN DISTINCT l"),
        ),
        (
            format!("{HELD} RETURN l"),
            format!("{HELD} RETURN l ORDER BY l"),
        ),
        (
            format!("{HELD} WITH l RETURN l"),
            format!("{HELD} WITH l WHERE size(l) > 0 RETURN l"),
        ),
        (
            format!("{HELD} RETURN l"),
            format!("{HELD} CALL {{ WITH l RETURN l AS m }} RETURN m"),
        ),
        (branches("UNION ALL"), branches("UNION")),
        (branches("UNION ALL"), branches("EXCEPT")),
    ]
}

#[test]
fn each_pass_over_the_rows_a_query_holds_counts_a_step_for_each_row() {
    let db = Database::in_memory().unwrap();
    for (plain, walked) in passes_over_held_rows() {
        let (plain_steps, walked_steps) = (steps_taken(&db, &plain), steps_taken(&db, &walked));
        assert!(
            walked_steps >= plain_steps + 1000,
            "{walked} took {walked_steps} steps, {plain} took {plain_steps}"
        );
    }
}

fn stops_within_a_step_at_each_point(
    db: impl Fn() -> Database,
    text: &str,
    parameters: &Parameters,
) {
    let measured = db();
    let steps = measured.interrupt_after(Some(i64::MAX)).unwrap();
    measured.execute(text, parameters).unwrap();
    let taken = i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed);
    for at in (100..taken).step_by(700) {
        let db = db();
        let steps = db.interrupt_after(Some(at)).unwrap();
        assert_eq!(
            db.execute(text, parameters).err().map(|error| error.kind()),
            Some(ErrorKind::QueryInterrupted),
            "{text} at step {at}"
        );
        let left = steps.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            (-1..=0).contains(&left),
            "{text} went on for {} steps past an interrupt at step {at}",
            -left
        );
    }
}

#[test]
fn an_interrupt_stops_a_pass_over_held_rows_within_a_step() {
    for (_, walked) in passes_over_held_rows() {
        stops_within_a_step_at_each_point(|| Database::in_memory().unwrap(), &walked, &none());
    }
}

#[test]
fn a_shortest_path_search_counts_each_relationship_it_reads_and_each_node_it_reaches() {
    let db = Database::in_memory().unwrap();
    db.execute(
        "CREATE (c:C {k: 0}), (:C {k: -1}) WITH c \
         UNWIND range(1, 2000) AS k CREATE (c)-[:N]->(:C {k: k})",
        &none(),
    )
    .unwrap();
    let ends = "MATCH (a:C {k: 0}), (b:C {k: -1})";
    let steps = |text: &str| {
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute(text, &none()).unwrap();
        i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed)
    };
    let plain = steps(&format!("{ends} RETURN a.k"));
    let searched = steps(&format!(
        "{ends} MATCH p = ANY SHORTEST (a)-[:N*]->(b) RETURN length(p)"
    ));
    assert!(
        searched >= plain + 4000,
        "the search took {} steps over the match of its ends",
        searched - plain
    );
    db.interrupt_after(None);
}

#[test]
fn an_interrupt_stops_an_updating_clause_within_a_step_of_the_rows_it_writes() {
    let written = || {
        let db = Database::in_memory().unwrap();
        db.execute("UNWIND range(1, 1000) AS i CREATE (:W {i: i})", &none())
            .unwrap();
        db
    };
    let ids = written()
        .execute("MATCH (n:W) RETURN collect(id(n))", &none())
        .unwrap()
        .rows()[0][0]
        .clone();
    let parameters = Parameters::from([("ids".to_owned(), ids)]);
    for update in [
        "SET n.x = [n.i]",
        "REMOVE n.i",
        "SET n:L",
        "CREATE (:Made)",
        "MERGE (n)-[:Own]->(:Mine)",
        "DETACH DELETE n",
        "CREATE (n)-[:R]->(:Made)",
        "CALL { WITH n SET n.y = 1 }",
    ] {
        let text = format!("UNWIND $ids AS i MATCH (n) WHERE id(n) = i {update}");
        stops_within_a_step_at_each_point(written, &text, &parameters);
    }
}

fn sort_keys() -> Parameters {
    let keys = Value::List((0..5000).map(|i| Value::Integer(i * 7919 % 5000)).collect());
    Parameters::from([("keys".to_owned(), keys)])
}

#[test]
fn an_interrupt_stops_a_sort_within_a_step() {
    for text in [
        "UNWIND $keys AS k RETURN k ORDER BY k",
        "UNWIND $keys AS k RETURN k ORDER BY toString(k) DESC",
        "UNWIND $keys AS k RETURN k ORDER BY k LIMIT 10",
        "UNWIND $keys AS k WITH k ORDER BY k RETURN count(*)",
        "UNWIND $keys AS k RETURN percentileDisc(k, 0.5), percentileCont(k, 0.3)",
        "UNWIND $keys AS k RETURN percentileCont(k % 2, 0.3)",
        "MATCH (n) WHERE id(n) IN $keys RETURN n",
    ] {
        stops_within_a_step_at_each_point(|| Database::in_memory().unwrap(), text, &sort_keys());
    }
}

#[test]
fn a_sort_counts_a_step_for_each_row_of_each_of_its_passes() {
    let db = Database::in_memory().unwrap();
    let keys = Value::List(
        (0..20_000)
            .map(|i| Value::Integer(i * 7919 % 20_000))
            .collect(),
    );
    let parameters = Parameters::from([("keys".to_owned(), keys)]);
    let taken = |text: &str| {
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute(text, &parameters).unwrap();
        i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed)
    };
    let plain = taken("UNWIND $keys AS k RETURN k");
    let sorted = taken("UNWIND $keys AS k RETURN k ORDER BY k");
    db.interrupt_after(None);
    assert!(
        sorted >= plain + 20_000 * 3,
        "{sorted} steps sorted, {plain} not"
    );
}

#[test]
fn a_seek_counts_the_steps_of_sorting_the_ids_it_is_given() {
    let db = Database::in_memory().unwrap();
    let taken = |keys: Vec<i64>| {
        let parameters = Parameters::from([(
            "keys".to_owned(),
            Value::List(keys.into_iter().map(Value::Integer).collect()),
        )]);
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute("MATCH (n) WHERE id(n) IN $keys RETURN n", &parameters)
            .unwrap();
        i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed)
    };
    let sorted = taken((0..20_000).collect());
    let unsorted = taken((0..20_000).map(|i| i * 7919 % 20_000).collect());
    db.interrupt_after(None);
    assert!(
        unsorted >= sorted + 20_000 * 2,
        "{unsorted} steps unsorted, {sorted} sorted"
    );
}

const BUILT: i64 = 20_000;

fn unindexed() -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(1, 20000) AS i \
         CREATE (:P {i: i, s: 'word' + toString(i), v: [toFloat(i), 1.0]})-[:R {i: i}]->(:Q)",
        &none(),
    )
    .unwrap();
    db
}

const BUILDS: [&str; 6] = [
    "CREATE INDEX built FOR (p:P) ON (p.i)",
    "CREATE INDEX built FOR ()-[r:R]-() ON (r.i)",
    "CREATE CONSTRAINT built FOR (p:P) REQUIRE p.i IS UNIQUE",
    "CREATE CONSTRAINT built FOR ()-[r:R]-() REQUIRE r.i IS UNIQUE",
    "CREATE FULLTEXT INDEX built FOR (p:P) ON EACH [p.s]",
    "CREATE VECTOR INDEX built FOR (p:P) ON (p.v) \
     OPTIONS {indexConfig: {`vector.dimensions`: 2, `vector.similarity_function`: 'cosine'}}",
];

#[test]
fn a_schema_command_counts_each_element_it_reads_to_fill_its_index() {
    let db = unindexed();
    for build in BUILDS {
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute(build, &none()).unwrap();
        let taken = i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed);
        db.interrupt_after(None);
        assert!(taken >= BUILT, "{taken} steps for {build}");
        db.execute(
            if build.contains("CONSTRAINT") {
                "DROP CONSTRAINT built"
            } else {
                "DROP INDEX built"
            },
            &none(),
        )
        .unwrap();
    }
}

#[test]
fn an_interrupted_schema_command_leaves_no_index_behind() {
    let db = unindexed();
    for build in BUILDS {
        let steps = db.interrupt_after(Some(BUILT / 4)).unwrap();
        assert_eq!(
            kind(&db, build),
            Some(ErrorKind::QueryInterrupted),
            "{build}"
        );
        let left = steps.load(std::sync::atomic::Ordering::Relaxed);
        db.interrupt_after(None);
        assert!(left > -BUILT / 4, "{left} steps left after {build}");
        assert!(db.indexes().unwrap().is_empty(), "{build}");
        let count = db.execute("MATCH (p:P) RETURN count(*)", &none()).unwrap();
        assert_eq!(count.rows(), [vec![Value::Integer(BUILT)]]);
    }
    db.execute(BUILDS[0], &none()).unwrap();
    assert_eq!(db.indexes().unwrap().len(), 1);
}

#[test]
fn an_interrupt_stops_the_search_for_a_value_that_two_elements_share() {
    let db = unindexed();
    let whole = {
        let steps = db.interrupt_after(Some(i64::MAX)).unwrap();
        db.execute(BUILDS[0], &none()).unwrap();
        db.execute("DROP INDEX built", &none()).unwrap();
        i64::MAX - steps.load(std::sync::atomic::Ordering::Relaxed)
    };
    db.interrupt_after(Some(whole + BUILT / 2));
    assert_eq!(kind(&db, BUILDS[2]), Some(ErrorKind::QueryInterrupted));
    db.interrupt_after(None);
    assert!(db.indexes().unwrap().is_empty());
}

type Build<'a> = dyn Fn(&Database) -> Result<(), crate::Error> + 'a;

#[test]
fn an_interrupt_stops_an_index_built_outside_a_query() {
    use crate::IndexTarget;
    use crate::VectorMetric;
    let db = unindexed();
    let target = IndexTarget::Label("P");
    let builds: [&Build<'_>; 4] = [
        &|db| db.create_property_index("built", target, "i"),
        &|db| db.create_unique_index("built", target, "i"),
        &|db| db.create_keyword_index("built", target, &["s"]),
        &|db| db.create_vector_index("built", target, "v", 2, VectorMetric::Cosine),
    ];
    for build in builds {
        db.interrupt_after(Some(BUILT / 4));
        let stopped = build(&db).unwrap_err();
        db.interrupt_after(None);
        assert_eq!(stopped.kind(), ErrorKind::QueryInterrupted);
        assert!(db.indexes().unwrap().is_empty());
    }
    let mut write = db.begin_write().unwrap();
    db.interrupt_after(Some(BUILT / 4));
    let stopped = write
        .create_property_index("built", target, "i")
        .unwrap_err();
    db.interrupt_after(None);
    assert_eq!(stopped.kind(), ErrorKind::QueryInterrupted);
    drop(write);
    assert!(db.indexes().unwrap().is_empty());
    builds[0](&db).unwrap();
    assert_eq!(db.indexes().unwrap().len(), 1);
}
