use std::cell::Cell;

use crate::Database;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::Value;
use crate::test_scale;

use super::*;

thread_local! {
    static EVERY_TRAIL: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn every_trail() -> bool {
    EVERY_TRAIL.with(Cell::get)
}

fn by_every_trail<R>(run: impl FnOnce() -> R) -> R {
    EVERY_TRAIL.with(|flag| flag.set(true));
    let result = run();
    EVERY_TRAIL.with(|flag| flag.set(false));
    result
}

type Outcome = Result<Vec<Vec<Value>>, ErrorKind>;

fn outcome(db: &Database, query: &str, parameters: &Parameters) -> Outcome {
    db.execute(query, parameters)
        .map(|result| result.rows().to_vec())
        .map_err(|error| error.kind())
}

fn integers(db: &Database, query: &str) -> Vec<i64> {
    db.execute(query, &Parameters::new())
        .unwrap()
        .rows()
        .iter()
        .flatten()
        .filter_map(Value::as_i64)
        .collect()
}

#[test]
fn a_node_met_again_gives_the_relationships_it_has_left() {
    let mut reach = Reach::default();
    reach.begin(NodeId(0), 3, false);
    assert_eq!(reach.arrive(NodeId(1), 4), Arrival::New);
    assert_eq!(
        reach.arrive(NodeId(1), 5),
        Arrival::Open {
            frame: 4,
            give: false
        }
    );
    assert_eq!(
        reach.arrive(NodeId(0), 6),
        Arrival::Open {
            frame: 3,
            give: true
        }
    );
    assert_eq!(
        reach.arrive(NodeId(0), 7),
        Arrival::Open {
            frame: 6,
            give: false
        }
    );
    reach.close(NodeId(1));
    assert_eq!(reach.arrive(NodeId(1), 8), Arrival::Closed);
}

#[test]
fn a_walk_begun_again_forgets_what_it_met() {
    let mut reach = Reach::default();
    reach.begin(NodeId(0), 0, true);
    assert_eq!(reach.arrive(NodeId(1), 1), Arrival::New);
    assert!(reach.take(RelationshipId(9)));
    assert!(!reach.take(RelationshipId(9)));
    reach.close(NodeId(0));
    reach.done = true;
    reach.begin(NodeId(2), 0, true);
    assert!(!reach.done);
    assert_eq!(reach.arrive(NodeId(1), 1), Arrival::New);
    assert_eq!(reach.arrive(NodeId(0), 2), Arrival::New);
    assert!(reach.take(RelationshipId(9)));
}

fn every_pair(nodes: i64) -> Database {
    let db = Database::in_memory().unwrap();
    db.execute(
        "UNWIND range(0, $nodes - 1) AS i INSERT (:N {i: i})",
        &Parameters::from([("nodes", nodes)]),
    )
    .unwrap();
    db.execute(
        "MATCH (a:N), (b:N) WHERE a.i <> b.i INSERT (a)-[:K]->(b)",
        &Parameters::new(),
    )
    .unwrap();
    db
}

#[test]
fn distinct_ends_come_without_a_walk_of_every_trail() {
    let db = every_pair(24);
    for (query, expected) in [
        (
            "MATCH (:N {i: 0})-[:K*]->(b) RETURN count(DISTINCT b)",
            vec![24],
        ),
        (
            "MATCH (:N {i: 0})-[:K*]-(b) RETURN count(DISTINCT b)",
            vec![24],
        ),
        (
            "MATCH (:N {i: 0})<-[:K*0..]-(b) WHERE b.i > 20 RETURN DISTINCT b.i ORDER BY b.i",
            vec![21, 22, 23],
        ),
        (
            "MATCH (a:N {i: 0}), (b:N {i: 5}) WHERE (a)-[:K*]->(b) RETURN b.i",
            vec![5],
        ),
        (
            "MATCH (a:N {i: 0}) WHERE NOT EXISTS { (a)-[:L*]->(:N {i: 1}) } RETURN a.i",
            vec![0],
        ),
        (
            "MATCH (a:N {i: 0}), (b:N {i: 5}) MATCH (a)-[:K*]->(b) RETURN DISTINCT a.i, b.i",
            vec![0, 5],
        ),
    ] {
        assert_eq!(integers(&db, query), expected, "{query}");
    }
}

#[test]
fn a_query_that_tells_walks_apart_still_gets_each() {
    let db = every_pair(3);
    for (query, expected) in [
        ("MATCH (:N {i: 0})-[:K*]->(b) RETURN count(b)", vec![32]),
        (
            "MATCH (:N {i: 0})-[:K*]->(b) RETURN count(DISTINCT b), count(*)",
            vec![3, 32],
        ),
        (
            "MATCH (:N {i: 0})-[r:K*]->(b) RETURN count(DISTINCT r)",
            vec![32],
        ),
        (
            "MATCH p = (:N {i: 0})-[:K*]->(b) RETURN count(DISTINCT p)",
            vec![32],
        ),
        (
            "MATCH (:N {i: 0})-[:K*2..]->(b) RETURN count(DISTINCT b), 0 ORDER BY 0",
            vec![3, 0],
        ),
        (
            "MATCH (:N {i: 0})-[:K*]->(b) WITH DISTINCT b, rand() AS r RETURN count(*)",
            vec![32],
        ),
        (
            "MATCH (:N {i: 0})-[:K*]->(b)-[:K]->(c) RETURN count(DISTINCT c), 1 ORDER BY 1",
            vec![3, 1],
        ),
        (
            "MATCH (a:N {i: 0}) RETURN COUNT { (a)-[:K*]->() }",
            vec![32],
        ),
    ] {
        assert_eq!(integers(&db, query), expected, "{query}");
    }
}

const TRAILS: usize = 20_000;

// ast-grep-ignore
// The reference walks every trail, whose number grows as a factorial with the relationships between a few nodes, so ten of them between two nodes give millions, and the walk fails for its memory instead of giving an answer to compare with.
fn few_trails(nodes: usize, relationships: &[(usize, usize)]) -> bool {
    let mut trails = 0;
    let mut open: Vec<(usize, u64)> = (0..nodes).map(|start| (start, 0)).collect();
    while let Some((node, taken)) = open.pop() {
        for (index, &(from, to)) in relationships.iter().enumerate() {
            let next = match node {
                _ if taken & (1 << index) != 0 => continue,
                _ if node == from => to,
                _ if node == to => from,
                _ => continue,
            };
            trails += 1;
            if trails > TRAILS {
                return false;
            }
            open.push((next, taken | (1 << index)));
        }
    }
    true
}

#[test]
fn a_sampled_graph_has_few_trails_from_all_its_nodes_together() {
    assert!(few_trails(2, &[(0, 1); 6]));
    assert!(!few_trails(2, &[(0, 1); 8]));
}

fn sampled_graph(rng: &mut test_scale::Rng) -> (Database, Database) {
    let dbs = (
        OpenOptions::new().threads(1).in_memory().unwrap(),
        OpenOptions::new()
            .threads(4)
            .parallel_threshold(1)
            .in_memory()
            .unwrap(),
    );
    let run = |statement: &str, parameters: &Parameters| {
        dbs.0.execute(statement, parameters).unwrap();
        dbs.1.execute(statement, parameters).unwrap();
    };
    let nodes = 2 + rng.below(6) as i64;
    for i in 0..nodes {
        let label = rng.pick(&["N", "N:M"]);
        run(
            &format!("INSERT (:{label} {{i: $i}})"),
            &Parameters::from([("i", i)]),
        );
    }
    if rng.chance(1, 2) {
        run("CREATE INDEX n_i FOR (n:N) ON (n.i)", &Parameters::new());
    }
    let mut relationships = Vec::new();
    for _ in 0..rng.below(11) {
        let rel_type = rng.pick(&["K", "K", "K", "L"]);
        let [from, to] = [0; 2].map(|_| rng.below(nodes as u64));
        let weight = rng.below(3) as i64;
        relationships.push((from as usize, to as usize));
        if !few_trails(nodes as usize, &relationships) {
            relationships.pop();
            continue;
        }
        run(
            &format!(
                "MATCH (a:N {{i: $a}}), (b:N {{i: $b}}) INSERT (a)-[:{rel_type} {{w: $w}}]->(b)"
            ),
            &Parameters::new()
                .with("a", from as i64)
                .with("b", to as i64)
                .with("w", weight),
        );
    }
    dbs
}

const SAMPLED: [&str; 18] = [
    "MATCH (a:N {i: $s})-[:K*]->(b) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})<-[:K*0..]-(b) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})-[:K*]-(b) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})-[*0..]-(b) RETURN DISTINCT b",
    "MATCH (a:N {i: $s})-[*1..]->(b:M) RETURN collect(DISTINCT b.i), count(DISTINCT b), min(b.i)",
    "MATCH (a:N)-[:K|L*]->(b) RETURN DISTINCT a.i, b.i",
    "MATCH (a:N {i: $s})-[:K* {w: 1}]->(b) RETURN DISTINCT b.i LIMIT 2",
    "MATCH (a:N {i: $s}), (b:N) WHERE EXISTS { (a)-[:K*]->(b) } RETURN a.i, b.i",
    "MATCH (a:N {i: $s}), (b:N) WHERE (a)-[:K*]-(b) RETURN b.i",
    "MATCH (a:N {i: $s}) MATCH (b:N) MATCH (a)-[:K*0..]->(b) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})-[:K*]->(b) WHERE b.i <> 2 RETURN b.i % 2, count(DISTINCT b.i)",
    "MATCH (b)<-[:K*]-(a:N {i: $s}) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})-[:K*]->(b), (c:N {i: 0}) RETURN DISTINCT b.i, c.i",
    "OPTIONAL MATCH (a:N {i: $s})-[:L*]->(b) RETURN DISTINCT b.i",
    "MATCH (a:N {i: $s})-[:K*]->(b) RETURN DISTINCT 1 / (b.i - 3)",
    "MATCH (a:N) WHERE NOT EXISTS { (a)-[:K*]-(:M {i: $s}) } RETURN a.i",
    "MATCH (a)-[:K*]->(b) WHERE id(a) = $s RETURN DISTINCT b.i",
    "MATCH (a)-[:K*]->(b:N {i: $s}) RETURN DISTINCT a.i",
];

#[test]
fn distinct_ends_are_the_ends_of_every_trail_in_the_order_the_trails_first_end_at_them() {
    let mut rng = test_scale::Rng(test_scale::seed());
    let mut rows = 0;
    for _ in 0..test_scale::cases(60) {
        let (alone, split) = sampled_graph(&mut rng);
        for query in SAMPLED {
            let parameters = Parameters::from([("s", rng.below(5) as i64)]);
            let once = outcome(&alone, query, &parameters);
            let every = by_every_trail(|| outcome(&alone, query, &parameters));
            assert_eq!(once, every, "{query} with {parameters:?}");
            let shared = outcome(&split, query, &parameters);
            assert_eq!(
                shared, every,
                "{query} with {parameters:?} on several threads"
            );
            rows += once.map_or(0, |rows| rows.len());
        }
    }
    assert!(rows > 0, "no sampled query gave a row");
}
