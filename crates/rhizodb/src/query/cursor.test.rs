use std::cell::Cell;

use crate::Database;
use crate::Parameters;

thread_local! {
    static FAIL_AFTER: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Whether the run fails once, as a stream does with an error that applying its clauses in
/// turn might raise differently, after it gave `given` rows of a part.
pub(crate) fn fails_after(given: usize) -> bool {
    FAIL_AFTER.with(|fail| {
        let fails = fail.get() == Some(given);
        if fails {
            fail.set(None);
        }
        fails
    })
}

#[test]
fn a_run_that_starts_over_gives_each_row_once() {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(1, 12) AS i INSERT (:N {k: i})-[:R]->(:M {k: i * 10})",
        &Parameters::new(),
    )
    .unwrap();
    db.create_property_index("n_k", crate::IndexTarget::Label("N"), "k")
        .unwrap();
    let tx = db.begin_read().unwrap();
    for text in [
        "MATCH (a:N)-[:R]->(b) RETURN a.k, b.k / (a.k - 20)",
        "UNWIND range(1, 12) AS x RETURN 60 / x AS y",
        "MATCH (a:N) WITH a ORDER BY a.k MATCH (a)-[:R]->(b) RETURN b.k / a.k",
        "MATCH (a:N {k: 4})-[:R]->(b) RETURN b.k",
    ] {
        let expected = tx.execute(text, &Parameters::new()).unwrap().into_rows();
        for given in [0, 1, 5, 11]
            .into_iter()
            .filter(|given| *given < expected.len())
        {
            let mut statement = tx.prepare(text, &Parameters::new()).unwrap();
            FAIL_AFTER.with(|fail| fail.set(Some(given)));
            let rows: Vec<_> = statement.rows().map(Result::unwrap).collect();
            assert_eq!(FAIL_AFTER.with(Cell::get), None, "{text} never failed");
            assert_eq!(rows, expected, "{text} failing after {given} rows");
        }
    }
}
