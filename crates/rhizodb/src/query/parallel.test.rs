use std::cell::Cell;

use super::*;

#[test]
fn a_lone_query_takes_every_other_thread_as_a_helper() {
    let workers = Workers::default();
    let _running = workers.enter();

    let helpers = workers.reserve(3, 4);

    assert_eq!(helpers.threads, 3);
}

#[test]
fn queries_that_keep_every_thread_busy_leave_no_helpers() {
    let workers = Workers::default();
    let running: Vec<Busy<'_>> = (0..4).map(|_| workers.enter()).collect();

    assert_eq!(workers.reserve(3, 4).threads, 0);
    drop(running);
    let _running = workers.enter();
    assert_eq!(workers.reserve(3, 4).threads, 3);
}

#[test]
fn helpers_count_as_busy_until_their_split_ends() {
    let workers = Workers::default();
    let _first = workers.enter();
    let _second = workers.enter();

    let helpers = workers.reserve(3, 4);
    assert_eq!(helpers.threads, 2);
    assert_eq!(workers.reserve(3, 4).threads, 0);
    drop(helpers);
    assert_eq!(workers.reserve(3, 4).threads, 2);
}

thread_local! {
    static RAN: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

thread_local! {
    static RELATIONSHIP_SPLITS: Cell<usize> = const { Cell::new(0) };
}

/// Notes, for the calling thread, that it split a scan of relationship chunks.
pub(crate) fn split_relationships() {
    RELATIONSHIP_SPLITS.with(|splits| splits.set(splits.get() + 1));
}

fn relationship_splits() -> usize {
    RELATIONSHIP_SPLITS.with(Cell::get)
}

/// Notes, for the calling thread, how many helpers the split it ran took and how many morsels
/// with start nodes its workers read.
pub(crate) fn ran<P>(helpers: usize, finished: &[(usize, Result<Option<P>, Error>)]) {
    let read = finished
        .iter()
        .filter(|(_, part)| !matches!(part, Ok(None)))
        .count();
    RAN.with(|ran| ran.set(Some((helpers, read))));
}

const GROUPS: usize = 20;
const NODES: usize = GROUPS * crate::graph::SLOTS;

fn databases(threshold: usize, setup: &[String]) -> (crate::Database, crate::Database) {
    let open = |options: crate::OpenOptions| {
        let db = options.in_memory().unwrap();
        for statement in setup {
            db.execute(statement, &crate::Parameters::new()).unwrap();
        }
        db
    };
    (
        open(crate::OpenOptions::new().threads(1)),
        open(
            crate::OpenOptions::new()
                .threads(4)
                .parallel_threshold(threshold),
        ),
    )
}

fn numbered(threshold: usize) -> (crate::Database, crate::Database) {
    databases(
        threshold,
        &[format!(
            "UNWIND range(0, {}) AS i INSERT (:P {{id: i}})",
            NODES - 1
        )],
    )
}

fn outcome(db: &crate::Database, query: &str) -> String {
    match db.execute(query, &crate::Parameters::new()) {
        Ok(result) => format!("{:?}", result.rows()),
        Err(error) => format!("error {:?}: {error}", error.kind()),
    }
}

fn split_run(
    (serial, split): &(crate::Database, crate::Database),
    query: &str,
) -> (String, Option<(usize, usize)>) {
    let alone = outcome(serial, query);
    RAN.with(|ran| ran.set(None));
    let parallel = outcome(split, query);
    assert_eq!(alone, parallel, "{query}");
    (parallel, RAN.with(Cell::take))
}

#[test]
fn a_limit_whose_rows_come_late_reads_row_groups_on_several_threads() {
    let dbs = numbered(2);
    let late = NODES - 2;

    let (rows, ran) = split_run(
        &dbs,
        &format!("MATCH (n:P) WHERE n.id >= {late} RETURN n.id LIMIT 3"),
    );

    assert_eq!(
        rows,
        format!("[[Integer({late})], [Integer({})]]", late + 1)
    );
    let (helpers, read) = ran.expect("the match split");
    assert!(helpers > 0, "took no helper");
    assert_eq!(read, GROUPS);
}

#[test]
fn a_limit_its_first_row_group_fills_takes_no_helpers() {
    let dbs = numbered(2);

    let (rows, ran) = split_run(&dbs, "MATCH (n:P) RETURN n.id SKIP 1 LIMIT 2");

    assert_eq!(rows, "[[Integer(1)], [Integer(2)]]");
    assert_eq!(ran, Some((0, 1)));
}

#[test]
fn a_limit_found_by_the_caller_alone_stops_reading_row_groups() {
    let second = crate::graph::SLOTS;
    let dbs = numbered(3 * second);

    let (rows, ran) = split_run(
        &dbs,
        &format!(
            "MATCH (n:P) WHERE n.id >= {second} AND n.id < {} RETURN n.id LIMIT 2",
            second + 3
        ),
    );

    assert_eq!(
        rows,
        format!("[[Integer({second})], [Integer({})]]", second + 1)
    );
    assert_eq!(ran, Some((0, 2)));
}

#[test]
fn a_limit_over_rows_that_may_fail_still_fails_on_a_late_row() {
    let dbs = numbered(2);
    let late = NODES - 2;

    let (outcome, _) = split_run(
        &dbs,
        &format!("MATCH (n:P) WHERE 1 / (n.id - {late}) <> 7 RETURN n.id LIMIT 2"),
    );

    assert_eq!(outcome, "error DivisionByZero: integer division by zero");
}

#[test]
fn a_split_limit_skips_row_groups_without_start_nodes() {
    let slots = crate::graph::SLOTS;
    let dbs = databases(
        2,
        &[
            format!("UNWIND range(0, {}) AS i INSERT (:Q {{id: i}})", NODES - 1),
            format!(
                "MATCH (n:Q) WHERE n.id % {slots} < 2 AND (n.id / {slots}) IN [3, 11, 12, 19] \
                 SET n:P REMOVE n:Q"
            ),
            format!("MATCH (n) WHERE n.id / {slots} = 12 DETACH DELETE n"),
        ],
    );

    let (rows, ran) = split_run(
        &dbs,
        &format!("MATCH (n:P) WHERE n.id > {} RETURN n.id LIMIT 3", 4 * slots),
    );
    let (_, read) = ran.expect("the match split");

    assert_eq!(
        rows,
        format!(
            "[[Integer({})], [Integer({})], [Integer({})]]",
            11 * slots,
            11 * slots + 1,
            19 * slots
        )
    );
    assert_eq!(read, 3);
}

#[test]
fn every_split_of_a_database_runs_its_helpers_on_one_pool() {
    let workers = Workers::default();

    let first = workers.pool(3).expect("the pool starts");
    let again = workers.pool(3).expect("the pool starts");

    assert!(ptr::eq(first, again));
    assert_eq!(first.current_num_threads(), 3);
}

#[test]
fn splits_from_many_threads_at_once_share_the_pool_and_match_one_thread() {
    let (serial, split) = numbered(2);
    let query = "MATCH (n:P) WHERE n.id % 3 = 0 RETURN count(*), sum(n.id)";
    let alone = outcome(&serial, query);

    let outcomes: Vec<String> = thread::scope(|scope| {
        let callers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| (0..10).map(|_| outcome(&split, query)).collect::<Vec<_>>()))
            .collect();
        callers
            .into_iter()
            .flat_map(|caller| caller.join().unwrap())
            .collect()
    });

    assert_eq!(outcomes.len(), 80);
    assert!(
        outcomes.iter().all(|parallel| *parallel == alone),
        "{alone}"
    );
}

#[test]
fn a_split_over_fewer_row_groups_than_morsels_cuts_each_group_for_every_thread() {
    let slots = crate::graph::SLOTS as u64;
    let ids: Vec<NodeId> = (slots / 2..slots / 2 + 10_000).map(NodeId).collect();

    let cut = morsels(&ids, 4, 4);

    assert_eq!(cut.len(), 18, "{cut:?}");
    assert_eq!(cut.first().map(|morsel| morsel.0), Some(0));
    assert_eq!(cut.last().map(|morsel| morsel.1), Some(ids.len()));
    for pair in cut.windows(2) {
        assert_eq!(pair[0].1, pair[1].0, "{cut:?}");
    }
    for &(start, end) in &cut {
        assert_eq!(
            crate::graph::row_group(ids[start]),
            crate::graph::row_group(ids[end - 1]),
            "a morsel crosses a row group: {cut:?}"
        );
    }
    assert_eq!(
        morsels(&ids, 4, 0).len(),
        6,
        "a group is cut for each thread"
    );
    assert_eq!(
        morsels(&ids, 20, 4).len(),
        21,
        "a group is cut for each thread"
    );
    assert_eq!(
        morsels(&ids, 20, 20).len(),
        81,
        "a group is cut for each thread's morsels"
    );
}

#[test]
fn an_ordered_limit_over_many_morsels_keeps_the_rows_one_thread_keeps() {
    let nodes = 3 * crate::graph::SLOTS;
    let dbs = databases(
        2,
        &[format!(
            "UNWIND range(0, {last}) AS i INSERT (:P {{id: i, k: CASE WHEN i % 11 = 0 THEN null ELSE i % 7 END, r: (i * 7919) % {nodes}}})",
            last = nodes - 1
        )],
    );

    for query in [
        "MATCH (n:P) RETURN n.id, n.k ORDER BY n.k DESC LIMIT 5",
        "MATCH (n:P) RETURN n.id, n.k ORDER BY n.k ASC LIMIT 5",
        "MATCH (n:P) RETURN n.id ORDER BY n.k DESC, n.id DESC LIMIT 4",
        "MATCH (n:P) RETURN n.id ORDER BY n.id DESC LIMIT 3",
        "MATCH (n:P) RETURN n.id, n.r ORDER BY n.r DESC LIMIT 40",
        "MATCH (n:P) RETURN n.id ORDER BY n.k DESC, n.r ASC LIMIT 30",
        "MATCH (n:P) RETURN n.id ORDER BY n.id ASC SKIP 2 LIMIT 3",
        "MATCH (n:P) WHERE n.k IS NOT NULL RETURN n.id, n.k ORDER BY n.k DESC SKIP 3000 LIMIT 4",
        "MATCH (n:P) RETURN n.id ORDER BY n.id ASC SKIP 8500 LIMIT 5",
        "MATCH (n:P) RETURN n.id ORDER BY n.id ASC LIMIT 9000",
    ] {
        let (_, ran) = split_run(&dbs, query);
        let (helpers, read) = ran.expect("the match split");
        assert!(helpers > 0, "took no helper: {query}");
        assert!(read > 3, "read {read} morsels: {query}");
    }
}

#[test]
fn a_scan_of_relationship_chunks_splits_and_folds_as_one_thread_does() {
    let dbs = databases(
        2,
        &["UNWIND range(0, 1999) AS i \
           CREATE (:A {i: i})-[:T {p: i - 1000, big: 36028797018963968, \
             f: CASE WHEN i = 1500 THEN 0.5 ELSE i END, \
             s: CASE WHEN i = 700 THEN 'x' ELSE i END}]->(:B {i: i})"
            .to_owned()],
    );
    let before = relationship_splits();
    for query in [
        "MATCH ()-[r:T]->() RETURN count(*), count(r.p), sum(r.p), min(r.p), max(r.p), avg(r.p)",
        "MATCH (:A)-[r:T]->(:B) RETURN count(*), sum(r.p)",
        "MATCH (:B)-[r:T]->() RETURN count(*), sum(r.p)",
        "MATCH ()-[r]->(:B) RETURN max(r.p), min(r.big)",
        "MATCH ()-[r:T]->() RETURN sum(r.big)",
        "MATCH ()-[r:T]->() RETURN sum(r.f), max(r.f)",
        "MATCH ()-[r:T]->() RETURN max(r.s), count(r.s)",
    ] {
        let (serial, split) = &dbs;
        assert_eq!(outcome(serial, query), outcome(split, query), "{query}");
    }
    assert!(
        relationship_splits() > before,
        "no scan of relationship chunks split"
    );
    assert!(outcome(&dbs.1, "MATCH ()-[r:T]->() RETURN sum(r.big)").starts_with("error"));
}

#[test]
fn a_scan_of_fewer_relationships_than_four_times_the_threshold_stays_on_one_thread() {
    let dbs = databases(
        4,
        &["UNWIND range(0, 14) AS i CREATE (:A)-[:T {p: i}]->(:B)".to_owned()],
    );
    let query = "MATCH ()-[r:T]->() RETURN count(*), sum(r.p)";
    let before = relationship_splits();
    assert_eq!(outcome(&dbs.0, query), outcome(&dbs.1, query));
    assert_eq!(relationship_splits(), before, "15 relationships split");
    dbs.1
        .execute(
            "MATCH (a:A) WITH a LIMIT 1 CREATE (a)-[:T {p: 15}]->(:B)",
            &crate::Parameters::new(),
        )
        .unwrap();
    dbs.0
        .execute(
            "MATCH (a:A) WITH a LIMIT 1 CREATE (a)-[:T {p: 15}]->(:B)",
            &crate::Parameters::new(),
        )
        .unwrap();
    assert_eq!(outcome(&dbs.0, query), outcome(&dbs.1, query));
    assert!(
        relationship_splits() > before,
        "16 relationships did not split"
    );
}
