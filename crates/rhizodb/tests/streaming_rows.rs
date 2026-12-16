//! Reading the rows of a query one at a time through a prepared statement: the rows and errors
//! are those `execute` gives, the run holds no more than its clauses need, and it stops as a
//! running query does.

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Value;

fn people(db: &Database) {
    db.execute(
        "INSERT (a:Person {name: 'Ada', age: 36}), (b:Person {name: 'Bo', age: 29}), \
         (c:Person {name: 'Cy', age: 36}), (d:Person {name: 'Di'}), (s:City {name: 'Seoul'}), \
         (a)-[:KNOWS {since: 2001}]->(b), (a)-[:KNOWS {since: 2010}]->(c), \
         (b)-[:KNOWS {since: 2005}]->(c), (c)-[:KNOWS]->(a), (a)-[:LIVES_IN]->(s)",
        &Parameters::new(),
    )
    .unwrap();
}

fn streamed(db: &Database, query: &str) -> Result<Vec<Vec<Value>>, ErrorKind> {
    let tx = db.begin_read().unwrap();
    let mut statement = tx
        .prepare(query, &Parameters::new())
        .map_err(|error| error.kind())?;
    statement
        .rows()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.kind())
}

fn executed(db: &Database, query: &str) -> Result<Vec<Vec<Value>>, ErrorKind> {
    db.execute(query, &Parameters::new())
        .map(|result| result.into_rows())
        .map_err(|error| error.kind())
}

#[test]
fn rows_read_one_at_a_time_are_the_rows_execute_returns() {
    let db = Database::in_memory().unwrap();
    people(&db);
    let queries = [
        "MATCH (p:Person) RETURN p.name ORDER BY p.name",
        "MATCH (p:Person) RETURN p",
        "MATCH (p:Person)-[k:KNOWS]->(q) RETURN p.name, q.name, k.since",
        "MATCH path = (:Person)-[:KNOWS]->(:Person)-[:KNOWS]->(:Person) RETURN path",
        "MATCH (p:Person) WHERE p.age > 30 RETURN p.name, p.name AS again, p.age",
        "MATCH (p:Person) RETURN p.name LIMIT 2",
        "MATCH (p:Person) RETURN p.name SKIP 1 LIMIT 2",
        "MATCH (p:Person) RETURN DISTINCT p.age",
        "MATCH (p:Person) OPTIONAL MATCH (p)-[:KNOWS]->(q) RETURN p.name, q.name",
        "MATCH (p:Person) RETURN p.age, count(*) AS n ORDER BY n DESC, p.age",
        "MATCH (p:Person) WITH p ORDER BY p.name LIMIT 2 MATCH (p)-[:KNOWS]->(q) RETURN p.name, q.name",
        "MATCH (p:Person) WITH p.age AS age, collect(p.name) AS names UNWIND names AS name RETURN age, name",
        "UNWIND range(1, 5) AS x RETURN x, x * x",
        "UNWIND [1, 2] AS x CALL { MATCH (p:Person) RETURN count(p) AS c } RETURN x, c",
        "MATCH (p:Person) CALL { WITH p MATCH (p)-[:KNOWS]->(q) RETURN q.name AS qn } RETURN p.name, qn",
        "MATCH (p:Person) RETURN p.name UNION ALL MATCH (c:City) RETURN c.name",
        "MATCH (p:Person) RETURN p.age AS a UNION MATCH (p:Person) RETURN p.age AS a",
        "MATCH (p:Person) RETURN p.age AS a EXCEPT RETURN 36 AS a",
        "MATCH (p:Person) RETURN p.name AS n INTERSECT ALL MATCH (p:Person) RETURN p.name AS n",
        "MATCH (x:Missing) RETURN x.name AS n OTHERWISE MATCH (c:City) RETURN c.name AS n",
        "MATCH (x:Missing) RETURN x",
        "RETURN 1 AS one, 'a' AS letter",
    ];
    for query in queries {
        assert_eq!(streamed(&db, query), executed(&db, query), "{query}");
    }
}

#[test]
fn a_failing_row_comes_after_the_rows_before_it() {
    let db = Database::in_memory().unwrap();
    let tx = db.begin_read().unwrap();
    let mut statement = tx
        .prepare(
            "UNWIND [4, 2, 0, 1] AS x RETURN 8 / x AS y",
            &Parameters::new(),
        )
        .unwrap();
    let mut rows = statement.rows();
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(2)]);
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(4)]);
    assert_eq!(
        rows.next().unwrap().unwrap_err().kind(),
        ErrorKind::DivisionByZero
    );
    assert!(rows.next().is_none());
}

#[test]
fn an_error_is_the_one_execute_raises_even_after_rows_were_given() {
    let db = Database::in_memory().unwrap();
    let query = "UNWIND [1, 2, 0] AS x WITH x, 10 / x AS y \
                 RETURN CASE WHEN x = 2 THEN 9223372036854775807 + y ELSE y END AS z";
    assert_eq!(executed(&db, query), Err(ErrorKind::DivisionByZero));
    let tx = db.begin_read().unwrap();
    let mut statement = tx.prepare(query, &Parameters::new()).unwrap();
    let mut rows = statement.rows();
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(10)]);
    assert_eq!(
        rows.next().unwrap().unwrap_err().kind(),
        ErrorKind::DivisionByZero
    );
    assert!(rows.next().is_none());
}

#[test]
fn a_result_larger_than_the_query_may_hold_streams_whole() {
    let db = OpenOptions::new()
        .max_query_bytes(256 << 10)
        .in_memory()
        .unwrap();
    for first in (1..=4000).step_by(500) {
        db.execute(
            "UNWIND range($first, $first + 499) AS n \
             INSERT (:Item {n: n, text: 'some words ' || toString(n)})",
            &Parameters::new().with("first", first),
        )
        .unwrap();
    }
    let query = "MATCH (i:Item) RETURN i.n, i.text";
    assert_eq!(executed(&db, query), Err(ErrorKind::QueryMemoryExceeded));
    let tx = db.begin_read().unwrap();
    let mut statement = tx.prepare(query, &Parameters::new()).unwrap();
    let mut count = 0;
    for row in statement.rows() {
        row.unwrap();
        count += 1;
    }
    assert_eq!(count, 4000);
}

#[test]
fn the_neighbours_of_a_hub_stream_one_at_a_time() {
    let db = OpenOptions::new()
        .threads(1)
        .max_query_bytes(1 << 20)
        .in_memory()
        .unwrap();
    db.execute("INSERT (:Hub {id: 0})", &Parameters::new())
        .unwrap();
    db.create_property_index("hub", rhizodb::IndexTarget::Label("Hub"), "id")
        .unwrap();
    for first in (0..2000).step_by(250) {
        db.execute(
            "MATCH (h:Hub {id: 0}) UNWIND range($first, $first + 249) AS n \
             INSERT (h)-[:HAS]->(:Part {n: n, text: toString(n) || reduce(s = '', i IN range(1, 200) | s || 'ten bytes.')})",
            &Parameters::new().with("first", first),
        )
        .unwrap();
    }
    let query = "MATCH (h:Hub {id: 0})-[:HAS]->(p) RETURN p.text";
    assert_eq!(executed(&db, query), Err(ErrorKind::QueryMemoryExceeded));
    let tx = db.begin_read().unwrap();
    let mut statement = tx.prepare(query, &Parameters::new()).unwrap();
    let mut count = 0;
    for row in statement.rows() {
        row.unwrap();
        count += 1;
    }
    assert_eq!(count, 2000);
}

#[test]
fn each_run_starts_from_the_first_row_and_sees_the_snapshot() {
    let db = Database::in_memory().unwrap();
    people(&db);
    let tx = db.begin_read().unwrap();
    db.execute("INSERT (:Person {name: 'Late'})", &Parameters::new())
        .unwrap();
    let mut statement = tx
        .prepare(
            "MATCH (p:Person) RETURN p.name AS name ORDER BY name",
            &Parameters::new(),
        )
        .unwrap();
    assert_eq!(statement.columns(), ["name"]);
    let first: Vec<_> = statement.rows().take(1).map(Result::unwrap).collect();
    let all: Vec<_> = statement.rows().map(Result::unwrap).collect();
    assert_eq!(first, [vec![Value::from("Ada")]]);
    assert_eq!(all.len(), 4);
    assert_eq!(all[0], first[0]);
}

#[test]
fn parameters_bind_when_the_statement_is_prepared() {
    let db = Database::in_memory().unwrap();
    people(&db);
    let tx = db.begin_read().unwrap();
    let parameters = Parameters::new().with("age", 36);
    let mut statement = tx
        .prepare(
            "MATCH (p:Person {age: $age}) RETURN p.name AS name ORDER BY name",
            &parameters,
        )
        .unwrap();
    let rows = statement.rows();
    let name = rows.column_index("name").unwrap();
    let names: Vec<Value> = rows.map(|row| row.unwrap().swap_remove(name)).collect();
    assert_eq!(names, [Value::from("Ada"), Value::from("Cy")]);
}

#[test]
fn a_query_that_cannot_run_fails_when_it_is_prepared() {
    let db = Database::in_memory().unwrap();
    let tx = db.begin_read().unwrap();
    let kind =
        |query: &str, parameters: &Parameters| tx.prepare(query, parameters).unwrap_err().kind();
    assert_eq!(
        kind("INSERT (:Node)", &Parameters::new()),
        ErrorKind::UpdatingStatement
    );
    assert!(matches!(
        kind("MATCH (n RETURN n", &Parameters::new()),
        ErrorKind::Syntax(_)
    ));
    assert_eq!(
        kind("RETURN $missing", &Parameters::new()),
        executed(&db, "RETURN $missing").unwrap_err()
    );
}

#[test]
fn an_interrupt_stops_a_run_that_is_being_read() {
    let db = Database::in_memory().unwrap();
    let tx = db.begin_read().unwrap();
    let mut statement = tx
        .prepare("UNWIND range(1, 1000000) AS x RETURN x", &Parameters::new())
        .unwrap();
    let mut rows = statement.rows();
    assert_eq!(rows.next().unwrap().unwrap(), [Value::Integer(1)]);
    db.interrupt();
    let error = rows.find_map(Result::err).unwrap();
    assert_eq!(error.kind(), ErrorKind::QueryInterrupted);
    assert!(rows.next().is_none());
    drop(rows);
    let mut again = statement.rows();
    assert_eq!(again.next().unwrap().unwrap(), [Value::Integer(1)]);
}

#[test]
fn a_query_that_updates_is_refused_wherever_it_is_prepared() {
    let db = Database::in_memory().unwrap();
    let query = "MATCH (n) SET n.seen = true";
    let none = Parameters::new();
    let kind = |prepared: Result<rhizodb::Statement<'_>, rhizodb::Error>| {
        prepared.map(drop).map_err(|error| error.kind())
    };
    assert_eq!(
        kind(db.prepare(query, &none)),
        Err(ErrorKind::UpdatingStatement)
    );
    let tx = db.begin_write().unwrap();
    assert_eq!(
        kind(tx.prepare(query, &none)),
        Err(ErrorKind::UpdatingStatement)
    );
    tx.rollback().unwrap();
}

#[test]
fn a_write_transaction_reads_its_own_writes_one_at_a_time() {
    let db = Database::in_memory().unwrap();
    people(&db);
    let mut tx = db.begin_write().unwrap();
    tx.execute(
        "MATCH (a:Person {name: 'Ada'}) SET a.age = 37 INSERT (:Person {name: 'Ed', age: 37})",
        &Parameters::new(),
    )
    .unwrap();
    let query = "MATCH (p:Person) WHERE p.age > 30 RETURN p.name ORDER BY p.name";
    let mut statement = tx.prepare(query, &Parameters::new()).unwrap();
    let streamed: Vec<Vec<Value>> = statement.rows().map(Result::unwrap).collect();
    drop(statement);
    let executed = tx.execute(query, &Parameters::new()).unwrap().into_rows();
    assert_eq!(streamed, executed);
    assert_eq!(
        streamed,
        [
            vec![Value::from("Ada")],
            vec![Value::from("Cy")],
            vec![Value::from("Ed")]
        ]
    );
    tx.commit().unwrap();
}

#[test]
fn a_failed_run_leaves_the_write_transaction_as_it_was() {
    let db = Database::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("INSERT (:Item {n: 0})", &Parameters::new())
        .unwrap();
    let mut statement = tx
        .prepare("MATCH (i:Item) RETURN 1 / i.n", &Parameters::new())
        .unwrap();
    let failed = statement.rows().next().unwrap().unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::DivisionByZero);
    drop(statement);
    tx.execute("INSERT (:Item {n: 1})", &Parameters::new())
        .unwrap();
    tx.commit().unwrap();
    assert_eq!(
        executed(&db, "MATCH (i:Item) RETURN count(i)"),
        Ok(vec![vec![Value::Integer(2)]])
    );
}

#[test]
fn a_rolled_back_write_transaction_prepares_nothing() {
    let db = Database::in_memory().unwrap();
    let mut tx = db.begin_write().unwrap();
    tx.execute("RETURN 1 / 0", &Parameters::new()).unwrap_err();
    let error = tx.prepare("RETURN 1", &Parameters::new()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::TransactionAborted);
}

#[test]
fn a_statement_of_the_database_reads_the_graph_as_each_run_starts() {
    let db = Database::in_memory().unwrap();
    let mut statement = db
        .prepare("MATCH (i:Item) RETURN i.n ORDER BY i.n", &Parameters::new())
        .unwrap();
    assert_eq!(statement.rows().count(), 0);
    db.execute(
        "UNWIND [1, 2] AS n INSERT (:Item {n: n})",
        &Parameters::new(),
    )
    .unwrap();
    let mut rows = statement.rows();
    assert_eq!(
        rows.next().transpose().unwrap(),
        Some(vec![Value::Integer(1)])
    );
    db.execute("INSERT (:Item {n: 3})", &Parameters::new())
        .unwrap();
    assert_eq!(
        rows.map(Result::unwrap).collect::<Vec<_>>(),
        [vec![Value::Integer(2)]]
    );
    assert_eq!(statement.rows().count(), 3);
}

fn files_after_compact(hold: impl FnOnce(&Database, &mut dyn FnMut(&Database))) -> u64 {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    let db = Database::open(&path).unwrap();
    db.execute(
        "UNWIND range(1, 2000) AS n INSERT (:Item {n: n, text: 'some words about an item'})",
        &Parameters::new(),
    )
    .unwrap();
    hold(&db, &mut |db| {
        for round in 0..30 {
            db.execute(
                "MATCH (i:Item) SET i.text = 'round ' || toString($round)",
                &Parameters::new().with("round", round),
            )
            .unwrap();
        }
        db.compact().unwrap();
    });
    let size = std::fs::read_dir(directory.path())
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum();
    drop(db);
    size
}

#[test]
fn a_statement_of_the_database_lets_go_of_its_snapshot_when_a_run_ends() {
    let query = "MATCH (i:Item) RETURN i.text";
    let none = Parameters::new();
    let held_by_nothing = files_after_compact(|db, write| write(db));
    let after_a_whole_run = files_after_compact(|db, write| {
        let mut statement = db.prepare(query, &none).unwrap();
        assert_eq!(statement.rows().count(), 2000);
        write(db);
        assert_eq!(statement.rows().count(), 2000);
    });
    let after_a_dropped_run = files_after_compact(|db, write| {
        let mut statement = db.prepare(query, &none).unwrap();
        assert!(statement.rows().next().is_some());
        write(db);
        assert_eq!(statement.rows().count(), 2000);
    });
    let during_a_run = files_after_compact(|db, write| {
        let mut statement = db.prepare(query, &none).unwrap();
        let mut rows = statement.rows();
        assert!(rows.next().is_some());
        write(db);
        assert_eq!(rows.count(), 1999);
    });
    assert_eq!(after_a_whole_run, held_by_nothing);
    assert_eq!(after_a_dropped_run, held_by_nothing);
    assert!(
        during_a_run > held_by_nothing * 4,
        "a run in progress keeps its snapshot: {during_a_run} against {held_by_nothing} bytes"
    );
}
