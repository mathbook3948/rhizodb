use std::cell::Cell;

use crate::OpenOptions;
use crate::Parameters;

thread_local! {
    static VISITED: Cell<usize> = const { Cell::new(0) };
    static SPARED: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn spared(slots: usize) {
    SPARED.with(|spared| spared.set(spared.get().saturating_add(slots)));
}

pub(super) fn visited(slots: usize) {
    VISITED.with(|visited| visited.set(visited.get().saturating_add(slots)));
}

/// Runs `run` and says how many row slots the budget walked while it ran.
pub(crate) fn walked<R>(run: impl FnOnce() -> R) -> (R, usize) {
    let before = VISITED.with(Cell::get);
    let result = run();
    (result, VISITED.with(Cell::get) - before)
}

fn slots_visited(text: &str) -> usize {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    VISITED.with(|visited| visited.set(0));
    db.execute(text, &Parameters::new()).unwrap();
    VISITED.with(Cell::get)
}

fn lets(count: usize) -> String {
    let chain: String = (1..count)
        .map(|i| format!(" LET x{i} = x{} + 'a'", i - 1))
        .collect();
    format!(
        "UNWIND ['a', 'b'] AS x0{chain} WITH * WHERE x0 = 'a' RETURN x{}",
        count - 1
    )
}

#[test]
fn a_chain_of_let_clauses_counts_its_rows_in_time_linear_in_its_length() {
    let small = slots_visited(&lets(250));
    let large = slots_visited(&lets(2000));
    assert!(
        large < small * 16,
        "the budget walked {small} slots for 250 LET clauses but {large} for 2000"
    );
}

fn withs(count: usize) -> String {
    let chain = " WITH x WHERE x = 'a'".repeat(count);
    format!("UNWIND ['a', 'b'] AS x{chain} RETURN x")
}

#[test]
fn a_chain_of_with_clauses_counts_its_rows_in_time_linear_in_its_length() {
    let small = slots_visited(&withs(250));
    let large = slots_visited(&withs(2000));
    assert!(
        large < small * 16,
        "the budget walked {small} slots for 250 WITH clauses but {large} for 2000"
    );
}

#[test]
fn rows_a_let_a_filter_or_a_projection_changed_count_what_they_hold() {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    for text in [
        "UNWIND range(1, 50) AS i LET s = 'x' + toString(i) LET t = s + s WITH * WHERE i % 3 = 0 \
         WITH i, t LET r = t + toString(i) RETURN count(r)",
        "UNWIND ['a', 'bb', 'ccc'] AS s WITH * WHERE size(s) > 1 LET u = s + 'z' WITH * WHERE \
         u <> 'bbz' RETURN u",
        "UNWIND range(1, 10) AS i LET l = [i, toString(i)] WITH * WHERE i > 20 RETURN l",
        "UNWIND range(1, 30) AS i WITH i, toString(i) + 'abc' AS s SKIP 4 LIMIT 20 WITH s, [s, s] \
         AS l WHERE i % 2 = 0 WITH l SKIP 50 RETURN l",
        "UNWIND ['a', 'bb', 'ccc'] AS s WITH s + s AS s WITH s, s + 'x' AS t LIMIT 2 WITH t AS s \
         RETURN s",
        "UNWIND range(1, 20) AS i WITH DISTINCT i % 4 AS k WITH k ORDER BY k DESC WITH k, \
         count(*) AS n RETURN k, n",
    ] {
        db.execute(text, &Parameters::new()).unwrap();
    }
}

#[test]
fn the_rows_of_a_result_hold_no_slots_past_their_values() {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    db.execute(
        "UNWIND range(0, 9) AS i CREATE (:N {k: i})-[:R]->(:M {k: i})",
        &Parameters::new(),
    )
    .unwrap();
    for text in [
        "UNWIND range(1, 50) AS i WITH i, i + 1 AS a, i + 2 AS b, i + 3 AS c RETURN i",
        "MATCH (n:N)-[r:R]->(m) WITH n, r, m, n.k AS a, m.k AS b RETURN a",
        "MATCH (n)-[:R]->(m) WHERE id(n) = 0 RETURN m.k",
    ] {
        SPARED.with(|spared| spared.set(0));
        let rows = db.execute(text, &Parameters::new()).unwrap().rows().len();
        assert!(rows > 0, "{text}");
        assert_eq!(SPARED.with(Cell::get), 0, "{text}");
    }
}
