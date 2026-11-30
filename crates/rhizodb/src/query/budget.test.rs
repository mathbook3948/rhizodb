use std::cell::Cell;

use crate::OpenOptions;
use crate::Parameters;

thread_local! {
    static VISITED: Cell<usize> = const { Cell::new(0) };
}

pub(super) fn visited(slots: usize) {
    VISITED.with(|visited| visited.set(visited.get().saturating_add(slots)));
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

#[test]
fn rows_a_let_or_a_filter_changed_count_what_they_hold() {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    for text in [
        "UNWIND range(1, 50) AS i LET s = 'x' + toString(i) LET t = s + s WITH * WHERE i % 3 = 0 \
         WITH i, t LET r = t + toString(i) RETURN count(r)",
        "UNWIND ['a', 'bb', 'ccc'] AS s WITH * WHERE size(s) > 1 LET u = s + 'z' WITH * WHERE \
         u <> 'bbz' RETURN u",
        "UNWIND range(1, 10) AS i LET l = [i, toString(i)] WITH * WHERE i > 20 RETURN l",
    ] {
        db.execute(text, &Parameters::new()).unwrap();
    }
}
