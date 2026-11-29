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
