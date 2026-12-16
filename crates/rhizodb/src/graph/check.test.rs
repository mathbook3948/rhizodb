use super::*;
use crate::graph::Graph;
use crate::graph::IndexTarget;
use crate::graph::VectorMetric;
use crate::storage::Storage;
use crate::storage::WriteTransaction;
use crate::storage::test_engine;
use crate::storage::test_engine::TestStorage;
use crate::test_scale;

struct Rng(u64);

impl Rng {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % bound.max(1)
    }
}

const TABLES: [Table; 15] = [
    Table::Metadata,
    Table::TokenByName,
    Table::TokenById,
    Table::Indexes,
    Table::KeywordPostings,
    Table::KeywordDocuments,
    Table::KeywordTotals,
    Table::Vectors,
    Table::PropertyEntries,
    Table::NodeChunks,
    Table::LabelSets,
    Table::LabelSetByTokens,
    Table::NodeColumns,
    Table::Adjacency,
    Table::RelationshipChunks,
];

fn run(graph: &Graph<TestStorage>, query: &str) {
    crate::query::execute(
        graph,
        &crate::query::Statements::default(),
        query,
        &crate::result::Parameters::new(),
    )
    .unwrap_or_else(|error| panic!("{query}: {error}"));
}

fn random_graph(rng: &mut Rng, nodes: u64) -> Graph<TestStorage> {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    write
        .create_property_index("by_k", IndexTarget::Label("A"), "k")
        .unwrap();
    write
        .create_property_index("rel_k", IndexTarget::RelationshipType("R"), "k")
        .unwrap();
    write
        .create_unique_index("by_n", IndexTarget::Label("A"), "n")
        .unwrap();
    write
        .create_keyword_index("words", IndexTarget::Label("B"), &["text"])
        .unwrap();
    write
        .create_keyword_index("rel_words", IndexTarget::RelationshipType("S"), &["text"])
        .unwrap();
    write
        .create_vector_index(
            "points",
            IndexTarget::Label("A"),
            "at",
            2,
            VectorMetric::Euclidean,
        )
        .unwrap();
    write.commit().unwrap();
    let words = ["alpha", "beta", "gamma", "delta"];
    for node in 0..nodes {
        let labels = ["A", "B", "A:B", "C", "A:C"][rng.below(5) as usize];
        let text = format!(
            "{} {}",
            words[rng.below(4) as usize],
            words[rng.below(4) as usize]
        );
        run(
            &graph,
            &format!(
                "CREATE (:{labels} {{k: {}, text: '{text}', at: [{}.0, 1.0], n: {node}}})",
                rng.below(7),
                rng.below(5)
            ),
        );
    }
    for _ in 0..nodes {
        let rel_type = ["R", "S", "T"][rng.below(3) as usize];
        run(
            &graph,
            &format!(
                "MATCH (a {{n: {}}}), (b {{n: {}}}) CREATE (a)-[:{rel_type} {{k: {}, text: '{}'}}]->(b)",
                rng.below(nodes),
                rng.below(nodes),
                rng.below(5),
                words[rng.below(4) as usize]
            ),
        );
    }
    run(
        &graph,
        &format!("MATCH (n) WHERE n.n % 5 = {} DETACH DELETE n", rng.below(5)),
    );
    graph
}

fn damage(graph: &Graph<TestStorage>, rng: &mut Rng) -> String {
    let table = TABLES[rng.below(TABLES.len() as u64) as usize];
    let mut write = graph.storage().begin_write().unwrap();
    let entries = write.scan_prefix(table, &[]).unwrap();
    let what = if entries.is_empty() {
        let key = vec![rng.below(256) as u8; 1 + rng.below(12) as usize];
        write.put(table, &key, &[rng.below(256) as u8]).unwrap();
        format!("put a stray entry into the empty {table:?}")
    } else {
        let (key, value) = entries[rng.below(entries.len() as u64) as usize].clone();
        match rng.below(6) {
            0 => {
                write.delete(table, &key).unwrap();
                format!("deleted {table:?} {key:?}")
            }
            1 => {
                let mut value = value.clone();
                if value.is_empty() {
                    value.push(1);
                } else {
                    let at = rng.below(value.len() as u64) as usize;
                    value[at] ^= 1 << rng.below(8);
                }
                write.put(table, &key, &value).unwrap();
                format!("flipped a bit of {table:?} {key:?}")
            }
            2 => {
                let mut moved = key.clone();
                let at = rng.below(moved.len() as u64) as usize;
                moved[at] = moved[at].wrapping_add(1 + rng.below(3) as u8);
                write.delete(table, &key).unwrap();
                write.put(table, &moved, &value).unwrap();
                format!("moved {table:?} {key:?} to {moved:?}")
            }
            3 => {
                let (other, _) = entries[rng.below(entries.len() as u64) as usize].clone();
                write.put(table, &other, &value).unwrap();
                format!("copied {table:?} {key:?} over {other:?}")
            }
            4 => {
                let keep = rng.below(value.len() as u64 + 1) as usize;
                write.put(table, &key, &value[..keep]).unwrap();
                format!("cut {table:?} {key:?} to {keep} bytes")
            }
            _ => {
                let mut copied = key.clone();
                let last = copied.len() - 1;
                copied[last] = copied[last].wrapping_add(1);
                write.put(table, &copied, &value).unwrap();
                format!("duplicated {table:?} {key:?} at {copied:?}")
            }
        }
    };
    write.commit().unwrap();
    what
}

fn listed(violations: &[IntegrityViolation]) -> Vec<String> {
    let mut listed: Vec<String> = violations
        .iter()
        .map(|violation| format!("{violation:?}"))
        .collect();
    listed.sort();
    listed
}

#[test]
fn the_bounded_check_reports_what_the_integrity_check_reports_on_randomly_damaged_graphs() {
    let seed = test_scale::seed();
    let mut caught = 0;
    for case in 0..u64::from(test_scale::cases(24)) {
        let mut rng = Rng(seed ^ (case + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let nodes = 20 + rng.below(40);
        let graph = random_graph(&mut rng, nodes);
        let read = graph.read().unwrap();
        assert_eq!(
            listed(&read.check_bounded().unwrap().0),
            Vec::<String>::new()
        );
        drop(read);
        let mut done = Vec::new();
        for _ in 0..1 + rng.below(3) {
            done.push(damage(&graph, &mut rng));
        }
        let read = graph.read().unwrap();
        let bounded = listed(&read.check_bounded().unwrap().0);
        let reference = listed(&read.check_integrity().unwrap());
        assert_eq!(bounded, reference, "seed {seed} case {case}: {done:?}");
        caught += usize::from(!reference.is_empty());
    }
    assert!(caught > 0);
}

#[test]
fn the_bounded_check_holds_no_more_parts_however_large_the_graph() {
    let mut rng = Rng(7);
    let mut peaks = Vec::new();
    for nodes in [300, 3000] {
        let graph = random_graph(&mut rng, nodes);
        let (violations, peak) = graph.read().unwrap().check_bounded().unwrap();
        assert_eq!(violations, Vec::new());
        assert!(peak <= HELD_PARTS, "{nodes} nodes held {peak} parts");
        peaks.push(peak);
    }
    assert!(peaks[1] <= HELD_PARTS, "{peaks:?}");
}

#[test]
fn the_bounded_check_counts_a_hubs_edges_beyond_the_parts_it_holds() {
    let hub = HELD_LOOKUPS + 2 * meta::SLOTS;
    let others = HELD_IRREGULAR + 8;
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    run(
        &graph,
        &format!(
            "INSERT (h:Hub), (l:Leaf) WITH h, l UNWIND range(1, {hub}) AS i INSERT (h)-[:R]->(l)"
        ),
    );
    run(
        &graph,
        &format!(
            "UNWIND range(1, {}) AS i INSERT (:P)",
            others * adjacency::SEGMENT_SLOTS
        ),
    );
    run(
        &graph,
        &format!(
            "MATCH (a:P) WHERE id(a) % {} = 0 INSERT (a)-[:S]->(a)",
            adjacency::SEGMENT_SLOTS
        ),
    );
    let mut write = graph.storage().begin_write().unwrap();
    let mut damaged = BTreeSet::new();
    for (key, mut value) in write.scan_prefix(Table::Adjacency, &[]).unwrap() {
        let Ok((id, adjacency::Entry::Part { .. })) = adjacency::parse_key(&key) else {
            continue;
        };
        if (id.group, id.segment) == (0, 0) || !damaged.insert(id) {
            continue;
        }
        let last = value.len() - 1;
        value[last] ^= 0x10;
        write.put(Table::Adjacency, &key, &value).unwrap();
    }
    write.commit().unwrap();
    assert!(damaged.len() > HELD_IRREGULAR);
    let (violations, peak) = graph.read().unwrap().check_bounded().unwrap();
    assert!(!violations.is_empty());
    assert!(peak >= hub, "a hub of {hub} edges held {peak} parts");
    assert!(
        peak <= HELD_PARTS + hub,
        "a hub of {hub} edges held {peak} parts"
    );
}

#[test]
fn the_bounded_check_reads_a_hubs_slot_once_for_all_its_relationships() {
    let hub = 4 * HELD_LOOKUPS;
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    run(
        &graph,
        &format!(
            "INSERT (h:Hub), (l:Leaf) WITH h, l UNWIND range(1, {hub}) AS i INSERT (h)-[:R]->(l)"
        ),
    );
    READ_SLOTS.with(|read| read.set(0));
    let (violations, _) = graph.read().unwrap().check_bounded().unwrap();
    assert_eq!(violations, Vec::new());
    let read_slots = READ_SLOTS.with(std::cell::Cell::get);
    assert!(
        read_slots <= 2 * hub / HELD_LOOKUPS,
        "{read_slots} slots read for a hub of {hub}"
    );
}

#[test]
fn the_bounded_check_reads_each_slot_once_when_two_hubs_of_one_segment_interleave() {
    let edges = meta::SLOTS / 2;
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    run(
        &graph,
        &format!(
            "INSERT (a:Hub), (b:Hub), (l:Leaf) WITH a, b, l UNWIND range(1, {edges}) AS i \
             INSERT (a)-[:R]->(l), (b)-[:R]->(l)"
        ),
    );
    READ_SLOTS.with(|read| read.set(0));
    let (violations, _) = graph.read().unwrap().check_bounded().unwrap();
    assert_eq!(violations, Vec::new());
    let read_slots = READ_SLOTS.with(std::cell::Cell::get);
    assert!(
        read_slots <= 8,
        "{read_slots} slots read for two hubs of {edges} edges each"
    );
}

#[test]
fn the_bounded_check_decodes_each_chunk_once_per_batch_of_edges_in_any_order() {
    const NODES: u64 = 100;
    const RELATIONSHIPS: u64 = 4000;
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    write
        .create_property_index("by_i", IndexTarget::Label("P"), "i")
        .unwrap();
    write.commit().unwrap();
    run(
        &graph,
        &format!("UNWIND range(0, {}) AS i INSERT (:P {{i: i}})", NODES - 1),
    );
    run(
        &graph,
        &format!(
            "UNWIND range(0, {}) AS i MATCH (a:P {{i: i % {NODES}}}), \
             (b:P {{i: (i * 7) % {NODES}}}) INSERT (a)-[:R]->(b)",
            RELATIONSHIPS - 1
        ),
    );
    let chunks = RELATIONSHIPS.div_ceil(relationships::CHUNK_SLOTS as u64) as usize;
    assert!(chunks > HELD_CHUNKS);
    DECODED_CHUNKS.with(|decoded| decoded.set(0));
    let (violations, _) = graph.read().unwrap().check_bounded().unwrap();
    assert_eq!(violations, Vec::new());
    let batches = (2 * RELATIONSHIPS as usize).div_ceil(HELD_EDGES);
    let decoded = DECODED_CHUNKS.with(std::cell::Cell::get);
    assert!(
        decoded <= (1 + batches) * chunks,
        "{decoded} chunk decodes for {chunks} chunks"
    );
}

fn scattered_relationships(nodes: u64, relationships: u64) -> Graph<TestStorage> {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    write
        .create_property_index("by_i", IndexTarget::Label("P"), "i")
        .unwrap();
    write.commit().unwrap();
    run(
        &graph,
        &format!("UNWIND range(0, {}) AS i INSERT (:P {{i: i}})", nodes - 1),
    );
    run(
        &graph,
        &format!(
            "UNWIND range(0, {}) AS i MATCH (a:P {{i: (i * 7919) % {nodes}}}), \
             (b:P {{i: (i * 104729 + 13) % {nodes}}}) INSERT (a)-[:R]->(b)",
            relationships - 1
        ),
    );
    graph
}

#[test]
fn the_bounded_check_loads_each_groups_live_slots_once_and_one_slot_per_adjacency_lookup() {
    let groups = HELD_GROUPS + 1;
    let relationships = (3 * HELD_LOOKUPS / 4) as u64;
    let graph = scattered_relationships((groups * meta::SLOTS) as u64, relationships);
    for counter in [&LOADED_GROUPS, &LOADED_LIVE, &LOADED_SEGMENTS, &READ_SLOTS] {
        counter.with(|count| count.set(0));
    }
    let (violations, _) = graph.read().unwrap().check_bounded().unwrap();
    assert_eq!(violations, Vec::new());
    let loaded_groups = LOADED_GROUPS.with(std::cell::Cell::get);
    let loaded_live = LOADED_LIVE.with(std::cell::Cell::get);
    assert!(
        loaded_groups + loaded_live <= 2 * groups,
        "{loaded_groups} groups and {loaded_live} live slots loaded for {groups} groups"
    );
    assert_eq!(LOADED_SEGMENTS.with(std::cell::Cell::get), 0);
    let read_slots = READ_SLOTS.with(std::cell::Cell::get);
    assert!(
        read_slots > 0 && read_slots <= 2 * relationships as usize,
        "{read_slots} slots read for {relationships} relationships"
    );
}

#[test]
fn the_bounded_check_reports_what_the_integrity_check_reports_with_few_or_many_damaged_segments() {
    for damaged in [3, HELD_IRREGULAR + 20] {
        let graph = scattered_relationships(2000, 3000);
        let mut write = graph.storage().begin_write().unwrap();
        let mut seen = BTreeSet::new();
        for (key, value) in write.scan_prefix(Table::Adjacency, &[]).unwrap() {
            let Ok((id, adjacency::Entry::Part { .. })) = adjacency::parse_key(&key) else {
                continue;
            };
            if seen.len() == damaged || !seen.insert(id) {
                continue;
            }
            let mut value = value;
            let last = value.len() - 1;
            value[last] ^= 0x10;
            write.put(Table::Adjacency, &key, &value).unwrap();
        }
        let (key, _) = write
            .scan_prefix(Table::Adjacency, &[])
            .unwrap()
            .into_iter()
            .find(|(key, _)| adjacency::parse_key(key).is_ok_and(|(id, _)| !seen.contains(&id)))
            .unwrap();
        let mut stray = key[..adjacency::TYPED_PREFIX].to_vec();
        stray.extend_from_slice(&[1, 0xee, 0xee, 0xee, 0xee]);
        write.put(Table::Adjacency, &stray, &[1]).unwrap();
        write.commit().unwrap();
        assert_eq!(seen.len(), damaged);
        let read = graph.read().unwrap();
        let bounded = listed(&read.check_bounded().unwrap().0);
        let reference = listed(&read.check_integrity().unwrap());
        assert!(!reference.is_empty());
        assert_eq!(bounded, reference, "{damaged} damaged segments");
    }
}

#[test]
fn a_database_check_fails_on_a_stale_index_entry_its_pages_hide() {
    let db = crate::Database::in_memory().unwrap();
    db.create_keyword_index("notes", crate::IndexTarget::Label("Note"), &["body"])
        .unwrap();
    db.execute(
        "CREATE (:Note {body: 'alpha'}), (:Note {body: 'beta'})",
        &crate::result::Parameters::new(),
    )
    .unwrap();
    db.check().unwrap();
    let mut write = db.graph.storage().begin_write().unwrap();
    for (key, value) in write.scan_prefix(Table::KeywordPostings, &[]).unwrap() {
        let mut moved = key.clone();
        let last = moved.len() - 1;
        moved[last] = 1;
        write.put(Table::KeywordPostings, &moved, &value).unwrap();
    }
    write.commit().unwrap();
    let error = db.check().unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::CorruptData, "{error}");
    assert!(
        error.to_string().contains("UnexpectedIndexEntry"),
        "{error}"
    );
}

#[test]
fn both_checks_report_two_stored_entries_of_one_value_in_a_unique_index() {
    let db = crate::Database::in_memory().unwrap();
    db.create_unique_index("by_k", crate::IndexTarget::Label("A"), "k")
        .unwrap();
    db.execute(
        "CREATE (:A {k: 1}), (:A {k: 2})",
        &crate::result::Parameters::new(),
    )
    .unwrap();
    db.check().unwrap();
    let mut write = db.graph.storage().begin_write().unwrap();
    let entries = write.scan_prefix(Table::PropertyEntries, &[]).unwrap();
    let (first, _) = &entries[0];
    let mut copied = first.clone();
    let element = copied.len() - 1;
    copied[element] = 1;
    write.put(Table::PropertyEntries, &copied, &[]).unwrap();
    write.commit().unwrap();
    let read = db.graph.read().unwrap();
    let reference = listed(&read.check_integrity().unwrap());
    assert!(
        reference.contains(&"SharedUniqueValue { index: 0, elements: (0, 1) }".to_owned()),
        "{reference:?}"
    );
    assert_eq!(listed(&read.check_bounded().unwrap().0), reference);
    drop(read);
    let error = db.check().unwrap_err();
    assert_eq!(error.kind(), crate::ErrorKind::CorruptData, "{error}");
}

fn take_the_id_of(graph: &Graph<TestStorage>, name: &[u8], owner: &[u8]) {
    let mut write = graph.storage().begin_write().unwrap();
    let taken = Index::decode(&write.get(Table::Indexes, owner).unwrap().unwrap())
        .unwrap()
        .id;
    let mut index = Index::decode(&write.get(Table::Indexes, name).unwrap().unwrap()).unwrap();
    index.id = taken;
    write.put(Table::Indexes, name, &index.encode()).unwrap();
    write.commit().unwrap();
}

fn keyword_indexes_on_nodes_and_relationships() -> Graph<TestStorage> {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    write
        .create_keyword_index("words", IndexTarget::Label("B"), &["text"])
        .unwrap();
    write
        .create_keyword_index("rel_words", IndexTarget::RelationshipType("S"), &["text"])
        .unwrap();
    write.commit().unwrap();
    graph
}

#[test]
fn the_bounded_check_reports_postings_of_an_index_whose_id_another_index_took() {
    let graph = keyword_indexes_on_nodes_and_relationships();
    run(
        &graph,
        "CREATE (a:B {text: 'alpha beta'})-[:S {text: 'alpha beta'}]->(b:B {text: 'alpha'})",
    );
    take_the_id_of(&graph, b"words", b"rel_words");
    let read = graph.read().unwrap();
    let bounded = listed(&read.check_bounded().unwrap().0);
    assert!(
        bounded
            .iter()
            .any(|violation| violation.contains("UnexpectedIndexEntry { table: KeywordPostings")),
        "{bounded:?}"
    );
    assert_eq!(bounded, listed(&read.check_integrity().unwrap()));
}

#[test]
fn both_checks_judge_an_entry_that_two_indexes_of_one_id_build_only_by_its_presence() {
    for (name, owner) in [("words", "rel_words"), ("rel_words", "words")] {
        let graph = keyword_indexes_on_nodes_and_relationships();
        run(
            &graph,
            "CREATE (a:B {text: 'alpha beta'})-[:S {text: 'gamma'}]->(b:B {text: 'delta'})",
        );
        take_the_id_of(&graph, name.as_bytes(), owner.as_bytes());
        let read = graph.read().unwrap();
        let bounded = listed(&read.check_bounded().unwrap().0);
        assert!(
            bounded
                .iter()
                .any(|violation| violation.starts_with("DuplicateIndexId")),
            "{bounded:?}"
        );
        assert!(
            !bounded
                .iter()
                .any(|violation| violation.starts_with("WrongIndexEntry")),
            "{bounded:?}"
        );
        assert_eq!(bounded, listed(&read.check_integrity().unwrap()));
    }
}

fn one_person() -> Graph<TestStorage> {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    run(&graph, "CREATE (:Person {name: 'Alice'})");
    assert_eq!(graph.read().unwrap().check_bounded().unwrap().0, Vec::new());
    graph
}

fn bounded_after(
    edit: impl FnOnce(&mut <TestStorage as Storage>::Write<'_>),
) -> Vec<IntegrityViolation> {
    let graph = one_person();
    let mut write = graph.storage().begin_write().unwrap();
    edit(&mut write);
    write.commit().unwrap();
    graph.read().unwrap().check_bounded().unwrap().0
}

fn person_set() -> (Vec<u8>, LabelSetId) {
    let key = meta::label_set_key(&[Token::new(0)]);
    (key, LabelSetId(1))
}

#[test]
fn the_bounded_check_reports_a_column_delta_of_a_group_without_nodes() {
    let violations = bounded_after(|write| {
        let key = columns::delta_key(7, 3);
        let bytes = columns::encode_delta(&key, [(Token::new(0), None)]);
        write.put(Table::NodeColumns, &key, &bytes).unwrap();
    });
    assert_eq!(
        violations,
        [
            IntegrityViolation::OrphanColumns(7),
            IntegrityViolation::NonCanonicalColumnDelta(NodeId(7 * meta::SLOTS as u64 + 3)),
        ]
    );
}

#[test]
fn the_bounded_check_reports_a_column_segment_of_a_group_without_nodes() {
    let violations = bounded_after(|write| {
        let value = PropertyValue::Integer(1);
        for (key, bytes) in
            columns::encode_segment(9, Token::new(0), 0, &[(3, columns::Cell::of(&value))]).unwrap()
        {
            write.put(Table::NodeColumns, &key, &bytes).unwrap();
        }
    });
    assert_eq!(
        violations,
        [
            IntegrityViolation::OrphanColumns(9),
            IntegrityViolation::PropertyOfMissingNode {
                node: NodeId(9 * meta::SLOTS as u64 + 3),
                key: 0,
            },
        ]
    );
}

#[test]
fn the_bounded_check_reports_a_label_set_whose_group_count_is_wrong() {
    let violations = bounded_after(|write| {
        let (key, set) = person_set();
        write
            .put(
                Table::LabelSetByTokens,
                &key,
                &meta::encode_set_uses(set, 5),
            )
            .unwrap();
    });
    assert_eq!(
        violations,
        [IntegrityViolation::LabelSetUses {
            set: 1,
            stored: 5,
            actual: 1,
        }]
    );
}

#[test]
fn the_bounded_check_reports_a_label_set_that_no_group_names() {
    let violations = bounded_after(|write| {
        let key = meta::label_set_key(&[Token::new(9)]);
        write
            .put(Table::LabelSets, &40u32.to_be_bytes(), &key)
            .unwrap();
        write
            .put(
                Table::LabelSetByTokens,
                &key,
                &meta::encode_set_uses(LabelSetId(40), 1),
            )
            .unwrap();
    });
    assert_eq!(
        violations,
        [
            IntegrityViolation::UnnamedToken { tag: 0, id: 9 },
            IntegrityViolation::LabelSetUses {
                set: 40,
                stored: 1,
                actual: 0,
            },
            IntegrityViolation::CounterNotAboveAllocated {
                counter: Counter::LabelSetId,
                highest: 40,
            },
        ]
    );
}

#[test]
fn the_bounded_check_reports_a_stored_label_set_that_counts_no_group() {
    let violations = bounded_after(|write| {
        let key = meta::label_set_key(&[Token::new(9)]);
        write
            .put(Table::LabelSets, &40u32.to_be_bytes(), &key)
            .unwrap();
        write
            .put(
                Table::LabelSetByTokens,
                &key,
                &meta::encode_set_uses(LabelSetId(40), 0),
            )
            .unwrap();
    });
    assert_eq!(
        violations,
        [
            IntegrityViolation::UnnamedToken { tag: 0, id: 9 },
            IntegrityViolation::LabelSetUses {
                set: 40,
                stored: 0,
                actual: 0,
            },
            IntegrityViolation::CounterNotAboveAllocated {
                counter: Counter::LabelSetId,
                highest: 40,
            },
        ]
    );
}

#[test]
fn the_bounded_check_holds_no_more_parts_with_more_label_sets_than_one_window() {
    let graph = Graph::open(test_engine::in_memory()).unwrap();
    let mut write = graph.write().unwrap();
    let labels: Vec<Token<Label>> = (0..15)
        .map(|label| write.intern_token::<Label>(&format!("L{label}")).unwrap())
        .collect();
    let sets = 25_000;
    for node in 1..=sets {
        let mut record = NodeRecord::default();
        for (bit, label) in labels.iter().enumerate() {
            if node >> bit & 1 == 1 {
                record.labels.insert(*label);
            }
        }
        write.create_node(record).unwrap();
    }
    write.commit().unwrap();
    let read = graph.read().unwrap();
    let (violations, peak) = read.check_bounded().unwrap();
    assert_eq!(violations, Vec::new());
    assert!(
        peak > 2 * SET_WINDOW,
        "{sets} label sets held only {peak} parts"
    );
    assert!(peak <= HELD_PARTS, "{sets} label sets held {peak} parts");
}
