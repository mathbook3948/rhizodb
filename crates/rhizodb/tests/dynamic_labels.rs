mod support;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::Parameters;
use rhizodb::Value;
use support::*;

fn with(db: &Database, query: &str, parameters: &Parameters) -> Vec<Vec<Value>> {
    match db.execute(query, parameters) {
        Ok(result) => result.rows().to_vec(),
        Err(error) => panic!("{query}: {error} ({:?})", error.kind()),
    }
}

fn kind_with(db: &Database, query: &str, parameters: &Parameters) -> ErrorKind {
    match db.execute(query, parameters) {
        Ok(result) => panic!("{query} succeeded with {:?}", result.rows()),
        Err(error) => error.kind(),
    }
}

fn names(items: &[&str]) -> Value {
    list(items.iter().map(|item| string(item)))
}

fn labeled() -> Database {
    let db = db();
    run(
        &db,
        "INSERT (:A {k: 1}), (:B {k: 2}), (:A:B {k: 3}), (:C {k: 4}), ({k: 5}), \
         (:A {k: 6})",
    );
    db
}

#[test]
fn a_dynamic_label_matches_as_the_labels_it_names_would() {
    let db = labeled();
    let parameters = Parameters::new()
        .with("a", "A")
        .with("ab", names(&["A", "B"]))
        .with("none", names(&[]))
        .with("missing", "Missing");
    for (pattern, expected) in [
        ("(n:$($a))", &[1, 3, 6][..]),
        ("(n:$all($ab))", &[3]),
        ("(n:$($ab))", &[3]),
        ("(n:$any($ab))", &[1, 2, 3, 6]),
        ("(n:$any($none))", &[]),
        ("(n:$all($none))", &[1, 2, 3, 4, 5, 6]),
        ("(n:$($missing))", &[]),
        ("(n:!$($a))", &[2, 4, 5]),
        ("(n:$($a)&!B)", &[1, 6]),
        ("(n:$($missing)|C)", &[4]),
        ("(n:B:$($a))", &[3]),
        ("(n IS $any(['B', 'C']))", &[2, 3, 4]),
        ("(n:$('A'))", &[1, 3, 6]),
    ] {
        let query = format!("MATCH {pattern} RETURN n.k ORDER BY n.k");
        assert_eq!(ints(&with(&db, &query, &parameters)), expected, "{pattern}");
        if pattern.contains(" IS ") {
            continue;
        }
        let test = &pattern[2..pattern.len() - 1];
        let filtered = format!("MATCH (n) WHERE n{test} RETURN n.k ORDER BY n.k");
        assert_eq!(
            ints(&with(&db, &filtered, &parameters)),
            expected,
            "{filtered}"
        );
    }
}

#[test]
fn a_dynamic_label_may_read_the_row_and_any_variable_bound_before_its_clause() {
    let db = labeled();
    assert_eq!(
        ints(&run(
            &db,
            "UNWIND ['A', 'C'] AS label MATCH (n:$(label)) RETURN n.k ORDER BY n.k"
        )),
        [1, 3, 4, 6]
    );
    run(&db, "INSERT (:Kind {name: 'B'})");
    assert_eq!(
        ints(&run(
            &db,
            "MATCH (kind:Kind) MATCH (n:$(kind.name)) RETURN n.k ORDER BY n.k"
        )),
        [2, 3]
    );
    assert_eq!(
        error_kind(&db, "MATCH (kind:Kind), (n:$(kind.name)) RETURN n.k"),
        ErrorKind::UndefinedVariable
    );
    assert_eq!(
        error_kind(&db, "MATCH (a)-[:$(a.name)]->(b) RETURN b"),
        ErrorKind::UndefinedVariable
    );
}

#[test]
fn a_dynamic_type_matches_relationships_in_every_kind_of_hop() {
    let db = db();
    run(
        &db,
        "CREATE (a:P {k: 1})-[:KNOWS]->(b:P {k: 2})-[:LIKES]->(c:P {k: 3})-[:KNOWS]->(a)",
    );
    let parameters = Parameters::new()
        .with("knows", "KNOWS")
        .with("both", names(&["KNOWS", "LIKES"]));
    for (query, expected) in [
        ("MATCH (a)-[:$($knows)]->(b) RETURN a.k", &[1, 3][..]),
        ("MATCH (a)-[:$any($both)]->(b) RETURN a.k", &[1, 2, 3]),
        ("MATCH (a)-[:$all($both)]->(b) RETURN a.k", &[]),
        (
            "MATCH (a)-[:$(['LIKES'])|KNOWS]->(b) RETURN a.k",
            &[1, 2, 3],
        ),
        ("MATCH (a {k: 1})-[:$($knows)*1..3]->(b) RETURN b.k", &[2]),
        (
            "MATCH (a {k: 1})-[:$any($both)*1..3]->(b) RETURN b.k",
            &[1, 2, 3],
        ),
        (
            "MATCH p = ANY SHORTEST (a {k: 1})-[:$any($both)]->+(b {k: 3}) RETURN length(p)",
            &[2],
        ),
        (
            "MATCH (a) WHERE EXISTS { (a)-[:$($knows)]->() } RETURN a.k",
            &[1, 3],
        ),
        (
            "MATCH (a) RETURN size([(a)-[:$any($both)]->(b) | b]) AS n",
            &[1, 1, 1],
        ),
        ("MATCH (a)-[r]->() WHERE r:$($knows) RETURN a.k", &[1, 3]),
        (
            "MATCH (a:P) OPTIONAL MATCH (a)-[:$('LIKES')]->(b) RETURN coalesce(b.k, 0)",
            &[0, 0, 3],
        ),
    ] {
        let mut found = ints(&with(&db, query, &parameters));
        found.sort_unstable();
        assert_eq!(found, expected, "{query}");
    }
}

#[test]
fn create_and_merge_give_the_labels_and_type_a_dynamic_label_names() {
    let db = db();
    let parameters = Parameters::new()
        .with("label", "Person")
        .with("more", names(&["A", "B"]))
        .with("type", "KNOWS");
    assert_eq!(
        with(
            &db,
            "CREATE (n:$($label):$($more) {k: 1}) RETURN labels(n)",
            &parameters
        ),
        [[names(&["A", "B", "Person"])]]
    );
    assert_eq!(
        with(
            &db,
            "MATCH (a {k: 1}) CREATE (a)-[r:$($type)]->(:$(['Thing']) {k: 2}) RETURN type(r)",
            &parameters
        ),
        [[string("KNOWS")]]
    );
    let rows = list(
        [("Cat", 1), ("Dog", 2), ("Cat", 1), ("Cat", 3)]
            .into_iter()
            .map(|(label, id)| map(&[("label", string(label)), ("id", int(id))])),
    );
    let merged = Parameters::new().with("rows", rows);
    assert_eq!(
        ints(&with(
            &db,
            "UNWIND $rows AS row MERGE (n:$(row.label) {id: row.id}) RETURN n.id",
            &merged
        )),
        [1, 2, 1, 3]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (n:Cat|Dog) RETURN labels(n), n.id ORDER BY n.id"
        ),
        [
            vec![names(&["Cat"]), int(1)],
            vec![names(&["Dog"]), int(2)],
            vec![names(&["Cat"]), int(3)],
        ]
    );
    assert_eq!(
        single(
            &db,
            "UNWIND ['R', 'S', 'R'] AS t MATCH (a:Cat {id: 1}), (b:Dog) \
             MERGE (a)-[:$(t)]->(b) RETURN count(*)"
        ),
        int(3)
    );
    assert_eq!(
        run(
            &db,
            "MATCH (:Cat)-[r]->(:Dog) RETURN type(r) ORDER BY type(r)"
        ),
        [[string("R")], [string("S")]]
    );
}

#[test]
fn a_relationship_to_create_needs_a_dynamic_type_of_exactly_one_name() {
    let db = db();
    run(&db, "CREATE (:A), (:B)");
    let parameters = Parameters::new()
        .with("two", names(&["R", "S"]))
        .with("none", names(&[]));
    for query in [
        "MATCH (a:A), (b:B) CREATE (a)-[:$($two)]->(b)",
        "MATCH (a:A), (b:B) CREATE (a)-[:$($none)]->(b)",
        "MATCH (a:A), (b:B) MERGE (a)-[:$($two)]->(b)",
    ] {
        assert_eq!(
            kind_with(&db, query, &parameters),
            ErrorKind::NoSingleRelationshipType,
            "{query}"
        );
    }
    assert_eq!(
        error_kind(&db, "CREATE (:A)-[:$any(['R'])]->(:B)"),
        ErrorKind::NoSingleRelationshipType
    );
    assert_eq!(
        error_kind(&db, "CREATE (:$any(['A']))"),
        ErrorKind::NoLabelSet
    );
    assert_eq!(
        error_kind(&db, "MATCH (n:A) SET n:$any(['B'])"),
        ErrorKind::NoLabelSet
    );
}

#[test]
fn set_and_remove_take_dynamic_labels_from_the_row() {
    let db = db();
    run(&db, "CREATE (:Item {kind: 'Book', tags: ['Old', 'Rare']})");
    run(&db, "MATCH (n:Item) SET n:$(n.kind):$(n.tags)");
    assert_eq!(
        single(&db, "MATCH (n:Item) RETURN labels(n)"),
        names(&["Book", "Item", "Old", "Rare"])
    );
    run(
        &db,
        "MATCH (n:Item) REMOVE n:$(n.tags[0]), n:$(['Missing'])",
    );
    assert_eq!(
        single(&db, "MATCH (n:Item) RETURN labels(n)"),
        names(&["Book", "Item", "Rare"])
    );
}

#[test]
fn a_dynamic_label_that_is_not_a_string_or_a_list_of_strings_fails() {
    let db = labeled();
    assert_eq!(
        error_kind(&db, "MATCH (n:$(1)) RETURN n"),
        ErrorKind::InvalidArgumentType
    );
    for value in [
        Value::Null,
        int(1),
        list([string("A"), int(1)]),
        list([string("A"), Value::Null]),
    ] {
        let parameters = Parameters::new().with("label", value.clone());
        for query in [
            "MATCH (n:$($label)) RETURN n",
            "MATCH (n) WHERE n:$any($label) RETURN n",
            "MATCH (n:A|$($label)) RETURN n",
            "MATCH (n:A) WHERE n:A|$($label) RETURN n",
            "MATCH (n:C) SET n:$($label)",
            "CREATE (:$($label))",
        ] {
            assert_eq!(
                kind_with(&db, query, &parameters),
                ErrorKind::TypeMismatch,
                "{query} with {value:?}"
            );
        }
    }
    let parameters = Parameters::new().with("label", Value::Null);
    assert_eq!(
        with(
            &db,
            "OPTIONAL MATCH (n:Missing) RETURN n:$($label)",
            &parameters
        ),
        [[Value::Null]]
    );
}

#[test]
fn a_dynamic_start_label_starts_from_its_label_scan_or_index() {
    let db = db();
    db.create_property_index("item_id", IndexTarget::Label("Item"), "id")
        .unwrap();
    run(
        &db,
        "UNWIND range(1, 50) AS i CREATE (:Item {id: i}), (:Other {id: i})",
    );
    let parameters = Parameters::new().with("label", "Item").with("id", 7);
    let explained = |query: &str| -> String {
        let rows = with(&db, &format!("EXPLAIN {query}"), &parameters);
        rows.iter()
            .filter_map(|row| row.get(2).and_then(Value::as_str).map(str::to_owned))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let seek = "MATCH (n:$($label) {id: $id}) RETURN n.id";
    assert!(
        explained(seek).contains("index seek :Item(id)"),
        "{}",
        explained(seek)
    );
    assert_eq!(ints(&with(&db, seek, &parameters)), [7]);
    let scan = "MATCH (n:$($label)) RETURN count(n)";
    assert!(
        explained(scan).contains("label scan :Item"),
        "{}",
        explained(scan)
    );
    assert_eq!(ints(&with(&db, scan, &parameters)), [50]);
    let by_row = "UNWIND ['Item', 'Other'] AS label MATCH (n:$(label) {id: $id}) RETURN n.id";
    assert!(
        explained(by_row).contains("a dynamic label reads from each row"),
        "{}",
        explained(by_row)
    );
    assert_eq!(ints(&with(&db, by_row, &parameters)), [7, 7]);
}

#[test]
fn a_dynamic_label_reads_the_same_on_one_thread_and_many() {
    let serial = db();
    let parallel = parallel_options().in_memory().unwrap();
    for db in [&serial, &parallel] {
        run(
            db,
            "UNWIND range(1, 300) AS i \
             CREATE (n:N {i: i}) WITH n, i WHERE i % 3 = 0 SET n:Third",
        );
    }
    let parameters = Parameters::new().with("label", "Third");
    for query in [
        "MATCH (n:$($label)) RETURN count(n)",
        "MATCH (n:N&!$($label)) RETURN sum(n.i)",
        "MATCH (n) WHERE n:$any([$label, 'Missing']) RETURN max(n.i)",
    ] {
        assert_eq!(
            with(&serial, query, &parameters),
            with(&parallel, query, &parameters),
            "{query}"
        );
    }
}

#[test]
fn a_query_with_a_dynamic_label_runs_with_other_values_from_one_plan() {
    let db = labeled();
    let query = "MATCH (n:$($label)) RETURN n.k ORDER BY n.k";
    for (label, expected) in [("A", &[1, 3, 6][..]), ("B", &[2, 3]), ("C", &[4])] {
        let parameters = Parameters::new().with("label", label);
        assert_eq!(ints(&with(&db, query, &parameters)), expected, "{label}");
    }
}
