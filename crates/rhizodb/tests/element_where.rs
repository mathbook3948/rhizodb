mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::SyntaxErrorKind;
use support::*;

fn people() -> Database {
    let db = db();
    run(
        &db,
        "CREATE (andy:Person {name: 'Andy', age: 36}), (peter:Person {name: 'Peter', age: 35}), \
         (lisa:Person {name: 'Lisa', age: 30}), (tim:Person {name: 'Timothy', age: 38}), \
         (andy)-[:KNOWS {since: 2010}]->(peter), (andy)-[:KNOWS {since: 2012}]->(tim), \
         (peter)-[:KNOWS {since: 2005}]->(lisa)",
    );
    db
}

fn names(db: &Database, query: &str) -> Vec<rhizodb::Value> {
    run(db, query)
        .into_iter()
        .map(|row| row[0].clone())
        .collect()
}

#[test]
fn a_where_inside_a_node_pattern_filters_the_match() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "WITH 35 AS minAge \
             MATCH (a:Person WHERE a.name = 'Andy')-[:KNOWS]->(b:Person WHERE b.age > minAge) \
             RETURN b.name AS name"
        ),
        [string("Timothy")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (b WHERE b.age < 36) WHERE b.age > 30 RETURN b.name AS name"
        ),
        [string("Peter")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person {name: 'Andy'}) OPTIONAL MATCH (a)-->(b WHERE b.age > 100) \
             RETURN b AS b"
        ),
        [rhizodb::Value::Null]
    );
}

#[test]
fn a_where_inside_a_relationship_pattern_filters_the_match() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "WITH 2011 AS minYear MATCH (a:Person)-[r:KNOWS WHERE r.since < minYear]->(b:Person) \
             RETURN b.name AS name ORDER BY name"
        ),
        [string("Lisa"), string("Peter")]
    );
}

#[test]
fn a_where_inside_a_quantified_relationship_holds_for_each_relationship() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "MATCH p = (a:Person {name: 'Andy'})-[r:KNOWS WHERE r.since < 2011]->{1,4}(:Person) \
             RETURN [n IN nodes(p) | n.name] AS path ORDER BY size(path)"
        ),
        [
            list([string("Andy"), string("Peter")]),
            list([string("Andy"), string("Peter"), string("Lisa")]),
        ]
    );
    assert_eq!(
        error_kind(
            &db,
            "MATCH (a)-[r:KNOWS*1..4 WHERE r.since < 2011]->(b) RETURN b"
        ),
        ErrorKind::Syntax(SyntaxErrorKind::InvalidRelationshipPattern)
    );
    assert_eq!(
        error_kind(
            &db,
            "WITH 1 AS x MATCH (a)-[:KNOWS WHERE x > 0]->{1,4}(b) RETURN b"
        ),
        ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature)
    );
}

#[test]
fn comprehensions_and_subqueries_take_a_where_inside_their_patterns() {
    let db = people();
    assert_eq!(
        single(
            &db,
            "MATCH (a:Person {name: 'Andy'}) \
             RETURN [(a)-->(b WHERE b.age > 35) | b.name] AS friends"
        ),
        list([string("Timothy")])
    );
    assert_eq!(
        single(
            &db,
            "MATCH (a:Person {name: 'Andy'}) \
             RETURN [(a)-[r:KNOWS WHERE r.since < 2011]->(b) | r.since] AS years"
        ),
        list([int(2010)])
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person) WHERE EXISTS { (a)-->(b WHERE b.age < 31) } RETURN a.name AS name"
        ),
        [string("Peter")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person) WHERE COUNT { (a)-[r WHERE r.since > 2000]->() } = 2 \
             RETURN a.name AS name"
        ),
        [string("Andy")]
    );
}

#[test]
fn a_where_inside_an_element_reads_only_that_element_and_earlier_variables() {
    let db = people();
    assert_eq!(
        error_kind(
            &db,
            "MATCH (a:Person)-[:KNOWS]->(b WHERE b.age > a.age) RETURN b"
        ),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        error_kind(&db, "MATCH (a WHERE b.age > 1), (b) RETURN a"),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person {name: 'Andy'}) MATCH (a)-->(b WHERE b.age > a.age) \
             RETURN b.name AS name"
        ),
        [string("Timothy")]
    );
}

#[test]
fn a_where_inside_an_element_is_refused_where_it_cannot_apply() {
    let db = people();
    for query in [
        "CREATE (n:Person WHERE n.age > 1)",
        "MERGE (n:Person WHERE n.age > 1)",
        "MATCH (n {age: 36} WHERE n.age > 1) RETURN n",
    ] {
        assert!(
            matches!(error_kind(&db, query), ErrorKind::Syntax(_)),
            "{query}"
        );
    }
    assert_eq!(
        error_kind(
            &db,
            "MATCH p = ANY SHORTEST (a {name: 'Andy'})-[:KNOWS]->+(b WHERE b.age < 31) RETURN p"
        ),
        ErrorKind::Syntax(SyntaxErrorKind::UnsupportedFeature)
    );
}

#[test]
fn an_index_serves_a_where_inside_a_node_pattern() {
    let db = people();
    db.create_property_index("by_name", rhizodb::IndexTarget::Label("Person"), "name")
        .unwrap();
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person WHERE a.name = 'Lisa') RETURN a.age AS age"
        ),
        [int(30)]
    );
    let plan = run(
        &db,
        "EXPLAIN MATCH (a:Person WHERE a.name = 'Lisa') RETURN a.age",
    );
    assert!(format!("{plan:?}").contains("index seek"), "{plan:?}");
}

#[test]
fn pattern_predicates_and_nested_patterns_take_a_where_inside_elements() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person), (b:Person) WHERE (a)-->(b WHERE b.age > 36) RETURN a.name AS name"
        ),
        [string("Andy")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a WHERE (a)-->(:Person {name: 'Lisa'})) RETURN a.name AS name"
        ),
        [string("Peter")]
    );
    assert_eq!(
        single(
            &db,
            "MATCH (a:Person {name: 'Andy'}) \
             RETURN [(a)-->(b WHERE b:Person|Robot) | b.name] AS friends"
        ),
        list([string("Peter"), string("Timothy")])
    );
    assert_eq!(
        names(
            &db,
            "WITH 1 AS x MATCH (WHERE x > 0 AND false) RETURN 1 AS one"
        ),
        Vec::<rhizodb::Value>::new()
    );
}

#[test]
fn element_filters_follow_directions_optional_rows_and_zero_hops() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "MATCH (b:Person {name: 'Peter'})<-[r WHERE r.since = 2010]-(a) RETURN a.name AS name"
        ),
        [string("Andy")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (b:Person {name: 'Peter'})-[r WHERE r.since < 2011]-(a) \
             RETURN a.name AS name ORDER BY name"
        ),
        [string("Andy"), string("Lisa")]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person {name: 'Lisa'}) OPTIONAL MATCH (a)-[r WHERE r.since > 0]->(b) \
             RETURN b AS b"
        ),
        [rhizodb::Value::Null]
    );
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person {name: 'Lisa'})-[r WHERE r.since > 3000]->{0,2}(b) \
             RETURN b.name AS name"
        ),
        [string("Lisa")]
    );
}

#[test]
fn element_filters_cannot_aggregate_or_read_their_path() {
    let db = people();
    assert_eq!(
        error_kind(
            &db,
            "MATCH (a:Person) RETURN a.name, [(a)-->(b WHERE b.age < count(*)) | b] AS l"
        ),
        ErrorKind::InvalidAggregation
    );
    assert_eq!(
        error_kind(&db, "MATCH p = (a WHERE length(p) > 0) RETURN a"),
        ErrorKind::UndefinedVariable
    );
    assert!(matches!(
        error_kind(
            &db,
            "MATCH (a)-[r {since: 1} WHERE r.since > 0]->(b) RETURN a"
        ),
        ErrorKind::Syntax(_)
    ));
    assert!(matches!(
        error_kind(
            &db,
            "MATCH (a) MERGE (a)-[:K]->(b WHERE b.age > 1) RETURN a"
        ),
        ErrorKind::Syntax(_)
    ));
}

#[test]
fn a_subquery_imports_a_variable_that_only_an_element_filter_reads() {
    let db = people();
    assert_eq!(
        names(
            &db,
            "WITH 35 AS minAge CALL (*) { MATCH (b:Person WHERE b.age > minAge) RETURN b.name AS name } \
             RETURN name ORDER BY name"
        ),
        [string("Andy"), string("Timothy")]
    );
}

#[test]
fn the_first_failing_condition_of_a_match_is_the_one_that_surfaces() {
    let db = people();
    let overflow = |of: &str| format!("9223372036854775807 + {of} > 0");
    let division = |of: &str| format!("1 / ({of} - {of}) = 1");
    for (text, kind) in [
        (
            format!(
                "MATCH (a:Person WHERE {}) WHERE {} RETURN a.name",
                overflow("a.age"),
                division("a.age")
            ),
            ErrorKind::DivisionByZero,
        ),
        (
            format!(
                "MATCH (a:Person WHERE {}) WHERE {} RETURN a.name",
                division("a.age"),
                overflow("a.age")
            ),
            ErrorKind::IntegerOverflow,
        ),
        (
            format!(
                "MATCH (a:Person)-[r WHERE {}]->(b WHERE {}) RETURN a.name",
                overflow("r.since"),
                division("b.age")
            ),
            ErrorKind::DivisionByZero,
        ),
        (
            format!(
                "MATCH (a:Person)-[r WHERE {}]->(b WHERE {}) RETURN a.name",
                division("r.since"),
                overflow("b.age")
            ),
            ErrorKind::IntegerOverflow,
        ),
        (
            format!(
                "MATCH (a:Person) RETURN [(a)-[r WHERE {}]->(b WHERE {}) | 1]",
                division("r.since"),
                overflow("b.age")
            ),
            ErrorKind::IntegerOverflow,
        ),
    ] {
        assert_eq!(error_kind(&db, &text), kind, "{text}");
    }
    assert_eq!(
        names(
            &db,
            "MATCH (a:Person WHERE a.age > 30)-[r:KNOWS WHERE r.since > 2000]->(b WHERE b.age > 30) \
             WHERE a.name <> b.name AND r.since < 2011 RETURN b.name ORDER BY b.name"
        ),
        [string("Peter")]
    );
}
