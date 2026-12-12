use super::*;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::Value;

fn none() -> Parameters {
    Parameters::new()
}

fn reaped_by(run: impl FnOnce()) -> usize {
    let before = REAPED.with(Cell::get);
    run();
    REAPED.with(Cell::get) - before
}

fn graph() -> crate::Database {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    db.execute("UNWIND range(1, 20000) AS i CREATE (:P {id: i})", &none())
        .unwrap();
    db
}

#[test]
fn a_stopped_query_hands_the_rows_it_held_to_the_reaper() {
    let db = graph();
    for text in [
        "MATCH (n:P) RETURN DISTINCT [n.id]",
        "MATCH (n:P) WITH n, n.id AS i ORDER BY i DESC RETURN count(*)",
        "MATCH (n:P) WITH n, [n.id] AS l WITH n, l WHERE size(l) > 0 RETURN count(*)",
        "MATCH (n:P) RETURN [n.id]",
        "UNWIND range(1, 20000) AS i RETURN [i]",
    ] {
        db.interrupt_after(Some(30_000));
        let mut kind = None;
        let reaped = reaped_by(|| kind = db.execute(text, &none()).err().map(|e| e.kind()));
        db.interrupt_after(None);
        assert_eq!(kind, Some(ErrorKind::QueryInterrupted), "{text}");
        assert!(reaped > 0, "{text} freed what it held itself");
        assert!(!reaping(), "{text} left its thread reaping");
    }
}

#[test]
fn a_query_that_ends_or_fails_on_its_own_frees_what_it_held_itself() {
    let db = graph();
    for text in [
        "MATCH (n:P) RETURN DISTINCT [n.id]",
        "MATCH (n:P) WITH n, n.id AS i ORDER BY i DESC RETURN count(*)",
        "MATCH (n:P) WITH n, n.id AS i ORDER BY i RETURN 1 / (i - 20000)",
    ] {
        let reaped = reaped_by(|| drop(db.execute(text, &none())));
        assert_eq!(reaped, 0, "{text}");
    }
}

#[test]
fn a_stopped_write_hands_its_edits_to_the_reaper_and_changes_nothing() {
    let db = graph();
    db.interrupt_after(Some(30_000));
    let mut kind = None;
    let reaped = reaped_by(|| {
        kind = db
            .execute("MATCH (n:P) SET n.x = n.id", &none())
            .err()
            .map(|e| e.kind());
    });
    db.interrupt_after(None);
    assert_eq!(kind, Some(ErrorKind::QueryInterrupted));
    assert!(reaped > 0);
    let set = db
        .execute("MATCH (n:P) WHERE n.x IS NOT NULL RETURN count(*)", &none())
        .unwrap();
    assert_eq!(set.rows(), [vec![Value::Integer(0)]]);
    db.execute("MATCH (n:P) WHERE n.id <= 3 SET n.x = n.id", &none())
        .unwrap();
    let set = db
        .execute("MATCH (n:P) WHERE n.x IS NOT NULL RETURN count(*)", &none())
        .unwrap();
    assert_eq!(set.rows(), [vec![Value::Integer(3)]]);
}
