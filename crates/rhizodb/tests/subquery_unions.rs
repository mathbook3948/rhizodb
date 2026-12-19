mod support;

use rhizodb::ErrorKind;
use support::*;

fn pets() -> rhizodb::Database {
    let db = db();
    run(
        &db,
        "CREATE (a:Person {name: 'Andy'})-[:HAS_DOG]->(:Dog {name: 'Andy'}), \
         (t:Person {name: 'Timothy'})-[:HAS_CAT]->(:Cat {name: 'Mittens'}), \
         (p:Person {name: 'Peter'})-[:HAS_DOG]->(:Dog {name: 'Fido'}), \
         (p)-[:HAS_DOG]->(:Dog {name: 'Ozzy'}), \
         (p)-[:HAS_CAT]->(:Cat {name: 'Fido'})",
    );
    db
}

#[test]
fn count_counts_the_rows_of_a_union() {
    let db = pets();
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person) RETURN p.name AS name, COUNT { \
             MATCH (p)-[:HAS_DOG]->(d) RETURN d.name AS pet \
             UNION MATCH (p)-[:HAS_CAT]->(c) RETURN c.name AS pet } AS pets ORDER BY name",
        ),
        [
            [string("Andy"), int(1)],
            [string("Peter"), int(2)],
            [string("Timothy"), int(1)],
        ]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person {name: 'Peter'}) RETURN COUNT { \
             MATCH (p)-[:HAS_DOG]->(d) RETURN d.name AS pet \
             UNION ALL MATCH (p)-[:HAS_CAT]->(c) RETURN c.name AS pet } AS pets",
        ),
        [[int(3)]]
    );
}

#[test]
fn union_all_parts_need_no_return() {
    let db = pets();
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person) WHERE EXISTS { MATCH (p)-[:HAS_CAT]->() \
             UNION ALL MATCH (p)-[:HAS_DOG]->(:Dog {name: 'Ozzy'}) } \
             RETURN p.name AS name ORDER BY name",
        ),
        [[string("Peter")], [string("Timothy")]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person {name: 'Peter'}) RETURN COUNT { MATCH (p)-[:HAS_DOG]->() \
             UNION ALL MATCH (p)-[:HAS_CAT]->() } AS pets",
        ),
        [[int(3)]]
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (p:Person) RETURN COUNT { MATCH (p)-[:HAS_DOG]->() \
             UNION MATCH (p)-[:HAS_CAT]->() } AS pets",
        ),
        ErrorKind::InvalidClauseComposition
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (p:Person) RETURN COUNT { MATCH (p)-[:HAS_DOG]->(d) RETURN d AS pet \
             UNION ALL MATCH (p)-[:HAS_CAT]->() } AS pets",
        ),
        ErrorKind::DifferentColumnsInUnion
    );
}

#[test]
fn when_chooses_a_branch_for_each_outer_row() {
    let db = pets();
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person) OPTIONAL MATCH (p)-[:HAS_CAT]->(c) \
             WITH p, count(c) > 0 AS hasCat \
             RETURN p.name AS name, hasCat, COUNT { \
             WHEN NOT hasCat THEN MATCH (p)-[:HAS_DOG]->(d) RETURN d AS pet \
             ELSE MATCH (p)-[:HAS_CAT]->(c) RETURN c AS pet } AS pets ORDER BY name",
        ),
        [
            [string("Andy"), rhizodb::Value::Boolean(false), int(1)],
            [string("Peter"), rhizodb::Value::Boolean(true), int(1)],
            [string("Timothy"), rhizodb::Value::Boolean(true), int(1)],
        ]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person) WHERE EXISTS { WHEN p.name STARTS WITH 'P' THEN \
             MATCH (p)-[:HAS_DOG]->() } RETURN p.name AS name",
        ),
        [[string("Peter")]]
    );
}

#[test]
fn collect_gathers_every_part() {
    let db = pets();
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person {name: 'Peter'}) RETURN COLLECT { \
             MATCH (p)-[:HAS_DOG]->(d) RETURN d.name AS pet ORDER BY pet \
             UNION MATCH (p)-[:HAS_CAT]->(c) RETURN c.name AS pet } AS pets",
        ),
        [[rhizodb::Value::List(vec![string("Fido"), string("Ozzy")])]]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (p:Person {name: 'Andy'}) RETURN COLLECT { \
             WHEN p.name = 'Andy' THEN RETURN p.name AS who ELSE RETURN 'other' AS who } AS who",
        ),
        [[rhizodb::Value::List(vec![string("Andy")])]]
    );
}

#[test]
fn collect_and_value_still_need_a_return() {
    let db = pets();
    for query in [
        "MATCH (p:Person {name: 'Peter'}) RETURN COLLECT { MATCH (p)-[:HAS_DOG]->() \
         UNION ALL MATCH (p)-[:HAS_CAT]->() } AS x",
        "MATCH (p:Person {name: 'Andy'}) RETURN VALUE { WHEN true THEN MATCH (p)-[:HAS_DOG]->() } AS x",
    ] {
        assert_eq!(
            error_kind(&db, query),
            ErrorKind::InvalidClauseComposition,
            "{query}"
        );
    }
}
