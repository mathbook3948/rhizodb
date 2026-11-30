//! Random pairs of GQL queries that must give the same rows by the meaning of the language, such
//! as an `OPTIONAL MATCH` and the union of its matches and its misses, `EXISTS` and a positive
//! `COUNT`, or `min` and the first row of an ordered query, run over random small graphs with
//! nulls, mixed types, lists, temporals, self-loops, and parallel relationships. Each first query
//! also runs on four threads, with property indexes, and after a dump and an import of the
//! graph, which must all give the answer of one thread, and so must random writes, after which
//! the graph and a dump and import of it are compared on every setup.

mod support;

use rhizodb::Database;
use rhizodb::Error;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Procedure;
use rhizodb::ProcedureOutput;
use rhizodb::QueryResult;
use rhizodb::Value;
use rhizodb::ValueType;
use support::Rng;
use support::cases;
use support::regression_seeds;
use support::seed;

const KEYS: [&str; 5] = ["x", "y", "name", "t", "tags"];

fn value(rng: &mut Rng, key: &str) -> String {
    match key {
        "y" => rng.below(4).to_string(),
        "name" => format!("'{}'", rng.pick(&["a", "ab", "b", "", "A"])),
        "t" => format!("date('2024-0{}-{}')", 1 + rng.below(3), 28 + rng.below(2)),
        "tags" => format!("[{}, {}]", rng.below(3), rng.pick(&["1", "'a'", "2.5"])),
        _ => rng
            .pick(&[
                "0",
                "1",
                "2",
                "-1",
                "1.0",
                "2.5",
                "-0.0",
                "'a'",
                "'1'",
                "true",
                "false",
                "[1]",
                "date('2024-01-01')",
                "duration({days: 2})",
                "9223372036854775807",
                "0.0 / 0.0",
                "1.0 / 0.0",
                "-1.0 / 0.0",
                "4.9e-324",
                "1.7976931348623157e308",
                "'a\\nb'",
                "'\\''",
                "'é'",
                "datetime('2024-03-31T02:30:00[Europe/Berlin]')",
                "localtime('23:59:59.999999999')",
                "time('12:00:00+01:00')",
                "duration({months: 1, days: -1, seconds: 1})",
                "[1, [2, 'x']]",
            ])
            .to_string(),
    }
}

fn graph(rng: &mut Rng) -> Vec<String> {
    let nodes = 3 + rng.below(12);
    let mut statements = Vec::new();
    for k in 0..nodes {
        let labels = rng.pick(&[":A", ":B", ":A:B", "", ":C"]);
        let mut properties = vec![format!("k: {k}")];
        for key in KEYS {
            if rng.chance(2, 3) {
                properties.push(format!("{key}: {}", value(rng, key)));
            }
        }
        statements.push(format!("INSERT ({labels} {{{}}})", properties.join(", ")));
    }
    for _ in 0..rng.below(nodes * 2 + 1) {
        let from = rng.below(nodes);
        let to = if rng.chance(1, 5) {
            from
        } else {
            rng.below(nodes)
        };
        let kind = rng.pick(&["R", "S"]);
        let weight = match rng.below(3) {
            0 => String::new(),
            _ => format!(" {{w: {}}}", value(rng, "x")),
        };
        statements.push(format!(
            "MATCH (a {{k: {from}}}), (b {{k: {to}}}) INSERT (a)-[:{kind}{weight}]->(b)"
        ));
    }
    statements
}

fn label(rng: &mut Rng) -> &'static str {
    rng.pick(&["", ":A", ":B", ":C"])
}

fn key(rng: &mut Rng) -> &'static str {
    rng.pick(&["x", "y", "name", "t", "tags", "k", "missing"])
}

fn predicate(rng: &mut Rng, variable: &str) -> String {
    let key = key(rng);
    match rng.below(9) {
        0 => format!("{variable}.{key} IS NULL"),
        1 => format!("{variable}.{key} = {}", value(rng, "x")),
        2 => format!("{variable}.{key} > {}", value(rng, "x")),
        3 => format!("{variable}.{key} IN [1, 'a', null, 2.5]"),
        4 => format!("NOT {variable}.{key} <= {}", value(rng, "y")),
        5 => format!("{variable}:A"),
        6 => format!("{variable}.{key} STARTS WITH 'a'"),
        7 => format!("({variable}.y > 1 OR {variable}.{key} IS NOT NULL)"),
        _ => format!("{variable}.k % 3 = {}", rng.below(3)),
    }
}

// ast-grep-ignore
// Two queries that must give the same multiset of rows, the first of which also runs on every setup.
fn identity(rng: &mut Rng) -> (String, String) {
    let l = label(rng);
    let k = key(rng);
    let pa = predicate(rng, "a");
    let pb = predicate(rng, "b");
    let rel = rng.pick(&["R", "S", "R|S"]);
    let n = rng.below(4);
    let m = 1 + rng.below(4);
    match rng.below(40) {
        0 => (
            format!("MATCH (a{l}) RETURN count(a.{k})"),
            format!("MATCH (a{l}) WITH collect(a.{k}) AS l RETURN size(l)"),
        ),
        1 => (
            format!("MATCH (a{l}) RETURN count(DISTINCT a.{k})"),
            format!("MATCH (a{l}) RETURN size(collect(DISTINCT a.{k}))"),
        ),
        2 => (
            format!("MATCH (a{l}) WHERE {pa} RETURN a.k"),
            format!("MATCH (a{l}) CALL (a) {{ WITH a WHERE {pa} RETURN a AS c }} RETURN c.k"),
        ),
        3 => (
            format!(
                "MATCH (a{l}) WHERE EXISTS {{ MATCH (a)-[:{rel}]->(b) WHERE {pb} }} RETURN a.k"
            ),
            format!(
                "MATCH (a{l}) WHERE COUNT {{ MATCH (a)-[:{rel}]->(b) WHERE {pb} }} > 0 RETURN a.k"
            ),
        ),
        4 => (
            format!(
                "MATCH (a{l}) OPTIONAL MATCH (a)-[:{rel}]->(b) WHERE {pb} RETURN a.k AS ak, b.k AS bk"
            ),
            format!(
                "MATCH (a{l})-[:{rel}]->(b) WHERE {pb} RETURN a.k AS ak, b.k AS bk UNION ALL \
                 MATCH (a{l}) WHERE NOT EXISTS {{ MATCH (a)-[:{rel}]->(b) WHERE {pb} }} RETURN a.k AS ak, null AS bk"
            ),
        ),
        5 | 6 => {
            let (function, direction) = match rng.below(2) {
                0 => ("min", ""),
                _ => ("max", " DESC"),
            };
            (
                format!(
                    "MATCH (a{l}) WITH {function}(a.{k}) AS m MATCH (b{l}) WHERE b.{k} IS NOT NULL \
                     WITH m, b.{k} AS v ORDER BY v{direction} LIMIT 1 \
                     RETURN m = v OR (m <> m AND v <> v) AS same"
                ),
                format!("MATCH (b{l}) WHERE b.{k} IS NOT NULL WITH b LIMIT 1 RETURN true AS same"),
            )
        }
        7 => (
            format!("MATCH (a{l}) WITH collect(a.k) AS l UNWIND l AS k RETURN k"),
            format!("MATCH (a{l}) RETURN a.k AS k"),
        ),
        8 => (
            format!("MATCH (a{l}) WHERE a.{k} IN [1, 2.5, 'a'] RETURN a.k"),
            format!("MATCH (a{l}) WHERE a.{k} = 1 OR a.{k} = 2.5 OR a.{k} = 'a' RETURN a.k"),
        ),
        9 => (
            format!(
                "MATCH (a{l}) WHERE a.t IS NOT NULL RETURN a.k, a.t + duration({{days: {n}}}) - duration({{days: {n}}}) = a.t"
            ),
            format!("MATCH (a{l}) WHERE a.t IS NOT NULL RETURN a.k, true"),
        ),
        10 => (
            format!(
                "MATCH (a{l}), (b{l}) WHERE a.t IS NOT NULL AND b.t IS NOT NULL RETURN a.k, b.k, a.t + duration.inDays(a.t, b.t) = b.t"
            ),
            format!(
                "MATCH (a{l}), (b{l}) WHERE a.t IS NOT NULL AND b.t IS NOT NULL RETURN a.k, b.k, true"
            ),
        ),
        11 => (
            format!(
                "MATCH (a{l}) RETURN a.k, COUNT {{ MATCH (a)-[:{rel}]->(b) WHERE COUNT {{ MATCH (b)-->() }} > {n} }} AS c"
            ),
            format!(
                "MATCH (a{l}) CALL (a) {{ OPTIONAL MATCH (a)-[:{rel}]->(b) WITH b \
                 WHERE COUNT {{ MATCH (b)-->() }} > {n} RETURN count(b) AS c }} RETURN a.k, c"
            ),
        ),
        12 => (
            format!("MATCH (a{l}) RETURN DISTINCT a.{k} AS v"),
            format!("MATCH (a{l}) WITH a.{k} AS v, count(*) AS c RETURN v"),
        ),
        13 => (
            format!("MATCH (a{l}) RETURN count(*) - count(a.{k}) AS c"),
            format!("MATCH (a{l}) RETURN count(CASE WHEN a.{k} IS NULL THEN 1 END) AS c"),
        ),
        14 => (
            format!("MATCH (a{l}) RETURN a.k, properties(a)['{k}'] AS v, '{k}' IN keys(a) AS has"),
            format!("MATCH (a{l}) RETURN a.k, a.{k} AS v, a.{k} IS NOT NULL AS has"),
        ),
        15 => (
            format!(
                "MATCH (a{l}) WHERE a.tags IS NOT NULL RETURN a.k, size(a.tags + [1]) AS c1, reverse(reverse(a.tags)) AS c2, a.tags[0..size(a.tags)] AS c3, head(a.tags) AS c4, last(a.tags) AS c5"
            ),
            format!(
                "MATCH (a{l}) WHERE a.tags IS NOT NULL RETURN a.k, size(a.tags) + 1 AS c1, a.tags AS c2, a.tags AS c3, a.tags[0] AS c4, a.tags[-1] AS c5"
            ),
        ),
        16 => (
            format!("MATCH (a{l}) WITH a ORDER BY a.{k}, a.k SKIP {n} LIMIT {m} RETURN a.k"),
            format!(
                "MATCH (a{l}) WITH a ORDER BY a.{k}, a.k WITH collect(a.k) AS l \
                 UNWIND l[{n}..{n} + {m}] AS k RETURN k"
            ),
        ),
        17 => (
            format!("MATCH (a{l})-[r:{rel}]->(b) RETURN a.k, count(r) AS c"),
            format!(
                "MATCH (a{l}) WHERE EXISTS {{ (a)-[:{rel}]->() }} RETURN a.k, COUNT {{ MATCH (a)-[:{rel}]->() }} AS c"
            ),
        ),
        18 => (
            format!("MATCH (a{l})-[:{rel}]-(b) RETURN a.k AS ak, b.k AS bk"),
            format!(
                "MATCH (a{l})-[:{rel}]->(b) RETURN a.k AS ak, b.k AS bk UNION ALL MATCH (a{l})<-[r:{rel}]-(b) WHERE NOT (startNode(r) = endNode(r)) RETURN a.k AS ak, b.k AS bk"
            ),
        ),
        19 => (
            format!("MATCH (a{l}) WHERE {pa} AND {pa} RETURN a.k"),
            format!("MATCH (a{l}) WHERE {pa} RETURN a.k"),
        ),
        20 => (
            format!("MATCH (a{l}) RETURN a.k, a.{k} = a.{k} AS same"),
            format!(
                "MATCH (a{l}) RETURN a.k, CASE WHEN a.{k} IS NULL THEN null ELSE a.{k} = a.{k} END AS same"
            ),
        ),
        21 => (
            format!("MATCH (a{l}) UNWIND coalesce(a.tags, []) AS t RETURN a.k, t"),
            format!(
                "MATCH (a{l}) WHERE size(coalesce(a.tags, [])) > 0 UNWIND range(0, size(a.tags) - 1) AS i RETURN a.k, a.tags[i]"
            ),
        ),
        22 => (
            format!("MATCH (a{l}) OPTIONAL MATCH (a)-[:{rel}]->(b) RETURN a.k, count(b) AS c"),
            format!("MATCH (a{l}) RETURN a.k, COUNT {{ MATCH (a)-[:{rel}]->(b) }} AS c"),
        ),
        24 => (
            format!(
                "MATCH (a{l}) WITH a.{k} AS g WHERE g IS NOT NULL RETURN count(DISTINCT g) AS c"
            ),
            format!(
                "MATCH (a{l}) WITH a.{k} AS g, count(*) AS n WHERE g IS NOT NULL RETURN count(*) AS c"
            ),
        ),
        25 => (
            format!("MATCH (a{l}) WITH a.{k} AS g, count(*) AS n RETURN sum(n) AS c"),
            format!("MATCH (a{l}) RETURN count(*) AS c"),
        ),
        26 => (
            format!("MATCH (a{l}) CALL test.items(a.tags) YIELD item RETURN a.k, item"),
            format!("MATCH (a{l}) UNWIND coalesce(a.tags, []) AS item RETURN a.k, item"),
        ),
        27 => (
            format!(
                "MATCH (a{l}) RETURN a.k ORDER BY a.k SKIP {} LIMIT {n}",
                1_000_000 + n
            ),
            format!("MATCH (a{l}) WHERE false RETURN a.k"),
        ),
        28 => {
            let (from, to) = (rng.below(9) as i64 - 4, rng.below(9) as i64 - 4);
            let step = *rng.pick(&[-3i64, -2, -1, 1, 2, 3]);
            let size = if (step > 0 && from > to) || (step < 0 && from < to) {
                0
            } else {
                (to - from) / step + 1
            };
            (
                format!(
                    "RETURN size(range({from}, {to}, {step})) AS n, range({from}, {to}, {step})[-1] = {} AS last",
                    if size == 0 {
                        "null".to_owned()
                    } else {
                        (from + (size - 1) * step).to_string()
                    }
                ),
                format!(
                    "RETURN {size} AS n, {} AS last",
                    if size == 0 { "null" } else { "true" }
                ),
            )
        }
        29 => (
            format!(
                "MATCH (a{l}) WHERE a.name IS NOT NULL RETURN a.k, substring(a.name, 0, size(a.name)) AS s, substring(a.name, 0, 1) + substring(a.name, 1) AS t"
            ),
            format!("MATCH (a{l}) WHERE a.name IS NOT NULL RETURN a.k, a.name AS s, a.name AS t"),
        ),
        30 => (
            format!("MATCH (a{l}) RETURN a.k, coalesce(a.{k}, a.k) AS v"),
            format!(
                "MATCH (a{l}) RETURN a.k, CASE WHEN a.{k} IS NULL THEN a.k ELSE a.{k} END AS v"
            ),
        ),
        31 => (
            format!(
                "MATCH (a{l}) OPTIONAL MATCH (a)-[:{rel}]->(b) OPTIONAL MATCH (b)-[:S]->(c) WHERE {pb} RETURN count(*) AS n, count(c) AS m"
            ),
            format!(
                "MATCH (a{l}) CALL (a) {{ OPTIONAL MATCH (a)-[:{rel}]->(b) OPTIONAL MATCH (b)-[:S]->(c) WHERE {pb} RETURN count(*) AS n, count(c) AS m }} RETURN sum(n) AS n, sum(m) AS m"
            ),
        ),
        32 => (
            format!("MATCH (a{l}) WITH a AS z, a.k AS k WITH z, k WHERE z.k = k RETURN k"),
            format!("MATCH (a{l}) RETURN a.k AS k"),
        ),
        33 => (
            format!(
                "MATCH (a{l}) WHERE a.t IS NOT NULL RETURN a.k, a.t.year * 10000 + a.t.month * 100 + a.t.day AS d"
            ),
            format!(
                "MATCH (a{l}) WHERE a.t IS NOT NULL RETURN a.k, toInteger(replace(toString(a.t), '-', '')) AS d"
            ),
        ),
        34 => (
            format!(
                "MATCH (a{l}), (b{l}) WHERE a.t IS NOT NULL AND b.t IS NOT NULL RETURN a.k, b.k, a.t + duration.between(a.t, b.t) = b.t AS same"
            ),
            format!(
                "MATCH (a{l}), (b{l}) WHERE a.t IS NOT NULL AND b.t IS NOT NULL RETURN a.k, b.k, true AS same"
            ),
        ),
        35 => (
            format!(
                "MATCH (a{l}) RETURN a.k, {{key: a.k, value: a.{k}}}.value AS v, {{key: a.{k}}}['key'] AS w"
            ),
            format!("MATCH (a{l}) RETURN a.k, a.{k} AS v, a.{k} AS w"),
        ),
        36 => (
            format!(
                "MATCH (a{l}) RETURN a.k, all(x IN coalesce(a.tags, [a.{k}]) WHERE x > 1) AS v, none(x IN coalesce(a.tags, [a.{k}]) WHERE x = 1) AS w"
            ),
            format!(
                "MATCH (a{l}) RETURN a.k, NOT any(x IN coalesce(a.tags, [a.{k}]) WHERE NOT x > 1) AS v, NOT any(x IN coalesce(a.tags, [a.{k}]) WHERE x = 1) AS w"
            ),
        ),
        37 => (
            format!("MATCH (a{l}) RETURN a.k, size([(a)-[:{rel}]->(b) | b.k]) AS c"),
            format!("MATCH (a{l}) RETURN a.k, COUNT {{ MATCH (a)-[:{rel}]->(b) }} AS c"),
        ),
        38 => (
            format!(
                "MATCH (a{l}) WHERE a.y IS NOT NULL WITH collect(a.y) AS l RETURN reduce(s = 0, x IN l | s + x) AS s"
            ),
            format!("MATCH (a{l}) WHERE a.y IS NOT NULL RETURN sum(a.y) AS s"),
        ),
        _ => (
            format!("MATCH (a{l}) WITH a.y AS g, collect(a.k) AS ks RETURN g, size(ks) AS n"),
            format!("MATCH (a{l}) RETURN a.y AS g, count(*) AS n"),
        ),
    }
}

fn write(rng: &mut Rng, round: usize) -> String {
    let l = label(rng);
    let k = *rng.pick(&["x", "y", "name", "t", "tags", "missing"]);
    let pa = predicate(rng, "a");
    let v = value(rng, k);
    let fresh = 10i64.pow(7 + round as u32);
    match rng.below(12) {
        0 => format!("MATCH (a{l}) WHERE {pa} SET a.{k} = {v} RETURN count(*)"),
        1 => format!("MATCH (a{l}) WHERE {pa} REMOVE a.{k}"),
        2 => format!("MATCH (a{l}) WHERE {pa} SET a:D REMOVE a:A"),
        3 => format!(
            "MATCH (a{l}), (b) WHERE {pa} AND b.k = a.k % 3 MERGE (a)-[r:R]->(b) RETURN count(r)"
        ),
        4 => format!("MATCH (a{l}) WHERE {pa} DETACH DELETE a"),
        5 => format!(
            "MATCH (a{l}) WHERE {pa} CREATE (a)-[:S {{w: {v}}}]->(:C {{k: {fresh} + a.k, {k}: {v}}})"
        ),
        6 => format!("MATCH (a{l}) WHERE {pa} SET a += {{y: a.k % 2, name: null}}"),
        7 => format!(
            "MATCH (a{l}), (b{l}) WHERE {pa} AND a.k + 1 = b.k SET a = properties(b), a.k = b.k - 1"
        ),
        8 => format!("MATCH (a{l})-[r]->(b) WHERE {pa} DELETE r"),
        9 => format!(
            "MERGE (a:A {{k: {}}}) ON CREATE SET a.x = {v} ON MATCH SET a.y = coalesce(a.y, 0) + 1",
            fresh - 1
        ),
        10 => format!(
            "MATCH (a{l}) WITH a ORDER BY a.k LIMIT {} SET a.t = date('2024-02-29') + duration({{months: a.k}})",
            rng.below(4)
        ),
        _ => format!(
            "UNWIND range(1, {}) AS i MATCH (a{l} {{k: i}}) SET a.y = coalesce(a.y, 0) + i",
            rng.below(5)
        ),
    }
}

fn listing(db: &Database) -> String {
    [
        answer(db, "MATCH (n) RETURN n.k, labels(n), properties(n)"),
        answer(
            db,
            "MATCH (a)-[r]->(b) RETURN a.k, type(r), properties(r), b.k",
        ),
    ]
    .join("\n--\n")
}

fn canonical(value: &Value) -> String {
    match value {
        Value::Float(float) if float.is_nan() => "NaN".to_owned(),
        Value::Float(float) => format!("Float({float:?})"),
        Value::List(items) => {
            let mut items: Vec<String> = items.iter().map(canonical).collect();
            items.sort();
            format!("[{}]", items.join(", "))
        }
        other => format!("{other:?}"),
    }
}

fn outcome(result: Result<QueryResult, Error>) -> String {
    match result {
        Ok(result) => {
            let mut rows: Vec<String> = result
                .rows()
                .iter()
                .map(|row| row.iter().map(canonical).collect::<Vec<_>>().join(" | "))
                .collect();
            rows.sort();
            rows.join("\n")
        }
        Err(error) => format!("error {:?}", error.kind()),
    }
}

fn answer(db: &Database, query: &str) -> String {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        outcome(db.execute(query, &Parameters::new()))
    }))
    .unwrap_or_else(|_| "panic".to_owned())
}

fn with_items(db: Database) -> Database {
    db.register_procedure(
        Procedure::new("test.items", |args| match args.first() {
            Some(Value::List(items)) => Ok(items
                .iter()
                .map(|item| vec![item.clone()])
                .collect::<ProcedureOutput>()),
            _ => Ok(ProcedureOutput::new()),
        })
        .parameter("items", ValueType::List)
        .output("item"),
    )
    .unwrap();
    db
}

fn build(options: OpenOptions, statements: &[String]) -> Database {
    let db = with_items(options.in_memory().unwrap());
    for statement in statements {
        db.execute(statement, &Parameters::new())
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    db
}

fn check(seed: u64) -> usize {
    let mut rng = Rng::new(seed);
    let statements = graph(&mut rng);
    let serial = build(OpenOptions::new().threads(1), &statements);
    let parallel = build(
        OpenOptions::new().threads(4).parallel_threshold(2),
        &statements,
    );
    let indexed = build(OpenOptions::new().threads(1), &statements);
    for label in ["A", "B"] {
        for key in KEYS {
            indexed
                .create_property_index(&format!("{label}_{key}"), IndexTarget::Label(label), key)
                .unwrap();
        }
    }
    let mut dump = Vec::new();
    serial.export(&mut dump).unwrap();
    let imported = with_items(OpenOptions::new().threads(1).in_memory().unwrap());
    imported.import(dump.as_slice()).unwrap();
    let mut agreed = 0;
    for _ in 0..40 {
        let (first, second) = identity(&mut rng);
        let expected = answer(&serial, &first);
        let context = format!("seed {seed}\n{statements:#?}");
        for (name, db) in [
            ("four threads", &parallel),
            ("indexed", &indexed),
            ("imported", &imported),
        ] {
            assert_eq!(answer(db, &first), expected, "{first} on {name}, {context}");
        }
        let rewritten = answer(&serial, &second);
        assert_eq!(
            rewritten, expected,
            "{second}\nmust answer as\n{first}\n{context}"
        );
        agreed += usize::from(!expected.starts_with("error"));
    }
    let setups = [&serial, &parallel, &indexed, &imported];
    let mut done = Vec::new();
    for round in 0..8 {
        let text = write(&mut rng, round);
        let expected = answer(&serial, &text);
        for db in &setups[1..] {
            assert_eq!(
                answer(db, &text),
                expected,
                "{text} after {done:#?}, seed {seed}\n{statements:#?}"
            );
        }
        done.push(text);
        let graph = listing(&serial);
        for db in &setups[1..] {
            assert_eq!(
                listing(db),
                graph,
                "after {done:#?}, seed {seed}\n{statements:#?}"
            );
        }
    }
    let mut dump = Vec::new();
    serial.export(&mut dump).unwrap();
    let again = with_items(OpenOptions::new().in_memory().unwrap());
    again.import(dump.as_slice()).unwrap();
    assert_eq!(
        listing(&again),
        listing(&serial),
        "imported after {done:#?}, seed {seed}"
    );
    again.check().unwrap();
    serial.check().unwrap();
    for _ in 0..10 {
        let (first, second) = identity(&mut rng);
        let expected = answer(&serial, &first);
        for db in [&parallel, &indexed, &imported, &again] {
            assert_eq!(
                answer(db, &first),
                expected,
                "{first} after {done:#?}, seed {seed}"
            );
        }
        assert_eq!(
            answer(&serial, &second),
            expected,
            "{second}\nmust answer as\n{first}\nafter {done:#?}, seed {seed}"
        );
    }
    agreed
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn pairs_of_queries_that_mean_the_same_give_the_same_rows_on_every_setup() {
    let base = seed();
    let fresh = (0..cases(24)).map(|offset| base.wrapping_add(offset));
    let mut agreed = 0;
    for seed in
        regression_seeds("pairs_of_queries_that_mean_the_same_give_the_same_rows_on_every_setup")
            .into_iter()
            .chain(fresh)
    {
        agreed += check(seed);
    }
    assert!(agreed > 0);
}
