mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::SyntaxErrorKind;
use rhizodb::Value;
use support::*;

fn line() -> Database {
    let db = db();
    run(
        &db,
        "CREATE (a:S {n: 'a', v: 1})-[:L {w: 1}]->(b:S {n: 'b', v: 2})-[:L {w: 2}]->\
         (c:S {n: 'c', v: 3})-[:L {w: 3}]->(d:T {n: 'd', v: 0}), \
         (c)-[:L {w: 9}]->(e:S {n: 'e', v: 4})",
    );
    db
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Integer(number) => number.to_string(),
        Value::Null => "null".to_owned(),
        Value::List(items) => {
            let items: Vec<String> = items.iter().map(shown).collect();
            format!("[{}]", items.join(","))
        }
        other => format!("{other:?}"),
    }
}

fn lines(db: &Database, query: &str) -> Vec<String> {
    run(db, query)
        .iter()
        .map(|row| row.iter().map(shown).collect::<Vec<_>>().join(" "))
        .collect()
}

#[test]
fn each_group_variable_lists_its_node_or_relationship_in_every_repetition() {
    let db = line();
    assert_eq!(
        lines(
            &db,
            "MATCH (x {n: 'a'}) ((p)-[r:L]->(q)){1,3} (y) \
             RETURN y.n, [n IN p | n.n], [n IN q | n.n], [e IN r | e.w] ORDER BY y.n"
        ),
        [
            "b [a] [b] [1]",
            "c [a,b] [b,c] [1,2]",
            "d [a,b,c] [b,c,d] [1,2,3]",
            "e [a,b,c] [b,c,e] [1,2,9]",
        ]
    );
}

#[test]
fn every_repetition_checks_its_nodes_relationship_and_where() {
    let db = line();
    for (query, expected) in [
        (
            "MATCH (x {n: 'a'}) ((p:S)-[:L]->(q:S)){1,3} (y) RETURN y.n ORDER BY y.n",
            vec!["b", "c", "e"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q) WHERE q.v > p.v)+ (y) RETURN y.n ORDER BY y.n",
            vec!["b", "c", "e"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[r:L WHERE r.w < 3]->(q))+ (y) RETURN y.n ORDER BY y.n",
            vec!["b", "c"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q {v: p.v + 1}))+ (y) RETURN y.n ORDER BY y.n",
            vec!["b", "c", "e"],
        ),
        (
            "WITH 1 AS k MATCH (x {n: 'a'}) ((p)-[:L]->(q WHERE q.v > k))+ (y) \
             RETURN y.n ORDER BY y.n",
            vec!["b", "c", "e"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q))+ (y) WHERE size(p) = 2 RETURN y.n",
            vec!["c"],
        ),
        ("MATCH (x:T) ((p:S)-[:L]->(q)){1,2} (y) RETURN y.n", vec![]),
    ] {
        assert_eq!(lines(&db, query), expected, "{query}");
    }
}

#[test]
fn the_nodes_next_to_a_group_are_its_first_and_last_nodes() {
    let db = line();
    assert_eq!(
        lines(
            &db,
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q)){0,1} (y) \
             RETURN y.n, [n IN p | n.n], [n IN q | n.n] ORDER BY y.n"
        ),
        ["a [] []", "b [a] [b]"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (x:S {n: 'a'}) ((p:T)-[:L]->(q))+ (y) RETURN y.n"
        ),
        Vec::<String>::new()
    );
    assert_eq!(
        lines(
            &db,
            "MATCH path = (x {n: 'a'}) ((p)-[:L]->(q))+ (y:T) RETURN [n IN nodes(path) | n.n]"
        ),
        ["[a,b,c,d]"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH ((p)-[:L]->(q)){2} RETURN [n IN p | n.n], [n IN q | n.n] \
             ORDER BY p[0].n, q[1].n"
        ),
        ["[a,b] [b,c]", "[b,c] [c,d]", "[b,c] [c,e]"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q))+ (y) ((s)-[:L]->(t))+ (z:T) \
             RETURN [n IN p | n.n], y.n, [n IN t | n.n]"
        ),
        ["[a] b [c,d]", "[a,b] c [d]"]
    );
}

#[test]
fn a_match_begun_from_the_far_end_lists_the_nodes_in_pattern_order() {
    let db = line();
    assert_eq!(
        lines(
            &db,
            "MATCH (y {n: 'd'}) MATCH (x) ((p)-[r:L]->(q WHERE q.v <> 5))+ (y) \
             RETURN x.n, [n IN p | n.n], [n IN q | n.n], [e IN r | e.w] ORDER BY x.n"
        ),
        [
            "a [a,b,c] [b,c,d] [1,2,3]",
            "b [b,c] [c,d] [2,3]",
            "c [c] [d] [3]",
        ]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (y {n: 'd'}) MATCH (x) ((p:S WHERE p.v >= 2)-[:L]->(q))+ (y) \
             RETURN x.n, [n IN p | n.n] ORDER BY x.n"
        ),
        ["b [b,c]", "c [c]"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (x:T) ((p)<-[:L]-(q))+ (y {n: 'a'}) RETURN [n IN p | n.n], [n IN q | n.n]"
        ),
        ["[d,c,b] [c,b,a]"]
    );
    run(&db, "CREATE INDEX by_name FOR (s:S) ON (s.n)");
    assert_eq!(
        lines(
            &db,
            "MATCH (x) ((p)-[:L]->(q))+ (y:S {n: 'c'}) RETURN x.n, [n IN q | n.n] ORDER BY x.n"
        ),
        ["a [b,c]", "b [c]"]
    );
}

#[test]
fn a_group_works_in_subqueries_comprehensions_and_optional_matches() {
    let db = line();
    assert_eq!(
        lines(
            &db,
            "RETURN [(x {n: 'a'}) ((p)-[:L]->(q))+ (y:T) | y.n] AS t"
        ),
        ["[d]"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (x {n: 'a'}) RETURN COUNT { (x) ((p)-[:L]->(q))+ () } AS c"
        ),
        ["4"]
    );
    assert_eq!(
        lines(
            &db,
            "MATCH (x {n: 'a'}) WHERE EXISTS { (x) (()-[:L]->())+ (:T) } RETURN x.n"
        ),
        ["a"]
    );
    assert_eq!(
        lines(
            &db,
            "OPTIONAL MATCH (x {n: 'zz'}) ((p)-[:L]->(q))+ (y) RETURN p, q, y"
        ),
        ["null null null"]
    );
}

#[test]
fn unsupported_or_wrong_groups_are_refused() {
    let db = line();
    let unsupported = ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature);
    for (query, kind) in [
        ("MATCH ((p)-[:L]->(q)-[:L]->(z))+ RETURN 1", unsupported),
        ("MATCH ((p)-[:L]->(q)) RETURN 1", unsupported),
        (
            "MATCH ANY SHORTEST (x {n: 'a'}) ((p)-[:L]->(q))+ (y {n: 'd'}) RETURN 1",
            unsupported,
        ),
        ("MATCH ((p)-[:L]->(p))+ RETURN 1", unsupported),
        (
            "MATCH ((p)-[:L]->(q))+-[:L]->(y) RETURN 1",
            ErrorKind::Syntax(SyntaxErrorKind::UnexpectedToken),
        ),
        (
            "MATCH ((p)-[:L*2]->(q))+ RETURN 1",
            ErrorKind::Syntax(SyntaxErrorKind::InvalidRelationshipPattern),
        ),
        (
            "MATCH (p) ((p)-[:L]->(q))+ RETURN 1",
            ErrorKind::VariableAlreadyBound,
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q WHERE q.v > x.v))+ (y) RETURN y.n",
            ErrorKind::UndefinedVariable,
        ),
        (
            "MATCH ((p)-[:L]->(q) WHERE count(*) > 1)+ RETURN 1",
            ErrorKind::InvalidAggregation,
        ),
        ("CREATE ((a)-[:L]->(b)){2}", ErrorKind::CreatingVarLength),
    ] {
        assert_eq!(error_kind(&db, query), kind, "{query}");
    }
}

#[test]
fn a_relationship_index_does_not_serve_a_map_that_reads_the_group() {
    let db = line();
    let query = "MATCH (x) ((p)-[r:L {w: p.v}]->(q))+ (y) RETURN x.n, y.n ORDER BY x.n, y.n";
    let before = lines(&db, query);
    assert_eq!(before.len(), 6);
    run(&db, "CREATE INDEX by_weight FOR ()-[r:L]-() ON (r.w)");
    assert_eq!(lines(&db, query), before);
}

#[test]
fn a_group_may_hold_subqueries_and_calls_that_read_only_it() {
    let db = line();
    for (query, expected) in [
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q) WHERE NOT EXISTS { (q)-[:L]->(:T) })+ (y) RETURN y.n",
            vec!["b"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q) WHERE COUNT { (q)-[:L]->() } >= 1)+ (y) \
             RETURN y.n ORDER BY y.n",
            vec!["b", "c"],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q) WHERE size([(q)-[:L]->(z) | z]) = 2)+ (y) \
             RETURN y.n",
            vec![],
        ),
        (
            "MATCH (x {n: 'a'}) ((p)-[:L]->(q) WHERE rand() < 2)+ (y:T) RETURN y.n",
            vec!["d"],
        ),
    ] {
        assert_eq!(lines(&db, query), expected, "{query}");
    }
}
