use std::collections::BTreeMap;

use crate::Database;
use crate::ErrorKind;
use crate::OpenOptions;
use crate::Parameters;
use crate::Value;
use crate::query::budget::walked;
use crate::query::stream::in_turn;
use crate::test_scale;

const CONNECT: &str = "UNWIND range(0, size($from) - 1) AS i \
    MATCH (a) WHERE id(a) = $from[i] MATCH (b) WHERE id(b) = $to[i] \
    CREATE (a)-[:R {since: $since[i]}]->(b)";

const RELATIONSHIPS: &str = "MATCH (a)-[r]->(b) \
    RETURN id(r) AS r, a.k, type(r), r.since, b.k, labels(b) ORDER BY r";

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

fn graph(nodes: usize) -> (Database, Vec<i64>) {
    let db = OpenOptions::new().threads(1).in_memory().unwrap();
    let created = db
        .execute(
            "UNWIND range(0, $n - 1) AS k CREATE (n {k: k}) RETURN id(n)",
            &Parameters::from([("n", Value::Integer(nodes as i64))]),
        )
        .unwrap();
    let ids = created
        .rows()
        .iter()
        .map(|row| match row[0] {
            Value::Integer(id) => id,
            _ => panic!("id() gave {row:?}"),
        })
        .collect();
    (db, ids)
}

fn edges(ids: &[i64], count: usize) -> Parameters {
    let pick = |at: usize| Value::Integer(ids[at * 7 % ids.len()]);
    Parameters::from([
        ("from", Value::List((0..count).map(pick).collect())),
        (
            "to",
            Value::List((0..count).map(|at| pick(at + 1)).collect()),
        ),
        (
            "since",
            Value::List((0..count).map(|at| Value::Integer(at as i64)).collect()),
        ),
    ])
}

fn relationship_count(db: &Database) -> Value {
    db.execute("MATCH ()-[r]->() RETURN count(r)", &Parameters::new())
        .unwrap()
        .rows()[0][0]
        .clone()
}

#[test]
fn connecting_nodes_by_id_lists_holds_no_row_per_relationship() {
    let walks = |count: usize, apart: bool| {
        let (db, ids) = graph(100);
        let parameters = edges(&ids, count);
        let run = || walked(|| db.execute(CONNECT, &parameters).unwrap()).1;
        let walked = if apart { in_turn(run) } else { run() };
        assert_eq!(relationship_count(&db), Value::Integer(count as i64));
        walked
    };
    let small = walks(50, false);
    let large = walks(500, false);
    assert_eq!(
        small, large,
        "the budget walked {small} row slots for 50 relationships and {large} for 500"
    );
    let apart = walks(500, true);
    assert!(
        apart > 500,
        "the clauses applied in turn walked only {apart} row slots for 500 relationships"
    );
}

#[test]
fn connecting_nodes_by_id_lists_gives_each_relationship_in_list_order() {
    let (db, ids) = graph(10);
    let since = Value::List((0..4).map(Value::Integer).collect());
    let ends = |at: [usize; 4]| Value::List(at.iter().map(|at| Value::Integer(ids[*at])).collect());
    db.execute(
        CONNECT,
        &Parameters::from([
            ("from", ends([3, 1, 4, 1])),
            ("to", ends([5, 9, 2, 6])),
            ("since", since),
        ]),
    )
    .unwrap();
    let found = db.execute(RELATIONSHIPS, &Parameters::new()).unwrap();
    let pairs: Vec<(Value, Value, Value)> = found
        .rows()
        .iter()
        .map(|row| (row[1].clone(), row[3].clone(), row[4].clone()))
        .collect();
    let expected: Vec<(Value, Value, Value)> = [(3, 0, 5), (1, 1, 9), (4, 2, 2), (1, 3, 6)]
        .into_iter()
        .map(|(a, since, b)| (Value::Integer(a), Value::Integer(since), Value::Integer(b)))
        .collect();
    assert_eq!(pairs, expected);
}

const QUERIES: &[&str] = &[
    "UNWIND $ids AS i MATCH (a) WHERE id(a) = i RETURN i, a.k",
    "UNWIND range(0, size($from) - 1) AS i MATCH (a) WHERE id(a) = $from[i] \
     MATCH (b) WHERE id(b) = $to[i] RETURN i, a.k, b.k",
    CONNECT,
    "UNWIND range(0, size($from) - 1) AS i MATCH (a) WHERE id(a) = $from[i] \
     MATCH (b) WHERE id(b) = $to[i] CREATE (a)-[r:R {since: $since[i]}]->(b) \
     RETURN i, r.since",
    "UNWIND [0, 1] AS j UNWIND $ids AS i MATCH (a) WHERE id(a) = i + j RETURN j, i, a.k",
    "UNWIND $ids AS i MATCH (a) WHERE id(a) = i MATCH (b) WHERE id(b) = id(a) + 1 \
     CREATE (a)-[:S]->(b)",
    "UNWIND $from AS i MATCH (a) WHERE id(a) = i CREATE (a)-[:T]->(:New {k: i})",
    "UNWIND range(0, 3) AS i MATCH (a) WHERE id(a) = $text[i] RETURN a.k",
    "MATCH (n) WHERE n.k % 3 = 1 DETACH DELETE n WITH count(*) AS gone \
     UNWIND range(0, size($from) - 1) AS i MATCH (a) WHERE id(a) = $from[i] \
     MATCH (b) WHERE id(b) = $to[i] CREATE (a)-[:R {since: gone}]->(b)",
    "UNWIND range(0, size($from) - 1) AS i MATCH (a) WHERE id(a) = $from[i] \
     MATCH (b) WHERE id(b) = $to[i] CREATE (a)-[:R {since: $since[i]}]->(b) \
     WITH count(*) AS made RETURN made",
];

type Outcome = Result<Vec<String>, ErrorKind>;

fn outcome(db: &Database, text: &str, parameters: &Parameters) -> (Outcome, Outcome) {
    let rows = |text: &str, parameters: &Parameters| {
        db.execute(text, parameters)
            .map(|result| result.rows().iter().map(|row| format!("{row:?}")).collect())
            .map_err(|error| error.kind())
    };
    (
        rows(text, parameters),
        rows(RELATIONSHIPS, &Parameters::new()),
    )
}

fn id_value(rng: &mut Rng, ids: &[i64]) -> Value {
    let live = Value::Integer(ids[rng.below(ids.len() as u64) as usize]);
    match rng.below(12) {
        0 => Value::Null,
        1 => Value::Integer(-1),
        2 => Value::Integer(i64::MAX),
        3 => Value::from("x"),
        4 => match live {
            Value::Integer(id) => Value::Float(id as f64),
            other => other,
        },
        5 => Value::Float(0.5),
        6 => Value::List(vec![Value::Integer(1)]),
        _ => live,
    }
}

fn since_value(rng: &mut Rng) -> Value {
    match rng.below(10) {
        0 => Value::Null,
        1 => Value::from("s"),
        2 => Value::Map(BTreeMap::from([("x".to_owned(), Value::Integer(1))])),
        3 => Value::List(vec![Value::Integer(1), Value::Integer(2)]),
        _ => Value::Integer(rng.below(100) as i64),
    }
}

fn parameters(rng: &mut Rng, ids: &[i64]) -> Parameters {
    let length = rng.below(12) as usize;
    let mut list = |values: &mut dyn FnMut(&mut Rng) -> Value| {
        Value::List((0..length).map(|_| values(rng)).collect())
    };
    let from = list(&mut |rng| id_value(rng, ids));
    let to = list(&mut |rng| id_value(rng, ids));
    let since = list(&mut since_value);
    let ids_list = list(&mut |rng| id_value(rng, ids));
    let text = match rng.below(3) {
        0 => Value::from("abcd"),
        1 => Value::Null,
        _ => from.clone(),
    };
    Parameters::from([
        ("from", from),
        ("to", to),
        ("since", since),
        ("ids", ids_list),
        ("text", text),
    ])
}

#[test]
fn an_unwind_and_the_id_lookups_after_it_give_what_applying_them_in_turn_gives() {
    let mut rng = Rng(test_scale::seed());
    let (mut found, mut failed) = (0, 0);
    for _ in 0..test_scale::cases(60) {
        let nodes = 3 + rng.below(20) as usize;
        let deleted = rng.below(4);
        let build = || {
            let (db, ids) = graph(nodes);
            db.execute(
                "MATCH (n) WHERE n.k % 4 = $deleted DELETE n",
                &Parameters::from([("deleted", Value::Integer(deleted as i64))]),
            )
            .unwrap();
            (db, ids)
        };
        let (together, ids) = build();
        let (apart, _) = build();
        let parameters = parameters(&mut rng, &ids);
        for text in QUERIES {
            let joined = outcome(&together, text, &parameters);
            let in_turn = in_turn(|| outcome(&apart, text, &parameters));
            assert_eq!(joined, in_turn, "{text}\n{parameters:?}");
            match joined.0 {
                Ok(_) => found += 1,
                Err(_) => failed += 1,
            }
        }
    }
    assert!(
        found > 0 && failed > 0,
        "{found} queries gave rows, {failed} failed"
    );
}
