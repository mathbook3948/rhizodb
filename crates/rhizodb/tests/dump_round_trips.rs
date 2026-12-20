//! Random graphs that hold every value type, under indexes of every kind over labels and
//! relationship types, exported and imported into a new file that is then reopened. The copy
//! must export the same bytes, answer the same queries over every element, and give the same
//! answers to every index-served query. Also checks a dump of a database installed from a
//! snapshot taken while a writer commits, and an import into a session peer's file.

mod support;

use std::collections::BTreeMap;

use rhizodb::CoordinateType;
use rhizodb::Crs;
use rhizodb::Database;
use rhizodb::Date;
use rhizodb::DateTime;
use rhizodb::Duration;
use rhizodb::IndexTarget;
use rhizodb::LocalDateTime;
use rhizodb::LocalTime;
use rhizodb::NodeId;
use rhizodb::Parameters;
use rhizodb::Point;
use rhizodb::Temporal;
use rhizodb::Time;
use rhizodb::Uuid;
use rhizodb::Value;
use rhizodb::Vector;
use rhizodb::VectorMetric;
use support::*;

const FAST_RUNS: u64 = 12;
const LABELS: [&str; 4] = ["A", "B", "Ünï", "𝄞"];
const TYPES: [&str; 3] = ["T", "U", "東京"];
const KEYS: [&str; 7] = ["p", "q", "text", "vec", "k\\ey", "𝄞key", "name"];
const WORDS: [&str; 8] = [
    "alpha",
    "beta",
    "gamma",
    "Straße",
    "東京タワー",
    "ﬁne",
    "😀",
    "",
];
const ZONES: [&str; 6] = [
    "Europe/Berlin",
    "America/New_York",
    "Asia/Kolkata",
    "Australia/Lord_Howe",
    "Pacific/Chatham",
    "UTC",
];

fn parameters(entries: impl IntoIterator<Item = (String, Value)>) -> Parameters {
    entries.into_iter().collect()
}

fn float(rng: &mut Rng) -> f64 {
    match rng.below(8) {
        0 => f64::from_bits(0x7ff0_0000_0000_0000 | (rng.next_u64() & 0x000f_ffff_ffff_ffff) | 1),
        1 => *rng.pick(&[
            0.0,
            -0.0,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MIN_POSITIVE / 2.0,
        ]),
        2 => *rng.pick(&[f64::MAX, f64::MIN, f64::EPSILON, 1.0, -1.0, 0.1]),
        3 => f64::from_bits(rng.next_u64()),
        _ => (rng.below(2001) as f64 - 1000.0) / 8.0,
    }
}

fn integer(rng: &mut Rng) -> i64 {
    match rng.below(4) {
        0 => *rng.pick(&[i64::MIN, i64::MAX, 0, -1, 1, i64::MIN + 1]),
        1 => rng.next_u64() as i64,
        _ => rng.below(20) as i64 - 10,
    }
}

fn text(rng: &mut Rng) -> String {
    match rng.below(6) {
        0 => String::new(),
        1 => "\u{0}\u{1f}\"\\\n\r\t\u{7f}\u{2028}\u{fffd}".to_owned(),
        2 => (0..rng.below(4))
            .map(|_| char::from_u32(0x1_0000 + rng.below(0xf_0000) as u32).unwrap_or('𝄞'))
            .collect(),
        _ => (0..rng.below(4))
            .map(|_| *rng.pick(&WORDS))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

fn date(rng: &mut Rng) -> Date {
    loop {
        let year = match rng.below(4) {
            0 => rng.below(2_000_001) as i64 - 1_000_000,
            1 => *rng.pick(&[-1, 0, 1, 9999, 10000, -9999, -10000]),
            _ => 1900 + rng.below(200) as i64,
        };
        let month = 1 + rng.below(12) as u32;
        let day = 1 + rng.below(31) as u32;
        if let Some(date) = Date::from_ymd(year, month, day) {
            return date;
        }
    }
}

fn local_time(rng: &mut Rng) -> LocalTime {
    let nanosecond = match rng.below(3) {
        0 => 0,
        1 => 999_999_999,
        _ => rng.below(1_000_000_000) as u32,
    };
    LocalTime::from_hms_nano(
        rng.below(24) as u32,
        rng.below(60) as u32,
        rng.below(60) as u32,
        nanosecond,
    )
    .unwrap()
}

fn offset(rng: &mut Rng) -> i32 {
    match rng.below(3) {
        0 => *rng.pick(&[0, 64_800, -64_800, 1, -1, 19_800, 45_296]),
        _ => rng.below(129_601) as i32 - 64_800,
    }
}

fn temporal(rng: &mut Rng) -> Temporal {
    loop {
        let local = LocalDateTime::new(date(rng), local_time(rng));
        let value = match rng.below(7) {
            0 => Some(Temporal::Date(date(rng))),
            1 => Some(Temporal::LocalTime(local_time(rng))),
            2 => Time::new(local_time(rng), offset(rng)).map(Temporal::Time),
            3 => Some(Temporal::LocalDateTime(local)),
            4 => DateTime::with_offset(local, offset(rng)).map(Temporal::DateTime),
            5 => {
                let near = LocalDateTime::new(
                    Date::from_ymd(
                        *rng.pick(&[2024, 2025, 1970, 2038]),
                        *rng.pick(&[3, 4, 10, 11]),
                        1 + rng.below(31) as u32,
                    )
                    .unwrap_or(Date::from_ymd(2024, 3, 31).unwrap()),
                    LocalTime::from_hms_nano(rng.below(4) as u32, rng.below(60) as u32, 0, 0)
                        .unwrap(),
                );
                let local = if rng.chance(1, 2) { near } else { local };
                DateTime::in_zone(local, rng.pick(&ZONES)).map(Temporal::DateTime)
            }
            _ => {
                let part = |rng: &mut Rng| match rng.below(3) {
                    0 => *rng.pick(&[i64::MAX / 4, i64::MIN / 4, 0]),
                    _ => rng.below(2001) as i64 - 1000,
                };
                let (months, days, seconds) = (part(rng), part(rng), part(rng));
                Duration::new(
                    months,
                    days,
                    seconds,
                    rng.below(2_000_000_000) as i64 - 1_000_000_000,
                )
                .map(Temporal::Duration)
            }
        };
        if let Some(value) = value {
            return value;
        }
    }
}

fn point(rng: &mut Rng) -> Point {
    let crs = *rng.pick(&[Crs::Wgs84, Crs::Wgs84_3d, Crs::Cartesian, Crs::Cartesian3d]);
    let coordinates: Vec<f64> = (0..crs.dimensions())
        .map(|_| (rng.below(721) as f64 - 360.0) / 4.0 + *rng.pick(&[0.0, -0.0, 0.125]))
        .collect();
    Point::new(crs, &coordinates)
        .unwrap_or_else(|_| Point::new(Crs::Cartesian, &[1.5, -0.0]).unwrap())
}

fn vector(rng: &mut Rng) -> Vector {
    let kind = *rng.pick(&CoordinateType::ALL);
    let coordinates: Vec<f64> = (0..1 + rng.below(4))
        .map(|_| (rng.below(255) as f64 - 127.0) / 4.0 + *rng.pick(&[0.0, -0.0, 0.1]))
        .collect();
    Vector::from_floats(&coordinates, kind).unwrap()
}

fn value(rng: &mut Rng, depth: u32) -> Value {
    if rng.chance(1, 12) {
        return Value::Point(point(rng));
    }
    if rng.chance(1, 12) {
        return Value::Uuid(Uuid::from_bits(integer(rng), integer(rng)));
    }
    if depth == 0 && rng.chance(1, 12) {
        return Value::Vector(vector(rng));
    }
    match rng.below(if depth < 3 { 9 } else { 8 }) {
        0 => Value::Boolean(rng.chance(1, 2)),
        1 => Value::Integer(integer(rng)),
        2 => Value::Float(float(rng)),
        3 => Value::String(text(rng)),
        4 => Value::Bytes((0..rng.below(5)).map(|_| rng.below(256) as u8).collect()),
        5 | 6 => Value::Temporal(temporal(rng)),
        7 => Value::String((*rng.pick(&WORDS)).to_owned()),
        _ => Value::List((0..rng.below(4)).map(|_| value(rng, depth + 1)).collect()),
    }
}

/// A value for `key`, shaped so the index over that key has something to index most of the
/// time and something it must skip the rest of it.
fn keyed_value(rng: &mut Rng, key: &str) -> Value {
    match (key, rng.below(4)) {
        ("vec", 0..=2) => Value::List(
            (0..2)
                .map(|_| Value::Float((rng.below(41) as f64 - 20.0) / 4.0))
                .collect(),
        ),
        ("text" | "name", 0..=2) => Value::String(text(rng)),
        ("p", 0..=2) => match rng.below(5) {
            0 => Value::Float(*rng.pick(&[0.0, -0.0, f64::NAN, 1.0])),
            1 => Value::String((*rng.pick(&WORDS)).to_owned()),
            2 => Value::Temporal(Temporal::Date(
                Date::from_ymd(2024, 1, 1 + rng.below(3) as u32).unwrap(),
            )),
            3 => Value::Point(*rng.pick(&[
                Point::new(Crs::Cartesian, &[0.0, 1.0]).unwrap(),
                Point::new(Crs::Cartesian, &[-0.0, 1.0]).unwrap(),
                Point::new(Crs::Wgs84, &[0.0, 1.0]).unwrap(),
            ])),
            _ => Value::Integer(rng.below(4) as i64),
        },
        _ => value(rng, 0),
    }
}

fn properties(rng: &mut Rng) -> Vec<(String, Value)> {
    let mut chosen = BTreeMap::new();
    for _ in 0..rng.below(5) {
        let key = *rng.pick(&KEYS);
        chosen.insert(key.to_owned(), keyed_value(rng, key));
    }
    chosen.into_iter().collect()
}

fn quoted(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn property_map(entries: &[(String, Value)]) -> (String, Vec<(String, Value)>) {
    let text = entries
        .iter()
        .enumerate()
        .map(|(at, (key, _))| format!("{}: $v{at}", quoted(key)))
        .collect::<Vec<_>>()
        .join(", ");
    let bound = entries
        .iter()
        .enumerate()
        .map(|(at, (_, value))| (format!("v{at}"), value.clone()))
        .collect();
    (format!("{{{text}}}"), bound)
}

fn create_indexes(db: &Database, which: u64) {
    let all: [&dyn Fn(&Database); 6] = [
        &|db| {
            db.create_keyword_index("kw_nodes", IndexTarget::Label("A"), &["text", "name"])
                .unwrap()
        },
        &|db| {
            db.create_keyword_index("kw_rels", IndexTarget::RelationshipType("T"), &["text"])
                .unwrap()
        },
        &|db| {
            db.create_vector_index(
                "vec_nodes",
                IndexTarget::Label("B"),
                "vec",
                2,
                VectorMetric::Cosine,
            )
            .unwrap()
        },
        &|db| {
            db.create_vector_index(
                "vec_rels",
                IndexTarget::RelationshipType("U"),
                "vec",
                2,
                VectorMetric::Euclidean,
            )
            .unwrap()
        },
        &|db| {
            db.create_property_index("p_nodes", IndexTarget::Label("A"), "p")
                .unwrap()
        },
        &|db| {
            db.create_property_index("p_rels", IndexTarget::RelationshipType("T"), "p")
                .unwrap()
        },
    ];
    for (at, create) in all.iter().enumerate() {
        if which & (1 << at) != 0 {
            create(db);
        }
    }
}

/// How [`build`] creates nodes and relationships.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Creates {
    ByQuery,
    ByMethod,
}

fn build(db: &Database, rng: &mut Rng, creates: Creates) {
    let before = rng.below(64);
    create_indexes(db, before);
    let mut nodes: Vec<i64> = Vec::new();
    let mut relationships: Vec<i64> = Vec::new();
    for _ in 0..1 + rng.below(12) {
        let mut tx = db.begin_write().unwrap();
        let mut created_nodes = Vec::new();
        let mut created_relationships = Vec::new();
        let mut deleted_nodes = Vec::new();
        let mut deleted_relationships = Vec::new();
        for _ in 0..rng.below(30) {
            let live: Vec<i64> = nodes
                .iter()
                .chain(&created_nodes)
                .filter(|id| !deleted_nodes.contains(*id))
                .copied()
                .collect();
            match rng.below(10) {
                0..=3 => {
                    let labels: Vec<&str> = (0..rng.below(3)).map(|_| *rng.pick(&LABELS)).collect();
                    let entries = properties(rng);
                    let id = match creates {
                        Creates::ByQuery => {
                            let labels: String = labels
                                .iter()
                                .map(|label| format!(":{}", quoted(label)))
                                .collect();
                            let (map, bound) = property_map(&entries);
                            let rows = tx
                                .execute(
                                    &format!("INSERT (n{labels} {map}) RETURN id(n)"),
                                    &parameters(bound),
                                )
                                .unwrap()
                                .rows()
                                .to_vec();
                            ints(&rows)[0]
                        }
                        Creates::ByMethod => {
                            let entries = entries
                                .iter()
                                .map(|(key, value)| (key.as_str(), value.clone()));
                            i64::try_from(tx.create_node(&labels, entries).unwrap().as_u64())
                                .unwrap()
                        }
                    };
                    created_nodes.push(id);
                }
                4..=6 if !live.is_empty() => {
                    let entries = properties(rng);
                    let (source, target) = (*rng.pick(&live), *rng.pick(&live));
                    let rel_type = *rng.pick(&TYPES);
                    let id = match creates {
                        Creates::ByQuery => {
                            let (map, mut bound) = property_map(&entries);
                            bound.push(("a".to_owned(), Value::Integer(source)));
                            bound.push(("b".to_owned(), Value::Integer(target)));
                            let rows = tx
                                .execute(
                                    &format!(
                                        "MATCH (a), (b) WHERE id(a) = $a AND id(b) = $b \
                                         INSERT (a)-[r:{} {map}]->(b) RETURN id(r)",
                                        quoted(rel_type)
                                    ),
                                    &parameters(bound),
                                )
                                .unwrap()
                                .rows()
                                .to_vec();
                            ints(&rows)[0]
                        }
                        Creates::ByMethod => {
                            let entries = entries
                                .iter()
                                .map(|(key, value)| (key.as_str(), value.clone()));
                            let source = NodeId::from_u64(u64::try_from(source).unwrap());
                            let target = NodeId::from_u64(u64::try_from(target).unwrap());
                            let created = tx.create_relationship(source, rel_type, target, entries);
                            i64::try_from(created.unwrap().as_u64()).unwrap()
                        }
                    };
                    created_relationships.push(id);
                }
                7 if !live.is_empty() => {
                    let key = *rng.pick(&KEYS);
                    let bound = [
                        ("id".to_owned(), Value::Integer(*rng.pick(&live))),
                        ("v".to_owned(), keyed_value(rng, key)),
                    ];
                    tx.execute(
                        &format!("MATCH (n) WHERE id(n) = $id SET n.{} = $v", quoted(key)),
                        &parameters(bound),
                    )
                    .unwrap();
                }
                8 if !live.is_empty() => {
                    let id = *rng.pick(&live);
                    tx.execute(
                        "MATCH (n) WHERE id(n) = $id DETACH DELETE n",
                        &parameters([("id".to_owned(), Value::Integer(id))]),
                    )
                    .unwrap();
                    deleted_nodes.push(id);
                }
                9 => {
                    let live_relationships: Vec<i64> = relationships
                        .iter()
                        .chain(&created_relationships)
                        .filter(|id| !deleted_relationships.contains(*id))
                        .copied()
                        .collect();
                    if !live_relationships.is_empty() {
                        let id = *rng.pick(&live_relationships);
                        tx.execute(
                            "MATCH ()-[r]->() WHERE id(r) = $id DELETE r",
                            &parameters([("id".to_owned(), Value::Integer(id))]),
                        )
                        .unwrap();
                        deleted_relationships.push(id);
                    }
                }
                _ => {}
            }
        }
        if rng.chance(1, 5) {
            tx.rollback().unwrap();
        } else {
            tx.commit().unwrap();
            nodes.extend(created_nodes);
            relationships.extend(created_relationships);
            nodes.retain(|id| !deleted_nodes.contains(id));
            let alive: Vec<i64> = run(db, "MATCH ()-[r]->() RETURN id(r)")
                .iter()
                .map(|row| match row[0] {
                    Value::Integer(id) => id,
                    _ => unreachable!(),
                })
                .collect();
            relationships.retain(|id| alive.contains(id));
        }
    }
    let after = rng.below(64) & !before;
    create_indexes(db, after);
}

fn exported(db: &Database) -> Vec<u8> {
    let mut out = Vec::new();
    db.export(&mut out).unwrap();
    out
}

/// Every answer the database gives over its elements and its indexes, as text that tells
/// floats apart by their bits.
fn answers(db: &Database) -> Vec<String> {
    let mut queries: Vec<(String, Parameters)> = [
        "MATCH (n) RETURN id(n), labels(n), properties(n) ORDER BY id(n)",
        "MATCH (a)-[r]->(b) RETURN id(r), type(r), id(a), id(b), properties(r) ORDER BY id(r)",
        "MATCH (n:A) RETURN count(n)",
        "MATCH ()-[r:T]->() RETURN count(r)",
    ]
    .into_iter()
    .map(|query| (query.to_owned(), Parameters::new()))
    .collect();
    let bind = |value: Value| Parameters::from([("v".to_owned(), value)]);
    for word in [
        "alpha",
        "beta gamma",
        "strasse",
        "東京",
        "fine",
        "alp*",
        "\"beta gamma\"",
        "😀",
    ] {
        for index in ["kw_nodes", "kw_rels"] {
            let call = if index == "kw_nodes" {
                "queryNodes"
            } else {
                "queryRelationships"
            };
            let yielded = if index == "kw_nodes" {
                "node"
            } else {
                "relationship"
            };
            queries.push((
                format!(
                    "CALL db.index.keyword.{call}('{index}', $v, 1000) YIELD {yielded}, score \
                     RETURN id({yielded}), score ORDER BY id({yielded})"
                ),
                bind(Value::String(word.to_owned())),
            ));
        }
    }
    for vector in [[1.0, 0.0], [-0.5, 2.0], [3.0, 3.0]] {
        let vector = Value::List(vector.into_iter().map(Value::Float).collect());
        queries.push((
            "CALL db.index.vector.queryNodes('vec_nodes', $v, 1000) YIELD node, score \
             RETURN id(node), score ORDER BY id(node)"
                .to_owned(),
            bind(vector.clone()),
        ));
        queries.push((
            "CALL db.index.vector.queryRelationships('vec_rels', $v, 1000) YIELD relationship, score \
             RETURN id(relationship), score ORDER BY id(relationship)"
                .to_owned(),
            bind(vector),
        ));
    }
    for value in [
        Value::Integer(0),
        Value::Integer(1),
        Value::Float(0.0),
        Value::Float(-0.0),
        Value::Float(1.0),
        Value::String("alpha".to_owned()),
        Value::String(String::new()),
        Value::Temporal(Temporal::Date(Date::from_ymd(2024, 1, 2).unwrap())),
    ] {
        queries.push((
            "MATCH (n:A) WHERE n.p = $v RETURN id(n) ORDER BY id(n)".to_owned(),
            bind(value.clone()),
        ));
        queries.push((
            "MATCH (n:A {p: $v}) RETURN id(n) ORDER BY id(n)".to_owned(),
            bind(value.clone()),
        ));
        queries.push((
            "MATCH ()-[r:T]->() WHERE r.p = $v RETURN id(r) ORDER BY id(r)".to_owned(),
            bind(value.clone()),
        ));
        queries.push((
            "MATCH (n:A) WHERE n.p > $v RETURN id(n) ORDER BY id(n)".to_owned(),
            bind(value),
        ));
    }
    queries
        .into_iter()
        .map(
            |(query, parameters)| match db.execute(&query, &parameters) {
                Ok(result) => format!("{query}: {}", shown(result.rows())),
                Err(error) => format!("{query}: {:?}", error.kind()),
            },
        )
        .collect()
}

fn shown(rows: &[Vec<Value>]) -> String {
    fn write(out: &mut String, value: &Value) {
        match value {
            Value::Float(float) => out.push_str(&format!("f{:016x}", float.to_bits())),
            Value::List(items) => {
                out.push('[');
                for item in items {
                    write(out, item);
                    out.push(',');
                }
                out.push(']');
            }
            Value::Map(entries) => {
                out.push('{');
                for (key, item) in entries {
                    out.push_str(&format!("{key:?}:"));
                    write(out, item);
                    out.push(',');
                }
                out.push('}');
            }
            other => out.push_str(&format!("{other:?}")),
        }
    }
    let mut out = String::new();
    for row in rows {
        for item in row {
            write(&mut out, item);
            out.push(' ');
        }
        out.push('\n');
    }
    out
}

fn check_seed(seed: u64, directory: &std::path::Path) {
    let mut rng = Rng::new(seed);
    let source_path = directory.join(format!("source-{seed}.rhizodb"));
    let source = options().open(&source_path).unwrap();
    build(&source, &mut rng, Creates::ByQuery);
    let dump = exported(&source);
    let expected = answers(&source);
    let copy_path = directory.join(format!("copy-{seed}.rhizodb"));
    let copy = options().open(&copy_path).unwrap();
    copy.import(dump.as_slice()).unwrap();
    let fail = |what: &str| -> ! {
        panic!(
            "seed {seed} (replay with RHIZODB_TEST_SEED={seed}): {what}\ndump:\n{}",
            String::from_utf8_lossy(&dump)
        )
    };
    let compare = |db: &Database, when: &str| {
        if exported(db) != dump {
            fail(&format!("the copy {when} exports other bytes"));
        }
        for (want, got) in expected.iter().zip(answers(db)) {
            if *want != got {
                fail(&format!(
                    "the copy {when} answers\n{got}\ninstead of\n{want}"
                ));
            }
        }
        db.check()
            .unwrap_or_else(|error| fail(&format!("the copy {when} fails check: {error}")));
    };
    compare(&copy, "right after the import");
    drop(copy);
    let copy = options().open(&copy_path).unwrap();
    compare(&copy, "once reopened");
    copy.compact().unwrap();
    compare(&copy, "once compacted");
    let next = run(&source, "INSERT (n)-[r:T]->(n) RETURN id(n), id(r)");
    if run(&copy, "INSERT (n)-[r:T]->(n) RETURN id(n), id(r)") != next {
        fail("the copy gives other IDs to new elements");
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_random_graph_with_every_value_and_index_imports_as_it_was_exported() {
    let directory = tempfile::tempdir().unwrap();
    let base = seed();
    let fresh = (0..cases(FAST_RUNS)).map(|offset| base.wrapping_add(offset));
    for seed in
        regression_seeds("a_random_graph_with_every_value_and_index_imports_as_it_was_exported")
            .into_iter()
            .chain(fresh)
    {
        check_seed(seed, directory.path());
    }
}

#[test]
fn a_random_graph_created_by_transaction_methods_is_the_one_queries_create() {
    let base = seed();
    for seed in (0..cases(FAST_RUNS)).map(|offset| base.wrapping_add(offset)) {
        let by_query = options().in_memory().unwrap();
        build(&by_query, &mut Rng::new(seed), Creates::ByQuery);
        let by_method = options().in_memory().unwrap();
        build(&by_method, &mut Rng::new(seed), Creates::ByMethod);
        let replay = format!("seed {seed} (replay with RHIZODB_TEST_SEED={seed})");
        assert!(
            exported(&by_method) == exported(&by_query),
            "{replay}: other bytes exported"
        );
        assert_eq!(answers(&by_method), answers(&by_query), "{replay}");
        by_method.check().unwrap();
    }
}

#[test]
fn a_replica_installed_from_a_snapshot_taken_during_writes_exports_one_commit_whole() {
    let directory = tempfile::tempdir().unwrap();
    let writer = std::sync::Arc::new(
        options()
            .open(directory.path().join("writer.rhizodb"))
            .unwrap(),
    );
    writer
        .create_property_index("by_i", IndexTarget::Label("N"), "i")
        .unwrap();
    writer
        .create_keyword_index("words", IndexTarget::RelationshipType("NEXT"), &["text"])
        .unwrap();
    run(&writer, "INSERT (:Head {last: 0})");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let committing = {
        let writer = std::sync::Arc::clone(&writer);
        let stop = std::sync::Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut step = 0i64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                step += 1;
                let mut tx = writer.begin_write().unwrap();
                let bound = Parameters::from([("k".to_owned(), Value::Integer(step))]);
                tx.execute(
                    "INSERT (:N {i: $k, at: datetime({year: 2024, month: 3, day: 31, hour: 2, \
                     minute: 30, timezone: 'Europe/Berlin'}) + duration({seconds: $k})})",
                    &bound,
                )
                .unwrap();
                tx.execute(
                    "MATCH (a:N {i: $k - 1}), (b:N {i: $k}) \
                     INSERT (a)-[:NEXT {text: 'step ' + toString($k)}]->(b)",
                    &bound,
                )
                .unwrap();
                tx.execute("MATCH (h:Head) SET h.last = $k", &bound)
                    .unwrap();
                tx.commit().unwrap();
            }
            step
        })
    };
    for round in 0..6 {
        while ints(&run(&writer, "MATCH (h:Head) RETURN h.last"))[0] < 20 * (round + 1) {
            std::thread::yield_now();
        }
        if round % 2 == 1 {
            writer.compact().unwrap();
        }
        let snapshot = writer.snapshot().unwrap();
        let mut stream = vec![0; usize::try_from(snapshot.len()).unwrap()];
        let mut offset = 0;
        while offset < stream.len() {
            offset += snapshot
                .read_at(offset as u64, &mut stream[offset..])
                .unwrap();
        }
        let replica = Database::install_snapshot(
            directory.path().join(format!("replica-{round}.rhizodb")),
            stream.as_slice(),
        )
        .unwrap();
        for catch_up in 0..3 {
            if catch_up > 0 {
                let changes = writer
                    .changes_since(&replica.position(), 4096 << catch_up)
                    .unwrap();
                replica.apply(&changes).unwrap();
            }
            let head = ints(&run(&replica, "MATCH (h:Head) RETURN h.last"));
            let last = head.first().copied().unwrap_or(0);
            assert_eq!(
                ints(&run(&replica, "MATCH (n:N) RETURN n.i ORDER BY n.i")),
                (1..=last).collect::<Vec<_>>()
            );
            assert_eq!(
                ints(&run(&replica, "MATCH ()-[r:NEXT]->() RETURN count(r)")),
                [(last - 1).max(0)]
            );
            let dump = exported(&replica);
            let copy = options()
                .open(
                    directory
                        .path()
                        .join(format!("copy-{round}-{catch_up}.rhizodb")),
                )
                .unwrap();
            copy.import(dump.as_slice()).unwrap();
            assert_eq!(exported(&copy), dump);
            assert_eq!(answers(&copy), answers(&replica));
            let probe = Parameters::from([("t".to_owned(), Value::String(format!("step {last}")))]);
            let query = "CALL db.index.keyword.queryRelationships('words', $t, 5) \
                         YIELD relationship, score RETURN id(relationship), score";
            let answer = |db: &Database| match db.execute(query, &probe) {
                Ok(result) => shown(result.rows()),
                Err(error) => format!("{:?}", error.kind()),
            };
            assert_eq!(answer(&copy), answer(&replica));
        }
        drop(snapshot);
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    committing.join().unwrap();
}

#[test]
fn the_guide_shows_the_dump_that_export_writes() {
    let db = db();
    db.create_property_index("by_name", IndexTarget::Label("Person"), "name")
        .unwrap();
    run(
        &db,
        "INSERT (:Person {name: 'Ada', born: 1815, height: 1.65})-[:KNOWS]->(:Person {name: 'Grace'})",
    );
    let guide = include_str!("../src/guide.md");
    let start = guide.find("{\"type\":\"header\"").unwrap();
    let end = start + guide[start..].find("```").unwrap();
    assert_eq!(String::from_utf8(exported(&db)).unwrap(), guide[start..end]);
}
