//! `ANY SHORTEST`, `ALL SHORTEST`, `shortestPath`, and `allShortestPaths` over small random
//! graphs, checked against a model that walks every trail of the graph and keeps the shortest
//! between each two nodes.

mod support;

use std::collections::BTreeMap;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::Value;
use support::Rng;
use support::cases;
use support::db;
use support::error_kind;
use support::run;
use support::seed;

const FAST_CASES: u64 = 100;

struct Edge {
    from: usize,
    to: usize,
    kind: &'static str,
    w: i64,
}

struct Graph {
    labelled: Vec<bool>,
    edges: Vec<Edge>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Way {
    Out,
    In,
    Either,
}

struct Shape {
    way: Way,
    kinds: &'static [&'static str],
    min: u64,
    max: Option<u64>,
    w: Option<i64>,
    end_labelled: bool,
    longer_than_one: bool,
}

/// A walk: the node keys from the start, and the relationship keys between them.
type Walk = (Vec<i64>, Vec<i64>);

fn random_graph(rng: &mut Rng) -> Graph {
    let nodes = 1 + rng.below(6) as usize;
    let labelled = (0..nodes).map(|_| rng.chance(1, 2)).collect();
    let edges = (0..rng.below(11))
        .map(|_| Edge {
            from: rng.below(nodes as u64) as usize,
            to: rng.below(nodes as u64) as usize,
            kind: rng.pick(&["T", "U"]),
            w: rng.below(2) as i64,
        })
        .collect();
    Graph { labelled, edges }
}

fn load(graph: &Graph) -> Database {
    let db = db();
    for (k, labelled) in graph.labelled.iter().enumerate() {
        let label = if *labelled { ":L" } else { "" };
        run(&db, &format!("CREATE (n{label} {{k: {k}}})"));
    }
    for (i, edge) in graph.edges.iter().enumerate() {
        run(
            &db,
            &format!(
                "MATCH (a {{k: {}}}), (b {{k: {}}}) CREATE (a)-[:{} {{i: {i}, w: {}}}]->(b)",
                edge.from, edge.to, edge.kind, edge.w
            ),
        );
    }
    db
}

fn random_shape(rng: &mut Rng) -> Shape {
    let (min, max) = *rng.pick(&[
        (1, None),
        (0, None),
        (1, Some(1)),
        (0, Some(2)),
        (1, Some(3)),
        (1, Some(2)),
    ]);
    Shape {
        way: *rng.pick(&[Way::Out, Way::In, Way::Either]),
        kinds: rng.pick(&[&[][..], &["T"][..], &["T", "U"][..]]),
        min,
        max,
        w: rng.chance(1, 3).then(|| rng.below(2) as i64),
        end_labelled: rng.chance(1, 3),
        longer_than_one: rng.chance(1, 4),
    }
}

fn relationship(shape: &Shape) -> String {
    let kinds = if shape.kinds.is_empty() {
        String::new()
    } else {
        format!(":{}", shape.kinds.join("|"))
    };
    let max = shape.max.map(|max| max.to_string()).unwrap_or_default();
    let w = shape.w.map(|w| format!(" {{w: {w}}}")).unwrap_or_default();
    let detail = format!("[r{kinds}*{}..{max}{w}]", shape.min);
    match shape.way {
        Way::Out => format!("-{detail}->"),
        Way::In => format!("<-{detail}-"),
        Way::Either => format!("-{detail}-"),
    }
}

fn query(shape: &Shape, form: usize) -> String {
    let end = if shape.end_labelled { "b:L" } else { "b" };
    let rel = relationship(shape);
    let pattern = |selector: &str| match selector {
        "shortestPath" | "allShortestPaths" => format!("{selector}((a){rel}({end}))"),
        _ => format!("{selector} (a){rel}({end})"),
    };
    let form = match form {
        1 | 5 if shape.longer_than_one => form - 1,
        form => form,
    };
    let (prefix, part) = match form {
        0 => ("", pattern("ALL SHORTEST")),
        1 => ("", pattern("allShortestPaths")),
        2 => ("MATCH (b) ", pattern("ALL SHORTEST")),
        3 => ("MATCH (a) ", pattern("ALL SHORTEST")),
        4 => ("", pattern("ANY SHORTEST")),
        5 => ("", pattern("shortestPath")),
        _ => ("MATCH (b) ", pattern("ANY SHORTEST")),
    };
    let filter = if shape.longer_than_one {
        " WHERE length(p) > 1"
    } else {
        ""
    };
    format!(
        "{prefix}MATCH p = {part}{filter} \
         RETURN [x IN nodes(p) | x.k], [x IN r | x.i], [x IN relationships(p) | x.i]"
    )
}

fn steps(graph: &Graph, shape: &Shape, at: usize) -> Vec<(usize, usize)> {
    let mut found = Vec::new();
    for (i, edge) in graph.edges.iter().enumerate() {
        if !shape.kinds.is_empty() && !shape.kinds.contains(&edge.kind)
            || shape.w.is_some_and(|w| w != edge.w)
        {
            continue;
        }
        let out = edge.from == at && shape.way != Way::In;
        let into = edge.to == at && shape.way != Way::Out;
        if out {
            found.push((i, edge.to));
        }
        if into && !(out && edge.from == edge.to) {
            found.push((i, edge.from));
        }
    }
    found
}

/// Every trail the pattern matches from `start`, with no selector.
fn trails(graph: &Graph, shape: &Shape, start: usize) -> Vec<Walk> {
    let limit = shape.max.unwrap_or(graph.edges.len() as u64) as usize;
    let mut found = Vec::new();
    let mut stack = vec![(vec![start], Vec::<usize>::new())];
    while let Some((nodes, rels)) = stack.pop() {
        let at = *nodes.last().unwrap();
        if rels.len() as u64 >= shape.min && (!shape.end_labelled || graph.labelled[at]) {
            found.push((
                nodes.iter().map(|k| *k as i64).collect(),
                rels.iter().map(|i| *i as i64).collect(),
            ));
        }
        if rels.len() == limit {
            continue;
        }
        for (rel, next) in steps(graph, shape, at) {
            if !rels.contains(&rel) {
                let mut nodes = nodes.clone();
                nodes.push(next);
                let mut rels = rels.clone();
                rels.push(rel);
                stack.push((nodes, rels));
            }
        }
    }
    found
}

/// The shortest trails between each start and end, by start and end. A start is its own end
/// by the empty trail where the pattern takes it, and by its shortest circuits otherwise.
fn shortest(graph: &Graph, shape: &Shape) -> BTreeMap<(i64, i64), Vec<Walk>> {
    let mut kept: BTreeMap<(i64, i64), Vec<Walk>> = BTreeMap::new();
    for start in 0..graph.labelled.len() {
        for walk in trails(graph, shape, start) {
            let ends = (walk.0[0], *walk.0.last().unwrap());
            let held = kept.entry(ends).or_default();
            match held.first().map(|first| first.1.len().cmp(&walk.1.len())) {
                Some(std::cmp::Ordering::Less) => {}
                Some(std::cmp::Ordering::Greater) => *held = vec![walk],
                _ => held.push(walk),
            }
        }
    }
    kept
}

fn keys(value: &Value) -> Vec<i64> {
    match value {
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::Integer(key) => *key,
                other => panic!("expected a key, got {other:?}"),
            })
            .collect(),
        other => panic!("expected a list, got {other:?}"),
    }
}

fn check(graph: &Graph, shape: &Shape, form: usize) {
    let db = load(graph);
    let query = query(shape, form);
    let mut got: Vec<Walk> = run(&db, &query)
        .iter()
        .map(|row| {
            assert_eq!(row[1], row[2], "{query}: r and relationships(p) differ");
            (keys(&row[0]), keys(&row[1]))
        })
        .collect();
    got.sort();
    let kept = shortest(graph, shape);
    let selected = |walk: &Walk| !shape.longer_than_one || walk.1.len() > 1;
    if form < 4 {
        let mut want: Vec<Walk> = kept.into_values().flatten().filter(selected).collect();
        want.sort();
        assert_eq!(got, want, "{query}");
        return;
    }
    let mut ends: Vec<(i64, i64)> = got
        .iter()
        .map(|walk| (walk.0[0], *walk.0.last().unwrap()))
        .collect();
    ends.dedup();
    assert_eq!(
        ends.len(),
        got.len(),
        "{query}: two walks between the same ends"
    );
    for walk in &got {
        let ends = (walk.0[0], *walk.0.last().unwrap());
        assert!(
            kept.get(&ends).is_some_and(|walks| walks.contains(walk)),
            "{query}: {walk:?} is not a shortest walk"
        );
    }
    let want = kept
        .values()
        .filter(|walks| walks.first().is_some_and(selected))
        .count();
    assert_eq!(got.len(), want, "{query}: {got:?}");
}

#[test]
fn selectors_keep_the_shortest_trails_between_each_two_nodes() {
    let mut rng = Rng::new(seed());
    for _ in 0..cases(FAST_CASES) {
        let graph = random_graph(&mut rng);
        let shape = random_shape(&mut rng);
        let form = rng.below(7) as usize;
        check(&graph, &shape, form);
    }
}

#[test]
fn a_selected_walk_uses_no_relationship_another_part_of_the_match_took() {
    let db = db();
    run(
        &db,
        "CREATE (a {k: 0})-[:T {i: 0}]->(b {k: 1})-[:T {i: 1}]->(c {k: 2}), \
         (a)-[:T {i: 2}]->(d {k: 3})-[:T {i: 3}]->(e {k: 4})-[:T {i: 4}]->(c)",
    );
    let rows = run(
        &db,
        "MATCH (a {k: 0})-[q]->(b {k: 1}), p = ANY SHORTEST (a)-[*]->(c {k: 2}) \
         RETURN [x IN nodes(p) | x.k]",
    );
    assert_eq!(
        rows,
        [[Value::List(
            [0, 3, 4, 2].into_iter().map(Value::Integer).collect()
        )]]
    );
}

#[test]
fn a_selector_keeps_the_shortest_walk_that_comes_back_to_its_start() {
    let db = db();
    run(
        &db,
        "CREATE (a:N {k: 0}), (b:N {k: 1}), (c:N {k: 2}), (d:N {k: 3}), \
         (a)-[:R]->(b), (b)-[:R]->(a), (b)-[:L]->(b), (c)-[:R]->(d)",
    );
    let walks = |query: &str| {
        let mut found: Vec<Vec<i64>> = run(&db, query).iter().map(|row| keys(&row[0])).collect();
        found.sort();
        found
    };
    let nodes = "RETURN [x IN nodes(p) | x.k]";
    for selector in ["ANY SHORTEST", "ALL SHORTEST"] {
        assert_eq!(
            walks(&format!(
                "MATCH p = {selector} (a {{k: 0}})-[:R*1..]->(b) {nodes}"
            )),
            [vec![0, 1], vec![0, 1, 0]],
            "{selector}"
        );
        assert_eq!(
            walks(&format!(
                "MATCH p = {selector} (a {{k: 0}})-[:R*1..]->(b {{k: 0}}) {nodes}"
            )),
            [vec![0, 1, 0]],
            "{selector}"
        );
        assert_eq!(
            walks(&format!(
                "MATCH (a {{k: 0}}), (b {{k: 0}}) MATCH p = {selector} (a)-[:R*1..]-(b) {nodes}"
            )),
            vec![vec![0, 1, 0]; if selector == "ALL SHORTEST" { 2 } else { 1 }],
            "{selector}: the two relationships close a circuit in either order"
        );
        assert_eq!(
            walks(&format!(
                "MATCH p = {selector} (a {{k: 0}})-[:R]-+(b) {nodes}"
            )),
            if selector == "ALL SHORTEST" {
                vec![vec![0, 1], vec![0, 1], vec![0, 1, 0], vec![0, 1, 0]]
            } else {
                vec![vec![0, 1], vec![0, 1, 0]]
            },
            "{selector}"
        );
        assert_eq!(
            walks(&format!(
                "MATCH (a {{k: 2}}), (b {{k: 2}}) MATCH p = {selector} (a)-[:R*]-(b) {nodes}"
            )),
            Vec::<Vec<i64>>::new(),
            "{selector}: a walk either way may not come back over the relationship it left by"
        );
        assert_eq!(
            walks(&format!(
                "MATCH (a {{k: 2}}), (b {{k: 2}}) MATCH p = {selector} (a)-[:R*0..]-(b) {nodes}"
            )),
            [vec![2]],
            "{selector}"
        );
    }
    for (pattern, want) in [
        ("(a)-[:L*1..]->(b)", vec![vec![1, 1]]),
        ("(a)-[:L*]-(b)", vec![vec![1, 1]]),
        ("(a)-[:L*0..]->(b)", vec![vec![1]]),
        ("(a)-[:R*..1]->(b)", Vec::new()),
    ] {
        for function in ["shortestPath", "allShortestPaths"] {
            assert_eq!(
                walks(&format!(
                    "MATCH (a {{k: 1}}), (b {{k: 1}}) MATCH p = {function}({pattern}) {nodes}"
                )),
                want,
                "{function}({pattern})"
            );
        }
    }
}

/// The rows of `query` as walks, sorted.
fn walks_of(db: &Database, query: &str) -> Vec<Walk> {
    let mut found: Vec<Walk> = run(db, query)
        .iter()
        .map(|row| (keys(&row[0]), keys(&row[1])))
        .collect();
    found.sort();
    found
}

#[test]
fn a_selector_keeps_the_shortest_of_the_walks_its_pattern_matches_alone() {
    let mut rng = Rng::new(seed());
    let mut circuits = 0;
    for _ in 0..cases(FAST_CASES) {
        let mut graph = random_graph(&mut rng);
        graph.edges.truncate(7);
        let shape = Shape {
            longer_than_one: false,
            ..random_shape(&mut rng)
        };
        let db = load(&graph);
        let end = if shape.end_labelled { "b:L" } else { "b" };
        let prefix = *rng.pick(&[
            "",
            "MATCH (b) ",
            "MATCH (a) WITH a, a AS b ",
            "MATCH (a), (b) WHERE a.k = b.k ",
            "MATCH (a) UNWIND [a.k] AS k ",
        ]);
        let end = match prefix {
            "MATCH (a) UNWIND [a.k] AS k " => format!("{end} {{k: k}}"),
            _ => end.to_string(),
        };
        let pattern = format!("(a){}({end})", relationship(&shape));
        let returned = "RETURN [x IN nodes(p) | x.k], [x IN relationships(p) | x.i]";
        let mut kept: BTreeMap<(i64, i64), Vec<Walk>> = BTreeMap::new();
        for walk in walks_of(&db, &format!("{prefix}MATCH p = {pattern} {returned}")) {
            let held = kept
                .entry((walk.0[0], *walk.0.last().unwrap()))
                .or_default();
            match held.first().map(|first| first.1.len().cmp(&walk.1.len())) {
                Some(std::cmp::Ordering::Less) => {}
                Some(std::cmp::Ordering::Greater) => *held = vec![walk],
                _ => held.push(walk),
            }
        }
        circuits += kept
            .iter()
            .filter(|(ends, walks)| ends.0 == ends.1 && !walks[0].1.is_empty())
            .count();
        let all = format!("{prefix}MATCH p = ALL SHORTEST {pattern} {returned}");
        let mut want: Vec<Walk> = kept.values().flatten().cloned().collect();
        want.sort();
        assert_eq!(walks_of(&db, &all), want, "{all}");
        let any = format!("{prefix}MATCH p = ANY SHORTEST {pattern} {returned}");
        let got = walks_of(&db, &any);
        assert_eq!(got.len(), kept.len(), "{any}: {got:?}");
        for walk in &got {
            let ends = (walk.0[0], *walk.0.last().unwrap());
            assert!(
                kept.get(&ends).is_some_and(|walks| walks.contains(walk)),
                "{any}: {walk:?} is not a shortest walk"
            );
        }
    }
    assert!(circuits > 0, "no sampled graph held a circuit");
}

#[test]
fn a_selector_needs_one_variable_length_relationship_that_may_start_at_one() {
    let db = db();
    for query in [
        "MATCH p = ANY SHORTEST (a)-[*]->(b)-->(c) RETURN p",
        "MATCH p = ALL SHORTEST (a)-->(b) RETURN p",
        "MATCH p = ANY SHORTEST (a)-[*2..]->(b) RETURN p",
        "MATCH p = shortestPath((a)-[*2]->(b)) RETURN p",
        "MATCH p = SHORTEST 2 (a)-[*]->(b) RETURN p",
        "MATCH p = ALL SHORTEST TRAIL (a)-[*]->(b) RETURN p",
        "MATCH p = ANY SHORTEST (a)-[*]->(a) RETURN p",
        "MATCH p = shortestPath((a)-[*1..]-(a)) RETURN p",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    for query in [
        "CREATE p = ANY SHORTEST (a)-[:T]->(b)",
        "MERGE allShortestPaths((a)-[:T]->(b))",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
}

#[test]
fn a_where_that_reads_the_walk_of_a_cypher_selector_is_unsupported() {
    let db = db();
    run(
        &db,
        "CREATE (a:N {id: 1})-[:T {w: 0}]->(c:N {id: 3}), \
         (a)-[:T {w: 1}]->(:N)-[:T {w: 1}]->(:N)-[:T {w: 1}]->(c)",
    );
    for query in [
        "MATCH p = shortestPath((a {id: 1})-[:T*]->(c {id: 3})) \
         WHERE all(r IN relationships(p) WHERE r.w > 0) RETURN p",
        "MATCH p = allShortestPaths((a {id: 1})-[r:T*]->(c {id: 3})) \
         WHERE size(r) > 1 RETURN p",
        "MATCH (a {id: 1}) WHERE EXISTS { p = shortestPath((a)-[:T*]->(c {id: 3})) \
         WHERE length(p) > 1 } RETURN a",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    let lengths = |query: &str| {
        let mut found: Vec<Value> = run(&db, query)
            .into_iter()
            .map(|row| row[0].clone())
            .collect();
        found.sort_by_key(|value| format!("{value:?}"));
        found
    };
    assert_eq!(
        lengths(
            "MATCH p = shortestPath((a {id: 1})-[:T* {w: 1}]->(c {id: 3})) \
             WHERE a.id = 1 AND c.id = 3 RETURN length(p)"
        ),
        [Value::Integer(3)]
    );
    assert_eq!(
        lengths(
            "MATCH p = ANY SHORTEST (a {id: 1})-[:T*]->(c {id: 3}) \
             WHERE all(r IN relationships(p) WHERE r.w > 0) RETURN length(p)"
        ),
        Vec::<Value>::new()
    );
}

#[test]
fn every_shortest_walk_into_a_hub_is_found_once() {
    let db = db();
    run(&db, "CREATE (:S), (:H)");
    run(
        &db,
        "MATCH (s:S), (h:H) UNWIND range(1, 3000) AS k CREATE (s)-[:T]->(:M {k: k})-[:T]->(h)",
    );
    let count = |selector: &str| {
        run(
            &db,
            &format!("MATCH (s:S), (h:H) MATCH p = {selector} (s)-[:T*]->(h) RETURN count(p)"),
        )
    };
    assert_eq!(count("ALL SHORTEST"), [[Value::Integer(3000)]]);
    assert_eq!(count("ANY SHORTEST"), [[Value::Integer(1)]]);
    let ends = run(
        &db,
        "MATCH (s:S) MATCH p = ANY SHORTEST (s)-[:T*]->(e) RETURN count(p)",
    );
    assert_eq!(ends, [[Value::Integer(3001)]]);
}

#[test]
fn the_nodes_a_search_reached_count_toward_what_a_query_may_hold() {
    let held = |bytes: usize| {
        let db = support::options()
            .max_query_bytes(bytes)
            .in_memory()
            .unwrap();
        run(&db, "CREATE (:Hub)");
        for batch in 0..50 {
            run(
                &db,
                &format!(
                    "MATCH (h:Hub) UNWIND range({}, {}) AS k CREATE (h)-[:T]->(:Leaf {{k: k}})",
                    batch * 100 + 1,
                    batch * 100 + 100
                ),
            );
        }
        db.execute(
            "MATCH (h:Hub) MATCH p = ANY SHORTEST (h)-[:T*]->(l:Leaf {k: 5000}) RETURN length(p)",
            &rhizodb::Parameters::new(),
        )
        .map(|result| result.rows().to_vec())
    };
    assert_eq!(held(1 << 24).unwrap(), [[Value::Integer(1)]]);
    assert_eq!(
        held(1 << 16).unwrap_err().kind(),
        ErrorKind::QueryMemoryExceeded
    );
}
