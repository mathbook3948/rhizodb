mod support;

use rhizodb::ErrorKind;
use rhizodb::Value;
use support::*;

fn graph() -> rhizodb::Database {
    let db = db();
    run(
        &db,
        "CREATE (a:N {k: 1})-[:T {w: 1}]->(b:N {k: 2})-[:T {w: 2}]->(c:N {k: 3})-[:T {w: 1}]->(a), \
         (b)-[:U]->(d:N {k: 4}), (c)-[:T {w: 1}]->(d)",
    );
    db
}

fn sorted(db: &rhizodb::Database, query: &str) -> Vec<Vec<Value>> {
    let mut rows = run(db, query);
    rows.sort_by_key(|row| format!("{row:?}"));
    rows
}

#[test]
fn a_quantified_relationship_matches_as_its_variable_length_spelling() {
    let db = graph();
    let lengths = [
        ("+", "*1.."),
        ("*", "*0.."),
        ("{2}", "*2"),
        ("{0}", "*0"),
        ("{1,2}", "*1..2"),
        ("{,2}", "*0..2"),
        ("{2,}", "*2.."),
    ];
    let edges = [
        ("-[r:T]->", "-[r:T", "]->"),
        ("<-[r:T {w: 1}]-", "<-[r:T", " {w: 1}]-"),
        ("-[r]-", "-[r", "]-"),
        ("~[r]~", "~[r", "]~"),
        ("-[r]->", "-[r", "]->"),
    ];
    for (quantifier, length) in lengths {
        for (edge, open, close) in edges {
            let spelled = |pattern: &str| {
                format!(
                    "MATCH (a:N {{k: 1}}){pattern}(b) \
                     RETURN b.k, [x IN r | x.w], size(r)"
                )
            };
            let quantified = spelled(&format!("{edge}{quantifier}"));
            let variable = spelled(&format!("{open}{length}{close}"));
            assert_eq!(
                sorted(&db, &quantified),
                sorted(&db, &variable),
                "{quantified}"
            );
        }
    }
}

#[test]
fn an_abbreviated_edge_takes_a_quantifier() {
    let db = graph();
    assert_eq!(
        sorted(&db, "MATCH (:N {k: 1})-->{2}(b) RETURN b.k"),
        [[int(3)], [int(4)]]
    );
    assert_eq!(
        sorted(&db, "MATCH (:N {k: 1})<--+(b) RETURN DISTINCT b.k"),
        [[int(1)], [int(2)], [int(3)]]
    );
    assert_eq!(
        sorted(
            &db,
            "MATCH (a:N {k: 1}) WHERE (a)-[:T]->{2}(:N {k: 3}) RETURN a.k"
        ),
        [[int(1)]]
    );
}

#[test]
fn a_quantifier_needs_bounds_in_order_and_no_other_length() {
    let db = graph();
    for query in [
        "MATCH (a)-[:T*1..2]->+(b) RETURN b",
        "MATCH (a)-[:T*]->{2}(b) RETURN b",
        "MATCH (a)-[:T]->{}(b) RETURN b",
        "MATCH (a)-[:T]->{2,1}(b) RETURN b",
        "MATCH (a)-[:T]->{-1}(b) RETURN b",
        "MATCH (a)-[:T]->{1 2}(b) RETURN b",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "CREATE (a)-[:T]->+(b)"),
        ErrorKind::CreatingVarLength
    );
}
