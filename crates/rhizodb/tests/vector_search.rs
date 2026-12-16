mod support;

use proptest::prelude::*;
use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::Value;
use rhizodb::VectorMetric;
use support::*;

fn docs_db() -> Database {
    let db = db();
    db.create_vector_index(
        "docs",
        IndexTarget::Label("Doc"),
        "at",
        2,
        VectorMetric::Cosine,
    )
    .unwrap();
    run(
        &db,
        "INSERT (:Doc {name: 'a1', owner: 'ann', at: [1.0, 0.0]}), \
                (:Doc {name: 'a2', owner: 'ann', at: [0.9, 0.1]}), \
                (:Doc {name: 'a3', owner: 'ann', at: [0.8, 0.2]}), \
                (:Doc {name: 'b1', owner: 'bo', at: [0.5, 0.5]}), \
                (:Doc {name: 'b2', owner: 'bo', at: [0.1, 0.9]}), \
                (:Doc {name: 'b3', owner: 'bo', at: [0.0, 1.0]})",
    );
    db
}

fn names(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter()
        .map(|row| match row.first() {
            Some(Value::String(name)) => name.clone(),
            other => panic!("expected a name, got {other:?}"),
        })
        .collect()
}

#[test]
fn a_filter_inside_search_still_finds_as_many_matches_as_the_limit() {
    let db = docs_db();
    let after = run(
        &db,
        "CALL db.index.vector.queryNodes('docs', [1.0, 0.0], 2) YIELD node \
         WHERE node.owner = 'bo' RETURN node.name",
    );
    assert!(after.is_empty());
    let inside = run(
        &db,
        "MATCH (d:Doc) \
         SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] WHERE d.owner = 'bo' LIMIT 2) \
         RETURN d.name",
    );
    assert_eq!(names(&inside), ["b1", "b2"]);
}

#[test]
fn a_search_without_a_filter_gives_what_the_procedure_gives() {
    let db = docs_db();
    let procedure = run(
        &db,
        "CALL db.index.vector.queryNodes('docs', [0.3, 0.7], 4) YIELD node, score \
         RETURN node.name, score",
    );
    let searched = run(
        &db,
        "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [0.3, 0.7] LIMIT 4) SCORE AS score \
         RETURN d.name, score",
    );
    assert_eq!(searched, procedure);
}

#[test]
fn a_where_after_search_tests_each_match_and_reads_the_score() {
    let db = docs_db();
    let rows = run(
        &db,
        "MATCH (d:Doc) \
         SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 3) SCORE AS score \
         WHERE d.name <> 'a2' AND score > 0.0 \
         RETURN d.name",
    );
    assert_eq!(names(&rows), ["a1", "a3"]);
    let labelled = run(
        &db,
        "MATCH (d:Missing) SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 3) RETURN d",
    );
    assert!(labelled.is_empty());
}

#[test]
fn the_pattern_is_matched_from_each_found_node_best_first() {
    let db = docs_db();
    run(
        &db,
        "MATCH (d:Doc) WHERE d.name IN ['a1', 'b1', 'b2'] \
         INSERT (d)-[:BY]->(:Person {name: d.owner + '-' + d.name})",
    );
    let authors = |limit: i64| {
        names(&run(
            &db,
            &format!(
                "MATCH (p:Person)<-[:BY]-(d) \
                 SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] WHERE d.name <> 'a1' LIMIT {limit}) \
                 RETURN p.name"
            ),
        ))
    };
    assert_eq!(authors(3), ["bo-b1"]);
    assert_eq!(authors(5), ["bo-b1", "bo-b2"]);
}

#[test]
fn the_filter_reads_the_outer_row() {
    let db = docs_db();
    let rows = run(
        &db,
        "UNWIND ['bo', 'ann'] AS owner \
         MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [0.0, 1.0] WHERE d.owner = owner LIMIT 1) \
         RETURN d.name",
    );
    assert_eq!(names(&rows), ["b3", "a3"]);
}

#[test]
fn an_optional_search_that_finds_nothing_keeps_the_row() {
    let db = docs_db();
    let rows = run(
        &db,
        "UNWIND ['bo', 'cy'] AS owner \
         OPTIONAL MATCH (d) \
         SEARCH d IN (VECTOR INDEX docs FOR [0.0, 1.0] WHERE d.owner = owner LIMIT 1) \
         SCORE AS score \
         RETURN owner, d.name, score IS NULL",
    );
    assert_eq!(
        rows,
        [
            vec![string("bo"), string("b3"), boolean(false)],
            vec![string("cy"), Value::Null, boolean(true)],
        ]
    );
}

#[test]
fn a_relationship_search_matches_from_each_found_relationship() {
    let db = db();
    db.create_vector_index(
        "trips",
        IndexTarget::RelationshipType("VISITED"),
        "at",
        2,
        VectorMetric::Euclidean,
    )
    .unwrap();
    run(
        &db,
        "INSERT (ada:Person {name: 'Ada'}), (bob:Person {name: 'Bob'}), \
                (ada)-[:VISITED {city: 'lisbon', paid: true, at: [0.0, 0.0]}]->(bob), \
                (bob)-[:VISITED {city: 'kyoto', paid: false, at: [0.1, 0.0]}]->(ada), \
                (ada)-[:VISITED {city: 'oslo', paid: true, at: [5.0, 5.0]}]->(ada)",
    );
    let rows = run(
        &db,
        "MATCH (from)-[r]->(to) \
         SEARCH r IN (VECTOR INDEX trips FOR [0.0, 0.0] WHERE r.paid LIMIT 2) \
         RETURN r.city, from.name, to.name",
    );
    assert_eq!(
        rows,
        [
            vec![string("lisbon"), string("Ada"), string("Bob")],
            vec![string("oslo"), string("Ada"), string("Ada")],
        ]
    );
    let reversed = run(
        &db,
        "MATCH (to)<-[r]-(from {name: 'Bob'}) \
         SEARCH r IN (VECTOR INDEX trips FOR [0.0, 0.0] LIMIT 3) \
         RETURN r.city, to.name",
    );
    assert_eq!(reversed, [vec![string("kyoto"), string("Ada")]]);
}

#[test]
fn search_arguments_follow_the_procedure() {
    let db = docs_db();
    let mut parameters = Parameters::new();
    parameters.insert("vector".to_owned(), Value::Null);
    let rows = db
        .execute(
            "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR $vector LIMIT 2) RETURN d",
            &parameters,
        )
        .unwrap();
    assert!(rows.rows().is_empty());
    assert_eq!(
        error_kind(
            &db,
            "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT -1) RETURN d"
        ),
        ErrorKind::InvalidArgumentValue
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [1.0] LIMIT 1) RETURN d"
        ),
        ErrorKind::InvalidArgumentValue
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (d) SEARCH d IN (VECTOR INDEX nope FOR [1.0, 0.0] LIMIT 1) RETURN d"
        ),
        ErrorKind::IndexNotFound
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH ()-[r]->() SEARCH r IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) RETURN r"
        ),
        ErrorKind::IndexNotFound
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR 'text' LIMIT 1) RETURN d"
        ),
        ErrorKind::InvalidArgumentType
    );
}

#[test]
fn the_searched_variable_must_be_a_new_node_or_relationship_of_the_pattern() {
    let db = docs_db();
    for (query, kind) in [
        (
            "MATCH (d) SEARCH e IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) RETURN d",
            ErrorKind::UndefinedVariable,
        ),
        (
            "MATCH (d) WITH d MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) \
             RETURN d",
            ErrorKind::VariableAlreadyBound,
        ),
        (
            "MATCH ()-[r*]->() SEARCH r IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) RETURN r",
            ErrorKind::VariableTypeConflict,
        ),
        (
            "MATCH p = (d) SEARCH p IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) RETURN p",
            ErrorKind::VariableTypeConflict,
        ),
        (
            "MATCH (d)-->(e) SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] WHERE e.x = 1 LIMIT 1) \
             RETURN d",
            ErrorKind::UndefinedVariable,
        ),
        (
            "MATCH (e:Doc {name: 'a1'}), (d) SEARCH d IN (VECTOR INDEX docs FOR e.at LIMIT 1) \
             RETURN d",
            ErrorKind::UndefinedVariable,
        ),
        (
            "MATCH (d) SEARCH d IN (VECTOR INDEX docs FOR [1.0, 0.0] LIMIT 1) SCORE AS d RETURN d",
            ErrorKind::VariableAlreadyBound,
        ),
    ] {
        assert_eq!(error_kind(&db, query), kind, "{query}");
    }
}

#[test]
fn reading_a_variable_of_its_own_match_says_search_runs_first() {
    let db = docs_db();
    let error = db
        .execute(
            "MATCH (e:Doc {name: 'a1'}), (d) SEARCH d IN (VECTOR INDEX docs FOR e.at LIMIT 1) \
             RETURN d",
            &Parameters::new(),
        )
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("SEARCH runs before its MATCH binds `e`"),
        "{error}"
    );
}

#[test]
fn search_words_stay_free_as_names() {
    let db = db();
    let rows = run(
        &db,
        "INSERT (:search {vector: 1, index: 2, score: 3}) \
         WITH 1 AS search MATCH (n:search) RETURN n.vector + n.index + n.score + search",
    );
    assert_eq!(rows, [vec![int(7)]]);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn a_filtered_search_is_the_best_matches_of_an_unlimited_one(
        points in prop::collection::vec((-4i8..=4, -4i8..=4, 0u8..4), 0..40),
        query in (-4i8..=4, -4i8..=4),
        keep in 0u8..4,
        limit in 0i64..8,
    ) {
        let db = db();
        db.create_vector_index("p", IndexTarget::Label("P"), "at", 2, VectorMetric::Euclidean)
            .unwrap();
        for (at, (x, y, group)) in points.iter().enumerate() {
            run(
                &db,
                &format!("INSERT (:P {{at: [{x}, {y}], group: {group}, name: 'p{at}'}})"),
            );
        }
        let (x, y) = query;
        let expected = run(
            &db,
            &format!(
                "CALL db.index.vector.queryNodes('p', [{x}, {y}], 1000) YIELD node, score \
                 WHERE node.group <> {keep} RETURN node.name, score LIMIT {limit}"
            ),
        );
        let found = run(
            &db,
            &format!(
                "MATCH (n) SEARCH n IN (VECTOR INDEX p FOR [{x}, {y}] \
                 WHERE n.group <> {keep} LIMIT {limit}) SCORE AS score \
                 RETURN n.name, score"
            ),
        );
        prop_assert_eq!(found, expected);
    }
}
