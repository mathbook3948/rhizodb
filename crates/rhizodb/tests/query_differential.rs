//! Random reading and writing GQL over random small graphs with mixed property types, nulls,
//! lists, temporals, self-loops, and parallel relationships, run on several setups of the same
//! data that must give the same answer: in memory and on a file, with and without property
//! indexes, on one thread and on four, before and after a compaction and a reopen, and inside the
//! writing transaction and after its commit. Each answer is also checked against itself: a
//! predicate splits the rows into true, false, and null, and a skipped and limited ordered query
//! is a slice of the whole ordered query, and reading the rows one at a time gives the same
//! answer, inside the writing transaction too.

mod support;

use rhizodb::Database;
use rhizodb::Error;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::QueryResult;
use rhizodb::Value;
use support::Rng;
use support::cases;
use support::regression_seeds;
use support::seed;

const FAST_GRAPHS: u64 = 64;

// The graphs stop at twenty times the fast count, which keeps the nightly run within its limit beside the other deep tests.
const MOST_GRAPHS: u64 = FAST_GRAPHS * 20;
const READS_PER_GRAPH: usize = 30;
const SELF_CHECKS_PER_GRAPH: usize = 12;
const WRITES_PER_GRAPH: usize = 6;
const READS_PER_WRITE: usize = 3;
const READS_AFTER_REOPEN: usize = 12;
const INDEXED_LABELS: [&str; 2] = ["A", "B"];
const INDEXED_KEYS: [&str; 5] = ["x", "y", "name", "k", "t"];

fn literal(rng: &mut Rng) -> String {
    match rng.below(18) {
        0 | 1 => "null".into(),
        2 => format!("{}.5", rng.below(4)),
        3 => format!("'{}'", rng.pick(&["a", "ab", "b", "ba", ""])),
        4 => format!("[{}, {}]", rng.below(3), rng.pick(&["null", "1", "'a'"])),
        5 => format!("date('2024-01-0{}')", 1 + rng.below(4)),
        6 => rng.pick(&["true", "false"]).to_string(),
        7 => format!("-{}", rng.below(3)),
        8 => format!("{}.0", rng.below(4)),
        9 => rng
            .pick(&[
                "-0.0",
                "0.0",
                "9007199254740993",
                "9007199254740992.0",
                "9223372036854775807",
                "-9223372036854775808",
            ])
            .to_string(),
        10 => format!("[{}.0, {}]", rng.below(3), rng.below(3)),
        11 => format!("localdatetime('2024-01-0{}T00:00:00')", 1 + rng.below(4)),
        12 => format!("'{}'", rng.pick(&["A", "a ", "ä", "1"])),
        13 => format!("{}", rng.below(5) as f64 / 2.0),
        _ => rng.below(5).to_string(),
    }
}

fn graph(rng: &mut Rng) -> Vec<String> {
    let nodes = 4 + rng.below(14);
    let mut statements = Vec::new();
    for k in 0..nodes {
        let labels = rng.pick(&[":A", ":B", ":A:B", "", ":C"]);
        let mut properties = vec![
            format!("k: {k}"),
            format!("f: {}", rng.below(100_000) as f64 / 997.0),
        ];
        for key in ["x", "y", "name", "t", "tags"] {
            if rng.chance(3, 4) {
                let value = match key {
                    "name" => format!("'{}'", rng.pick(&["a", "ab", "b", "ba", "abc"])),
                    "t" => format!("date('2024-01-0{}')", 1 + rng.below(4)),
                    "tags" => format!("[{}, {}]", rng.below(3), rng.below(3)),
                    "y" => rng.below(4).to_string(),
                    _ => literal(rng),
                };
                if !value.contains("null") {
                    properties.push(format!("{key}: {value}"));
                }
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
        let weight = if rng.chance(1, 4) {
            String::new()
        } else {
            format!(" {{w: {}}}", rng.below(4))
        };
        let copies = if rng.chance(1, 5) { 2 } else { 1 };
        for _ in 0..copies {
            statements.push(format!(
                "MATCH (a {{k: {from}}}), (b {{k: {to}}}) INSERT (a)-[:{kind}{weight}]->(b)"
            ));
        }
    }
    statements
}

fn label(rng: &mut Rng) -> &'static str {
    rng.pick(&["", ":A", ":B", ":A|B", ":!C", ":C"])
}

fn predicate(rng: &mut Rng, variable: &str) -> String {
    let key = rng.pick(&["x", "y", "name", "t", "tags", "k"]);
    let property = format!("{variable}.{key}");
    match rng.below(14) {
        0 => format!("{property} IS NULL"),
        1 => format!("{property} IS NOT NULL"),
        2 => format!("{property} = {}", literal(rng)),
        3 => format!("{property} < {}", literal(rng)),
        4 => format!("{property} >= {}", literal(rng)),
        5 => format!("{property} <> {}", literal(rng)),
        6 => format!("{property} IN [{}, {}]", literal(rng), literal(rng)),
        7 => format!(
            "{variable}.name STARTS WITH '{}'",
            rng.pick(&["a", "b", ""])
        ),
        8 => format!(
            "NOT ({} OR {})",
            predicate(rng, variable),
            predicate(rng, variable)
        ),
        9 => format!(
            "({} AND {})",
            predicate(rng, variable),
            predicate(rng, variable)
        ),
        10 => format!(
            "({} XOR {})",
            predicate(rng, variable),
            predicate(rng, variable)
        ),
        11 => format!(
            "{property} > {} AND {property} <= {}",
            literal(rng),
            literal(rng)
        ),
        12 => format!("{property} = {variable}.{}", rng.pick(&["x", "y", "k"])),
        _ => format!(
            "{property} IN {}",
            rng.pick(&["[]", "[null]", "[1, 1.0, '1']", "[0.0, -0.0]"])
        ),
    }
}

fn expression(rng: &mut Rng, variables: &[&str]) -> String {
    let variable = *rng.pick(variables);
    match rng.below(6) {
        0 => format!("{variable}.k"),
        1 => format!("{variable}.x"),
        2 => format!("{variable}.y"),
        3 => format!("{variable}.name"),
        4 => format!("{variable}.t"),
        _ => format!("coalesce({variable}.x, {variable}.y, -1)"),
    }
}

fn aggregate(rng: &mut Rng, variables: &[&str]) -> String {
    let argument = expression(rng, variables);
    let variable = *rng.pick(variables);
    match rng.below(12) {
        0 => "count(*)".into(),
        1 => format!("count({argument})"),
        2 => format!("count(DISTINCT {argument})"),
        3 => format!("collect(DISTINCT {argument})"),
        4 => format!("min({argument})"),
        5 => format!("max({argument})"),
        6 => format!("sum({variable}.f)"),
        7 => format!("avg({variable}.f)"),
        8 => format!("stdev({variable}.f)"),
        9 => format!("stdevp({variable}.f)"),
        10 => format!("percentileCont({variable}.f, 0.5)"),
        _ => format!("collect({argument})"),
    }
}

fn special_read(rng: &mut Rng) -> String {
    let start = label(rng);
    let on_a = predicate(rng, "a");
    let on_b = predicate(rng, "b");
    match rng.below(12) {
        0 => format!(
            "MATCH (a{start}) WHERE EXISTS {{ MATCH (a)-[:R]->(b) WHERE {on_b} }} RETURN a.k"
        ),
        1 => format!(
            "MATCH (a{start}) CALL (a) {{ MATCH (a)-[r]-(b) RETURN count(r) AS c, collect(DISTINCT b.k) AS ks }} RETURN a.k, c, ks"
        ),
        2 => format!(
            "MATCH (a{start}) RETURN a.k, [x IN coalesce(a.tags, []) WHERE x > {} | x * 2] AS l, CASE WHEN {on_a} THEN 1 WHEN a.x IS NULL THEN 2 ELSE 3 END AS c",
            rng.below(3)
        ),
        3 => format!(
            "MATCH p = (a{start})-[:R|S*1..3]->(b) WHERE {on_a} RETURN a.k, b.k, length(p) AS n, [e IN relationships(p) | e.w] AS ws"
        ),
        4 => format!(
            "MATCH (a{start}) WHERE {on_a} RETURN a.k AS k UNION MATCH (b) WHERE {on_b} RETURN b.k AS k"
        ),
        5 => format!(
            "MATCH (a{start}) WHERE {on_a} RETURN a.k AS k UNION ALL MATCH (b)-[]->(b) RETURN b.k AS k"
        ),
        6 => {
            format!("MATCH (a{start}) RETURN a.y AS y, count(*) AS c NEXT FILTER c > 1 RETURN y, c")
        }
        7 => format!("MATCH (a{start})-[r]->(a) RETURN a.k, count(r)"),
        8 => {
            format!("MATCH (a{start})-[r1]->(b)<-[r2]-(a) WHERE r1 <> r2 RETURN a.k, b.k, count(*)")
        }
        9 => format!(
            "MATCH (a{start}) OPTIONAL MATCH (a)-[:R]->(b) WHERE {on_b} WITH a, collect(b.k) AS ks RETURN a.k, size(ks) AS n ORDER BY n DESC, a.k LIMIT 5"
        ),
        10 => format!(
            "UNWIND [1, null, 2, 1.0, 'a', [1], date('2024-01-01')] AS v MATCH (a{start}) WHERE a.x = v RETURN v, count(a)"
        ),
        _ => format!(
            "MATCH (a{start}) WITH a ORDER BY a.x DESC, a.k LIMIT 4 MATCH (a)-[]-(b) RETURN a.k, count(DISTINCT b)"
        ),
    }
}

fn pattern(rng: &mut Rng, query: &mut String, variables: &mut Vec<&'static str>) {
    match rng.below(5) {
        0 if rng.chance(1, 2) => query.push_str(&format!(
            "MATCH (a{} {{{}: {}}})",
            label(rng),
            rng.pick(&["x", "y", "k", "name", "t"]),
            literal(rng)
        )),
        0 => query.push_str(&format!("MATCH (a{})", label(rng))),
        1 => {
            query.push_str(&format!(
                "MATCH (a{})-[r:{}]->(b{})",
                label(rng),
                rng.pick(&["R", "S", "R|S"]),
                label(rng)
            ));
            variables.push("b");
        }
        2 => {
            query.push_str(&format!(
                "MATCH (a{})-[:{}*{}..{}]-(b)",
                label(rng),
                rng.pick(&["R", "S", "R|S"]),
                rng.below(2),
                1 + rng.below(3)
            ));
            variables.push("b");
        }
        3 => {
            query.push_str(&format!(
                "MATCH (a{}), (b{}) WHERE a.{} = b.{}",
                label(rng),
                label(rng),
                rng.pick(&["x", "y", "k", "name"]),
                rng.pick(&["x", "y", "k", "name"])
            ));
            variables.push("b");
        }
        _ => {
            query.push_str(&format!(
                "MATCH (a{})<-[r]-(b) WHERE r.w {}",
                label(rng),
                rng.pick(&["IS NULL", "IS NOT NULL", "> 1", "= 0"])
            ));
            variables.push("b");
        }
    }
}

fn read(rng: &mut Rng) -> String {
    if rng.chance(1, 3) {
        return special_read(rng);
    }
    let mut query = String::new();
    let mut variables = vec!["a"];
    pattern(rng, &mut query, &mut variables);
    if rng.chance(1, 2) {
        let variable = *rng.pick(&variables);
        let keyword = if query.contains(" WHERE ") {
            "AND"
        } else {
            "WHERE"
        };
        query.push_str(&format!(" {keyword} {}", predicate(rng, variable)));
    }
    if rng.chance(1, 3) {
        query.push_str(&format!(
            " OPTIONAL MATCH (a)-[:{}]->(c{})",
            rng.pick(&["R", "S"]),
            label(rng)
        ));
        if rng.chance(1, 2) {
            query.push_str(&format!(" WHERE {}", predicate(rng, "c")));
        }
        variables.push("c");
    }
    if rng.chance(1, 4) {
        query.push_str(&format!(
            " UNWIND {} AS u",
            rng.pick(&["[1, 2, null]", "a.tags", "[]", "coalesce(a.tags, [0])"])
        ));
    }
    if rng.chance(1, 3) {
        let group = expression(rng, &variables);
        query.push_str(&format!(
            " WITH {group} AS g, {} AS m",
            aggregate(rng, &variables)
        ));
        if rng.chance(1, 2) {
            query.push_str(&format!(
                " WHERE m IS NOT NULL OR g {}",
                rng.pick(&["IS NULL", "> 1", "= 'a'"])
            ));
        }
        query.push_str(" RETURN g, m");
        if rng.chance(1, 2) {
            query.push_str(&format!(
                " ORDER BY g, m SKIP {} LIMIT {}",
                rng.below(2),
                1 + rng.below(4)
            ));
        }
        return query;
    }
    let mut columns = Vec::new();
    for column in 0..1 + rng.below(2) {
        columns.push((format!("p{column}"), expression(rng, &variables)));
    }
    if rng.chance(1, 2) {
        columns.push(("q".to_owned(), aggregate(rng, &variables)));
    }
    let distinct = if rng.chance(1, 5) { "DISTINCT " } else { "" };
    let projected: Vec<String> = columns
        .iter()
        .map(|(name, value)| format!("{value} AS {name}"))
        .collect();
    query.push_str(&format!(" RETURN {distinct}{}", projected.join(", ")));
    if rng.chance(1, 2) {
        let keys: Vec<String> = columns
            .iter()
            .map(|(name, _)| format!("{name}{}", rng.pick(&["", " DESC", " ASC"])))
            .collect();
        query.push_str(&format!(" ORDER BY {}", keys.join(", ")));
        if rng.chance(1, 2) {
            query.push_str(&format!(" SKIP {} LIMIT {}", rng.below(3), rng.below(5)));
        }
    }
    query
}

fn write(rng: &mut Rng) -> String {
    let start = label(rng);
    match rng.below(10) {
        0 => format!(
            "MATCH (a{start}) WHERE {} SET a.x = {}",
            predicate(rng, "a"),
            literal(rng)
        ),
        1 => format!(
            "MATCH (a{start}) WHERE {} DETACH DELETE a",
            predicate(rng, "a")
        ),
        2 => format!(
            "MATCH (a{start})-[r]->(b) WHERE {} DELETE r",
            predicate(rng, "b")
        ),
        3 => format!(
            "INSERT (:{} {{k: 100, x: {}, y: 1}})",
            rng.pick(&["A", "B"]),
            literal(rng)
        ),
        4 => format!(
            "MATCH (a{start}) WHERE {} SET a.y = null, a.name = 'ab'",
            predicate(rng, "a")
        ),
        5 => format!(
            "MATCH (a{start}), (b{}) WHERE a.k < 3 AND b.k < 3 INSERT (a)-[:R {{w: 1}}]->(b)",
            label(rng)
        ),
        6 => format!("MATCH (a{start}) WHERE {} SET a:B", predicate(rng, "a")),
        7 => format!("MATCH (a{start}) WHERE {} REMOVE a:A", predicate(rng, "a")),
        8 => format!("MATCH (a{start}) WHERE {} REMOVE a.x", predicate(rng, "a")),
        _ => format!(
            "MATCH (a{start}) WHERE {} SET a.x = a.y, a.y = a.x",
            predicate(rng, "a")
        ),
    }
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

fn sort_key(value: &Value) -> String {
    match value {
        Value::Integer(integer) => format!("Float({:?})", *integer as f64),
        other => canonical(other),
    }
}

// A sum, average, or standard deviation of floats rounds differently in another row order, which an index or a split across threads may give, so a query that takes one compares each finite float it returns within a tolerance far below the step between the values the graph holds, and everything else exactly.
#[derive(Debug)]
struct Answer {
    text: String,
    floats: Vec<f64>,
}

impl PartialEq for Answer {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
            && self.floats.len() == other.floats.len()
            && self.floats.iter().zip(&other.floats).all(|(left, right)| {
                (left - right).abs() <= 1e-9 * (1.0 + left.abs().max(right.abs()))
            })
    }
}

fn order_dependent(query: &str) -> bool {
    ["sum(", "avg(", "stdev(", "stdevp("]
        .iter()
        .any(|aggregate| query.contains(aggregate))
}

// An unordered answer is a multiset of rows. An ordered one is a sequence, compared by the keys an ORDER BY sees, since an integer and a float that compare equal tie and may come in either order.
fn outcome(result: Result<Vec<Vec<Value>>, Error>, query: &str) -> Answer {
    let ordered = query.contains(" ORDER BY ");
    let tolerant = order_dependent(query);
    match result {
        Ok(result) => {
            let cell = if ordered { sort_key } else { canonical };
            let mut rows: Vec<(String, Vec<f64>)> = result
                .iter()
                .map(|row| {
                    let mut floats = Vec::new();
                    let text = row
                        .iter()
                        .map(|value| match value {
                            Value::Float(float) if tolerant && float.is_finite() => {
                                floats.push(*float);
                                "Float(~)".to_owned()
                            }
                            other => cell(other),
                        })
                        .collect::<Vec<_>>()
                        .join(" | ");
                    (text, floats)
                })
                .collect();
            if !ordered {
                rows.sort_by(|left, right| {
                    left.0.cmp(&right.0).then_with(|| {
                        left.1
                            .iter()
                            .zip(&right.1)
                            .map(|(a, b)| a.total_cmp(b))
                            .find(|order| order.is_ne())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                });
            }
            Answer {
                text: rows
                    .iter()
                    .map(|(text, _)| text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                floats: rows.into_iter().flat_map(|(_, floats)| floats).collect(),
            }
        }
        Err(error) => Answer {
            text: format!("error {:?}", error.kind()),
            floats: Vec::new(),
        },
    }
}

fn answer(db: &Database, query: &str) -> Answer {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        outcome(
            db.execute(query, &Parameters::new())
                .map(QueryResult::into_rows),
            query,
        )
    }))
    .unwrap_or_else(|_| Answer {
        text: "panic".to_owned(),
        floats: Vec::new(),
    })
}

struct Setup {
    name: &'static str,
    db: Database,
}

fn parallel() -> OpenOptions {
    OpenOptions::new().threads(4).parallel_threshold(2)
}

fn indexed(db: &Database) {
    for label in INDEXED_LABELS {
        for key in INDEXED_KEYS {
            db.create_property_index(&format!("{label}_{key}"), IndexTarget::Label(label), key)
                .unwrap();
        }
    }
}

fn setups(directory: &std::path::Path, statements: &[String]) -> Vec<Setup> {
    let file = directory.join("plain.rhizodb");
    let compacted = directory.join("compacted.rhizodb");
    let mut setups = vec![
        Setup {
            name: "in memory",
            db: OpenOptions::new().in_memory().unwrap(),
        },
        Setup {
            name: "in memory with indexes",
            db: OpenOptions::new().in_memory().unwrap(),
        },
        Setup {
            name: "on four threads",
            db: parallel().in_memory().unwrap(),
        },
        Setup {
            name: "on a file",
            db: OpenOptions::new().open(&file).unwrap(),
        },
        Setup {
            name: "compacted and reopened, with indexes, on four threads",
            db: parallel().open(&compacted).unwrap(),
        },
    ];
    indexed(&setups[1].db);
    indexed(&setups[4].db);
    for setup in &setups {
        for statement in statements {
            setup.db.execute(statement, &Parameters::new()).unwrap();
        }
    }
    let last = setups.pop().unwrap();
    last.db.compact().unwrap();
    drop(last);
    setups.push(Setup {
        name: "compacted and reopened, with indexes, on four threads",
        db: parallel().open(&compacted).unwrap(),
    });
    setups
}

fn reopened(directory: &std::path::Path, mut setups: Vec<Setup>) -> Vec<Setup> {
    let compacted = setups.pop().unwrap();
    compacted.db.compact().unwrap();
    drop(compacted);
    drop(setups.pop());
    setups.push(Setup {
        name: "on a reopened file",
        db: OpenOptions::new()
            .open(directory.join("plain.rhizodb"))
            .unwrap(),
    });
    setups.push(Setup {
        name: "compacted again and reopened",
        db: parallel()
            .open(directory.join("compacted.rhizodb"))
            .unwrap(),
    });
    setups
}

fn one_at_a_time(db: &Database, query: &str) -> Answer {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let tx = db.begin_read().unwrap();
        let rows = tx
            .prepare(query, &Parameters::new())
            .and_then(|mut statement| statement.rows().collect());
        let from_database = db
            .prepare(query, &Parameters::new())
            .and_then(|mut statement| statement.rows().collect());
        let answer = outcome(rows, query);
        assert_eq!(
            outcome(from_database, query),
            answer,
            "{query}\nread one row at a time from the database differs from a read transaction"
        );
        answer
    }))
    .unwrap_or_else(|_| Answer {
        text: "panic".to_owned(),
        floats: Vec::new(),
    })
}

fn same_everywhere(setups: &[Setup], query: &str, context: &str) {
    let reference = answer(&setups[0].db, query);
    assert_ne!(reference.text, "panic", "{context}\n{query} panicked");
    assert_eq!(
        one_at_a_time(&setups[0].db, query),
        reference,
        "{context}\n{query}\nread one row at a time differs from {}",
        setups[0].name
    );
    for setup in &setups[1..] {
        let got = answer(&setup.db, query);
        assert_eq!(
            got, reference,
            "{context}\n{query}\n{} differs from {}",
            setup.name, setups[0].name
        );
    }
}

fn count(db: &Database, query: &str) -> Option<i64> {
    match db.execute(query, &Parameters::new()).ok()?.rows()[0][0] {
        Value::Integer(count) => Some(count),
        _ => None,
    }
}

fn partitions_and_slices(db: &Database, rng: &mut Rng, context: &str) {
    let start = label(rng);
    let test = predicate(rng, "a");
    let counted = |filter: String| count(db, &format!("MATCH (a{start}) {filter} RETURN count(*)"));
    let total = counted(String::new());
    let truths = counted(format!("WHERE {test}"));
    let falsehoods = counted(format!("WHERE NOT ({test})"));
    let unknowns = counted(format!("WHERE ({test}) IS NULL"));
    if let (Some(total), Some(truths), Some(falsehoods), Some(unknowns)) =
        (total, truths, falsehoods, unknowns)
    {
        assert_eq!(
            truths + falsehoods + unknowns,
            total,
            "{context}\nMATCH (a{start}) WHERE {test}"
        );
        let projected = db
            .execute(
                &format!("MATCH (a{start}) RETURN ({test}) AS v"),
                &Parameters::new(),
            )
            .unwrap();
        let mut tallies = (0, 0, 0);
        for row in projected.rows() {
            match &row[0] {
                Value::Boolean(true) => tallies.0 += 1,
                Value::Boolean(false) => tallies.1 += 1,
                Value::Null => tallies.2 += 1,
                other => panic!("{context}\n{test} gave {other:?}"),
            }
        }
        assert_eq!(
            tallies,
            (truths, falsehoods, unknowns),
            "{context}\nMATCH (a{start}) WHERE {test}"
        );
    }
    let key = expression(rng, &["a"]);
    let ordered = format!("MATCH (a{start}) RETURN {key} AS v, a.k AS k ORDER BY v, k");
    let (skip, limit) = (rng.below(4) as usize, rng.below(5) as usize);
    let sliced = format!("{ordered} SKIP {skip} LIMIT {limit}");
    if let (Ok(whole), Ok(part)) = (
        db.execute(&ordered, &Parameters::new()),
        db.execute(&sliced, &Parameters::new()),
    ) {
        let want: Vec<String> = whole
            .rows()
            .iter()
            .skip(skip)
            .take(limit)
            .map(|row| format!("{row:?}"))
            .collect();
        let got: Vec<String> = part.rows().iter().map(|row| format!("{row:?}")).collect();
        assert_eq!(got, want, "{context}\n{sliced}");
    }
}

fn writes_then_reads(setups: &[Setup], rng: &mut Rng, context: &str) {
    let write = write(rng);
    let reads: Vec<String> = (0..READS_PER_WRITE).map(|_| read(rng)).collect();
    let mut seen = Vec::new();
    for setup in setups {
        let mut transaction = setup.db.begin_write().unwrap();
        let written = transaction
            .execute(&write, &Parameters::new())
            .map(drop)
            .map_err(|error| error.kind());
        let inside: Vec<Answer> = reads
            .iter()
            .map(|query| {
                let streamed = outcome(
                    transaction
                        .prepare(query, &Parameters::new())
                        .and_then(|mut statement| statement.rows().collect()),
                    query,
                );
                let executed = outcome(
                    transaction
                        .execute(query, &Parameters::new())
                        .map(QueryResult::into_rows),
                    query,
                );
                assert_eq!(
                    streamed, executed,
                    "{context}\n{write}\n{query}\n{} read one row at a time inside the writing \
                     transaction differs from execute",
                    setup.name
                );
                executed
            })
            .collect();
        let committed = match written {
            Ok(()) => transaction.commit().map_err(|error| error.kind()),
            Err(_) => Ok(()),
        };
        if written.is_ok() && committed.is_ok() {
            for (query, inside) in reads.iter().zip(&inside) {
                assert_eq!(
                    &answer(&setup.db, query),
                    inside,
                    "{context}\n{write}\n{query}\n{} after the commit differs from inside it",
                    setup.name
                );
            }
        }
        seen.push((written, committed, inside));
    }
    for (setup, outcome) in setups.iter().zip(&seen).skip(1) {
        assert_eq!(
            outcome, &seen[0],
            "{context}\n{write}\n{reads:?}\n{} differs from {}",
            setup.name, setups[0].name
        );
    }
}

fn check(seed: u64) {
    let mut rng = Rng::new(seed);
    let directory = tempfile::tempdir().unwrap();
    let statements = graph(&mut rng);
    let context = format!(
        "seed {seed} (replay with RHIZODB_TEST_SEED={seed}) over\n{}",
        statements.join("\n")
    );
    let setups = setups(directory.path(), &statements);
    for _ in 0..READS_PER_GRAPH {
        same_everywhere(&setups, &read(&mut rng), &context);
    }
    for _ in 0..SELF_CHECKS_PER_GRAPH {
        partitions_and_slices(&setups[0].db, &mut rng, &context);
    }
    for _ in 0..WRITES_PER_GRAPH {
        writes_then_reads(&setups, &mut rng, &context);
    }
    let setups = reopened(directory.path(), setups);
    for setup in &setups {
        setup
            .db
            .check()
            .unwrap_or_else(|error| panic!("{context}\n{} fails its check: {error}", setup.name));
    }
    for _ in 0..READS_AFTER_REOPEN {
        same_everywhere(&setups, &read(&mut rng), &context);
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn random_queries_give_one_answer_on_every_setup_of_the_same_graph() {
    let base = seed();
    let fresh = (0..cases(FAST_GRAPHS).min(MOST_GRAPHS)).map(|offset| base.wrapping_add(offset));
    for seed in regression_seeds("random_queries_give_one_answer_on_every_setup_of_the_same_graph")
        .into_iter()
        .chain(fresh)
    {
        check(seed);
    }
}
