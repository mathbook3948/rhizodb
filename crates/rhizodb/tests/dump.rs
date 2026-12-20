//! Imports the checked-in dump of format version 2 and checks every value and index it holds,
//! checks that exporting it again gives the same bytes, checks that the dump of version 1 still
//! imports, and checks that every malformed or cut dump fails with its own error kind.

mod support;

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use rhizodb::CoordinateType;
use rhizodb::Crs;
use rhizodb::Database;
use rhizodb::Date;
use rhizodb::DateTime;
use rhizodb::Duration;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::LocalDateTime;
use rhizodb::LocalTime;
use rhizodb::Parameters;
use rhizodb::Point;
use rhizodb::Temporal;
use rhizodb::Time;
use rhizodb::Value;
use rhizodb::Vector;
use support::*;

const FIXTURE: &str = include_str!("fixtures/dump-v2.jsonl");
const VERSION_ONE: &str = include_str!("fixtures/dump-v1.jsonl");
const WITH_POINTS: &str = include_str!("fixtures/dump-v3.jsonl");
const WITH_UUIDS: &str = include_str!("fixtures/dump-v4.jsonl");
const WITH_VECTORS: &str = include_str!("fixtures/dump-v5.jsonl");

fn imported(text: &str) -> Database {
    let db = db();
    db.import(text.as_bytes()).unwrap();
    db
}

fn exported(db: &Database) -> String {
    let mut out = Vec::new();
    db.export(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn import_error(text: &str) -> ErrorKind {
    let db = db();
    match db.import(text.as_bytes()) {
        Ok(()) => panic!("imported {text:?}"),
        Err(error) => error.kind(),
    }
}

fn properties(db: &Database, id: i64) -> BTreeMap<String, Value> {
    let parameters = Parameters::from([("id".to_owned(), Value::Integer(id))]);
    let rows = db
        .execute("MATCH (n) WHERE id(n) = $id RETURN n", &parameters)
        .unwrap()
        .rows()
        .to_vec();
    match rows.as_slice() {
        [row] => match row.as_slice() {
            [Value::Node(node)] => node.properties().clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn float_bits(value: &Value) -> u64 {
    match value {
        Value::Float(value) => value.to_bits(),
        other => panic!("{other:?} is not a float"),
    }
}

fn temporal(value: Temporal) -> Value {
    Value::Temporal(value)
}

#[test]
fn the_fixture_imports_every_value_exactly() {
    let db = imported(FIXTURE);
    let ada = properties(&db, 0);
    assert_eq!(ada["age"], Value::Integer(36));
    assert_eq!(ada["height"], Value::Float(1.7));
    assert_eq!(
        ada["nickname"],
        Value::String("\"Countess\"\n\u{1}".to_owned())
    );
    let doc = properties(&db, 2);
    assert_eq!(doc["bytes"], Value::Bytes(vec![0, 0xff, 0x10]));
    assert_eq!(float_bits(&doc["inf"]), f64::INFINITY.to_bits());
    assert_eq!(float_bits(&doc["nan"]), 0x7ff8_0000_0000_0000);
    assert_eq!(float_bits(&doc["negzero"]), (-0.0f64).to_bits());
    assert_eq!(doc["one"], Value::Float(1.0));
    let times = properties(&db, 3);
    assert_eq!(
        times["date"],
        temporal(Temporal::Date(Date::from_ymd(-44, 3, 15).unwrap()))
    );
    let berlin = match &times["datetime"] {
        Value::Temporal(Temporal::DateTime(datetime)) => datetime.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(berlin.zone_name(), Some("Europe/Berlin"));
    assert_eq!(berlin.offset_seconds(), 3600);
    assert_eq!(berlin.epoch_second(), 1_729_992_600);
    assert_eq!(
        times["duration"],
        temporal(Temporal::Duration(
            Duration::new(14, -3, -6, 999_999_993).unwrap()
        ))
    );
    assert_eq!(
        times["local"],
        temporal(Temporal::LocalTime(
            LocalTime::from_hms_nano(23, 59, 59, 999_999_999).unwrap()
        ))
    );
    assert_eq!(
        times["localdatetime"],
        temporal(Temporal::LocalDateTime(LocalDateTime::new(
            Date::from_ymd(12345, 1, 1).unwrap(),
            LocalTime::MIDNIGHT
        )))
    );
    assert_eq!(
        times["offset_datetime"],
        temporal(Temporal::DateTime(
            DateTime::with_offset(
                LocalDateTime::new(
                    Date::from_ymd(1969, 7, 20).unwrap(),
                    LocalTime::from_hms_nano(20, 17, 40, 0).unwrap()
                ),
                0
            )
            .unwrap()
        ))
    );
    assert_eq!(
        times["time"],
        temporal(Temporal::Time(
            Time::new(LocalTime::from_hms_nano(12, 0, 0, 1).unwrap(), -19_800).unwrap()
        ))
    );
    let grace = properties(&db, 4);
    assert_eq!(grace["big"], Value::Integer(i64::MIN));
    assert_eq!(
        grace["nested"],
        Value::List(vec![
            Value::List(vec![Value::Integer(1), Value::Float(2.0)]),
            Value::List(vec![Value::String("x".to_owned()), Value::Boolean(true)]),
            Value::List(vec![]),
        ])
    );
    assert_eq!(
        run(&db, "MATCH (n) RETURN id(n), labels(n) ORDER BY id(n)"),
        [
            vec![
                Value::Integer(0),
                Value::List(vec![Value::String("Person".to_owned())])
            ],
            vec![
                Value::Integer(2),
                Value::List(vec![
                    Value::String("Doc".to_owned()),
                    Value::String("Draft".to_owned())
                ])
            ],
            vec![Value::Integer(3), Value::List(vec![])],
            vec![
                Value::Integer(4),
                Value::List(vec![Value::String("Person".to_owned())])
            ],
        ]
    );
    assert_eq!(
        run(
            &db,
            "MATCH (a)-[r]->(b) RETURN id(r), type(r), id(a), id(b), r.note ORDER BY id(r)"
        ),
        [
            vec![
                Value::Integer(0),
                Value::String("KNOWS".to_owned()),
                Value::Integer(0),
                Value::Integer(4),
                Value::String("met at a graph talk".to_owned())
            ],
            vec![
                Value::Integer(2),
                Value::String("SELF".to_owned()),
                Value::Integer(3),
                Value::Integer(3),
                Value::Null
            ],
        ]
    );
}

#[test]
fn the_fixture_keeps_its_indexes_and_next_ids() {
    let db = imported(FIXTURE);
    assert_eq!(
        run(
            &db,
            "CALL db.index.keyword.queryRelationships('notes', 'code', 10) YIELD relationship \
             RETURN id(relationship)"
        ),
        [vec![Value::Integer(0)]]
    );
    assert_eq!(
        run(
            &db,
            "CALL db.index.vector.queryNodes('embedding', [1.0, 2.0, 4.0], 10) YIELD node, score \
             RETURN id(node), score"
        ),
        [vec![Value::Integer(2), Value::Float(1.0)]]
    );
    assert_eq!(
        run(&db, "MATCH (p:Person {name: 'Grace'}) RETURN id(p)"),
        [vec![Value::Integer(4)]]
    );
    assert_eq!(
        db.create_property_index("by_name", IndexTarget::Label("Person"), "age")
            .unwrap_err()
            .kind(),
        ErrorKind::IndexAlreadyExists
    );
    assert_eq!(
        run(
            &db,
            "MATCH (a), (b) WHERE id(a) = 0 AND id(b) = 4 INSERT (c)-[r:NEW]->(a) RETURN id(c), id(r)"
        ),
        [vec![Value::Integer(5), Value::Integer(3)]]
    );
}

#[test]
fn a_dump_without_a_unique_index_is_written_as_version_one() {
    let without: String = FIXTURE
        .lines()
        .filter(|line| !line.contains("\"index\":\"unique\""))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        without.replacen("\"version\":2,", "\"version\":1,", 1),
        VERSION_ONE
    );
    assert_eq!(exported(&imported(VERSION_ONE)), VERSION_ONE);
    let db = imported(FIXTURE);
    assert!(db.drop_index("by_age").unwrap());
    assert_eq!(exported(&db), VERSION_ONE);
}

#[test]
fn the_fixture_keeps_its_unique_index() {
    let db = imported(FIXTURE);
    assert_eq!(
        error_kind(&db, "INSERT (:Person {age: 36.0})"),
        ErrorKind::UniqueViolation
    );
    run(&db, "INSERT (:Person {age: 37})");
}

#[test]
fn exporting_the_fixture_again_gives_its_bytes() {
    let db = imported(FIXTURE);
    assert_eq!(exported(&db), FIXTURE);
    let crlf = FIXTURE.replace('\n', "\r\n");
    assert_eq!(exported(&imported(&crlf)), FIXTURE);
    assert_eq!(exported(&imported(FIXTURE.trim_end())), FIXTURE);
}

#[test]
fn every_cut_of_a_dump_fails_as_invalid() {
    let lines: Vec<&str> = FIXTURE.lines().collect();
    for end in 0..lines.len() {
        let cut = lines[..end].join("\n");
        assert_eq!(import_error(&cut), ErrorKind::InvalidDump, "{end} lines");
    }
    for at in (0..FIXTURE.len() - 2).filter(|at| FIXTURE.is_char_boundary(*at)) {
        let kind = import_error(&FIXTURE[..at]);
        assert_eq!(kind, ErrorKind::InvalidDump, "cut at byte {at}");
    }
}

#[test]
fn a_malformed_dump_fails_as_invalid() {
    let header = r#"{"type":"header","format":"rhizodb-dump","version":1,"next_node_id":10,"next_relationship_id":10}"#;
    let end = |nodes: u64, relationships: u64| {
        format!(r#"{{"type":"end","nodes":{nodes},"relationships":{relationships}}}"#)
    };
    let node = |id: i64| format!(r#"{{"type":"node","id":{id},"labels":[],"properties":{{}}}}"#);
    let cases = [
        String::new(),
        "\n".to_owned(),
        format!("{header}\n{header}\n{}", end(0, 0)),
        r#"{"type":"header","format":"other","version":1,"next_node_id":0,"next_relationship_id":0}"#.to_string(),
        r#"{"type":"header","format":"rhizodb-dump","version":0,"next_node_id":0,"next_relationship_id":0}"#.to_string(),
        r#"{"type":"header","format":"rhizodb-dump","version":1,"next_node_id":0}"#.to_string(),
        r#"{"type":"header","format":"rhizodb-dump","version":1,"next_node_id":0,"next_relationship_id":0,"extra":1}"#.to_string(),
        format!("{header}\n{}\n{}\n{}", node(1), node(1), end(2, 0)),
        format!("{header}\n{}\n{}\n{}", node(2), node(1), end(2, 0)),
        format!("{header}\n{}\n{}", node(10), end(1, 0)),
        format!("{header}\n{}\n{}", node(-1), end(1, 0)),
        format!("{header}\n{}\n{}", node(1), end(2, 0)),
        format!("{header}\n{}\n{}\n", node(1), end(1, 0)) + "\n",
        format!("{header}\n{}\n{}\n{}", node(1), end(1, 0), node(2)),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"node","id":1,"labels":["A","A"],"properties":{}}"#,
            end(1, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"node","id":1,"labels":[],"properties":{"a":1,"a":2}}"#,
            end(1, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"node","id":1,"labels":[],"properties":{"a":null}}"#,
            end(1, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"node","id":1,"labels":[],"properties":{"a":{"b":1}}}"#,
            end(1, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"node","id":1,"labels":[]}"#,
            end(1, 0)
        ),
        format!("{header}\n{}\n{}", r#"{"type":"edge","id":1}"#, end(0, 0)),
        format!("{header}\n{}\n{}", r#"[1,2]"#, end(0, 0)),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"relationship","id":1,"relationship_type":"T","start":1,"end":2,"properties":{}}"#,
            end(0, 1)
        ),
        format!(
            "{header}\n{}\n{}\n{}",
            r#"{"type":"relationship","id":1,"relationship_type":"T","start":1,"end":1,"properties":{}}"#,
            node(1),
            end(1, 1)
        ),
        format!(
            "{header}\n{}\n{}\n{}",
            node(1),
            r#"{"type":"index","name":"i","index":"property","label":"A","property":"p"}"#,
            end(1, 0)
        ),
        format!(
            "{header}\n{}\n{}\n{}",
            r#"{"type":"index","name":"i","index":"property","label":"A","property":"p"}"#,
            r#"{"type":"index","name":"i","index":"property","label":"B","property":"p"}"#,
            end(0, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"index","name":"i","index":"vector","label":"A","property":"p","dimension":0,"metric":"cosine"}"#,
            end(0, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"index","name":"i","index":"vector","label":"A","property":"p","dimension":2,"metric":"hamming"}"#,
            end(0, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"index","name":"i","index":"keyword","label":"A","relationship_type":"T","properties":["p"]}"#,
            end(0, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"index","name":"i","index":"keyword","label":"A","properties":[]}"#,
            end(0, 0)
        ),
        format!(
            "{header}\n{}\n{}",
            r#"{"type":"index","name":"","index":"property","label":"A","property":"p"}"#,
            end(0, 0)
        ),
        format!("{header}\n\u{feff}{}", end(0, 0)),
    ];
    for case in cases {
        assert_eq!(import_error(&case), ErrorKind::InvalidDump, "{case}");
    }
    let mut bytes = format!("{header}\n").into_bytes();
    bytes.extend_from_slice(b"{\"type\":\"end\",\"nodes\":0,\"relationships\":0,\"x\":\"\xff\"}");
    let db = db();
    assert_eq!(
        db.import(bytes.as_slice()).unwrap_err().kind(),
        ErrorKind::InvalidDump
    );
}

#[test]
fn a_newer_version_fails_with_its_own_kind() {
    let newer = WITH_VECTORS.replacen("\"version\":5", "\"version\":6", 1);
    assert_eq!(import_error(&newer), ErrorKind::UnsupportedDumpVersion);
}

#[test]
fn only_a_new_database_takes_an_import() {
    let used = db();
    run(&used, "INSERT (n) WITH n DELETE n");
    assert_eq!(
        used.import(FIXTURE.as_bytes()).unwrap_err().kind(),
        ErrorKind::DatabaseNotEmpty
    );
    let indexed = db();
    indexed
        .create_property_index("i", IndexTarget::Label("A"), "p")
        .unwrap();
    assert_eq!(
        indexed.import(FIXTURE.as_bytes()).unwrap_err().kind(),
        ErrorKind::DatabaseNotEmpty
    );
    let twice = imported(FIXTURE);
    assert_eq!(
        twice.import(FIXTURE.as_bytes()).unwrap_err().kind(),
        ErrorKind::DatabaseNotEmpty
    );
}

const KILLED_DUMP_ENV: &str = "RHIZODB_KILLED_IMPORT_DUMP";
const KILLED_DATABASE_ENV: &str = "RHIZODB_KILLED_IMPORT_DATABASE";
const KILLED_MODE_ENV: &str = "RHIZODB_KILLED_IMPORT_MODE";
const JOINED_DATABASE_ENV: &str = "RHIZODB_JOINED_IMPORT_DATABASE";
const JOINED_EXPECT_ENV: &str = "RHIZODB_JOINED_IMPORT_EXPECT";
const KILLED_EXIT: i32 = 9;
const KILLED_AT_READ: usize = 400;

/// What the child that imports does once its reader reaches its 400th read: `exit` ends the
/// process, and any other value names a file it creates and waits for the parent to remove.
struct StoppingReader {
    file: std::fs::File,
    reads: usize,
    stop: String,
}

impl io::Read for StoppingReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reads += 1;
        if self.reads == KILLED_AT_READ {
            if self.stop == "exit" {
                std::process::exit(KILLED_EXIT);
            }
            let paused = std::path::Path::new(&self.stop);
            std::fs::File::create(paused).unwrap();
            while paused.exists() {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        self.file.read(buffer)
    }
}

#[test]
#[ignore = "child process of the killed import tests, selected by RHIZODB_KILLED_IMPORT_DATABASE"]
fn killed_import_child() {
    let (Ok(dump), Ok(path)) = (
        std::env::var(KILLED_DUMP_ENV),
        std::env::var(KILLED_DATABASE_ENV),
    ) else {
        return;
    };
    let mode = std::env::var(KILLED_MODE_ENV).unwrap_or_default();
    let (options, stop) = match mode.as_str() {
        "promote" => (rhizodb::OpenOptions::new(), "exit".to_owned()),
        "" => (rhizodb::OpenOptions::new(), "exit".to_owned()),
        paused => (
            rhizodb::OpenOptions::new().multi_process(true),
            paused.to_owned(),
        ),
    };
    let db = options.open(path).unwrap();
    if mode == "promote" {
        db.promote(1, b"a").unwrap();
    }
    let reader = StoppingReader {
        file: std::fs::File::open(dump).unwrap(),
        reads: 0,
        stop,
    };
    db.import(io::BufReader::new(reader)).unwrap();
}

#[test]
#[ignore = "child process of the joined session test, selected by RHIZODB_JOINED_IMPORT_DATABASE"]
fn joined_session_child() {
    let (Ok(path), Ok(expect)) = (
        std::env::var(JOINED_DATABASE_ENV),
        std::env::var(JOINED_EXPECT_ENV),
    ) else {
        return;
    };
    let opened = rhizodb::OpenOptions::new().multi_process(true).open(path);
    match expect.as_str() {
        "opens" => {
            let joined = opened.unwrap();
            let counted = ints(&run(&joined, "MATCH (n:N) RETURN count(n)"))[0];
            assert!((1..=50000).contains(&counted), "{counted}");
        }
        _ => assert_eq!(opened.unwrap_err().kind(), ErrorKind::ImportIncomplete),
    }
}

/// A dump of 50,000 nodes, long enough that its import commits several batches before the
/// reader's 400th read.
fn long_dump(directory: &std::path::Path) -> std::path::PathBuf {
    let dump = directory.join("graph.jsonl");
    let source = db();
    run(
        &source,
        "UNWIND range(1, 50000) AS i INSERT (:N {i: i, s: 'a property that makes the dump long'})",
    );
    source
        .export(std::fs::File::create(&dump).unwrap())
        .unwrap();
    dump
}

fn child(test: &str, envs: &[(&str, &std::ffi::OsStr)]) -> std::process::Command {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([test, "--exact", "--ignored", "--nocapture"])
        .stdout(std::process::Stdio::null());
    for (name, value) in envs {
        command.env(name, value);
    }
    command
}

fn import_killed(dump: &std::path::Path, path: &std::path::Path, mode: &str) {
    let status = child(
        "killed_import_child",
        &[
            (KILLED_DUMP_ENV, dump.as_os_str()),
            (KILLED_DATABASE_ENV, path.as_os_str()),
            (KILLED_MODE_ENV, mode.as_ref()),
        ],
    )
    .status()
    .unwrap();
    assert_eq!(status.code(), Some(KILLED_EXIT));
}

/// The name, length, and a hash of the bytes of every file in `directory`, sorted by name.
fn files_of(directory: &std::path::Path) -> Vec<(std::ffi::OsString, u64, u64)> {
    use std::hash::{Hash, Hasher};
    let mut files: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = std::fs::read(entry.path()).unwrap();
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut hasher);
            (entry.file_name(), bytes.len() as u64, hasher.finish())
        })
        .collect();
    files.sort();
    files
}

#[test]
fn a_file_whose_import_died_midway_refuses_every_open_and_a_second_import() {
    let directory = tempfile::tempdir().unwrap();
    let dump = long_dump(directory.path());
    let path = directory.path().join("new.rhizodb");
    import_killed(&dump, &path, "");
    let left = files_of(directory.path());
    for options in [
        rhizodb::OpenOptions::new(),
        rhizodb::OpenOptions::new().multi_process(true),
    ] {
        let error = options.open(&path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ImportIncomplete, "{error}");
        assert!(error.to_string().contains("import the dump"), "{error}");
        assert_eq!(files_of(directory.path()), left);
    }
    let read_only = rhizodb::OpenOptions::new()
        .read_only(true)
        .open(&path)
        .unwrap_err();
    assert_eq!(files_of(directory.path()), left);
    let refused = if cfg!(windows) {
        ErrorKind::ReadOnly
    } else {
        ErrorKind::ImportIncomplete
    };
    assert_eq!(read_only.kind(), refused, "{read_only}");
    let fresh = directory.path().join("fresh.rhizodb");
    Database::open(&fresh)
        .unwrap()
        .import(io::BufReader::new(std::fs::File::open(&dump).unwrap()))
        .unwrap();
    let reopened = Database::open(&fresh).unwrap();
    reopened.check().unwrap();
    assert_eq!(single(&reopened, "MATCH (n:N) RETURN count(n)"), int(50000));
}

#[test]
fn a_writer_of_a_newer_term_whose_import_died_reopens_fenced_and_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let dump = long_dump(directory.path());
    let path = directory.path().join("new.rhizodb");
    import_killed(&dump, &path, "promote");
    assert_eq!(
        Database::open(&path).unwrap_err().kind(),
        ErrorKind::ImportIncomplete
    );
}

/// Starts a child that imports `dump` into `path` in a multi-process session and pauses on its
/// 400th read until `paused` is removed, and waits until it paused.
fn paused_importer(
    dump: &std::path::Path,
    path: &std::path::Path,
    paused: &std::path::Path,
) -> std::process::Child {
    let importer = child(
        "killed_import_child",
        &[
            (KILLED_DUMP_ENV, dump.as_os_str()),
            (KILLED_DATABASE_ENV, path.as_os_str()),
            (KILLED_MODE_ENV, paused.as_os_str()),
        ],
    )
    .spawn()
    .unwrap();
    let started = std::time::Instant::now();
    while !paused.exists() {
        assert!(started.elapsed() < std::time::Duration::from_secs(120));
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    importer
}

fn joiner(path: &std::path::Path, expect: &str) -> std::process::Command {
    child(
        "joined_session_child",
        &[
            (JOINED_DATABASE_ENV, path.as_os_str()),
            (JOINED_EXPECT_ENV, expect.as_ref()),
        ],
    )
}

#[test]
fn a_process_that_joins_during_a_live_import_opens_beside_its_mark() {
    let directory = tempfile::tempdir().unwrap();
    let dump = long_dump(directory.path());
    let path = directory.path().join("graph.rhizodb");
    let holder = rhizodb::OpenOptions::new()
        .multi_process(true)
        .open(&path)
        .unwrap();
    let paused = directory.path().join("paused");
    let mut importer = paused_importer(&dump, &path, &paused);
    let mut joined = joiner(&path, "opens").spawn().unwrap();
    std::fs::remove_file(&paused).unwrap();
    assert!(importer.wait().unwrap().success());
    assert!(joined.wait().unwrap().success());
    drop(holder);
}

#[test]
fn a_process_that_joins_after_the_importer_died_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let dump = long_dump(directory.path());
    let path = directory.path().join("graph.rhizodb");
    let holder = rhizodb::OpenOptions::new()
        .multi_process(true)
        .open(&path)
        .unwrap();
    let paused = directory.path().join("paused");
    let mut importer = paused_importer(&dump, &path, &paused);
    importer.kill().unwrap();
    importer.wait().unwrap();
    assert!(joiner(&path, "refused").status().unwrap().success());
    drop(holder);
    assert_eq!(
        rhizodb::OpenOptions::new()
            .multi_process(true)
            .open(&path)
            .unwrap_err()
            .kind(),
        ErrorKind::ImportIncomplete
    );
}

#[test]
fn a_failed_import_leaves_a_database_that_a_second_import_and_an_export_refuse() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let source = db();
    run(&source, "UNWIND range(1, 25000) AS i INSERT (:N {i: i})");
    let mut dump = Vec::new();
    source.export(&mut dump).unwrap();
    let cut = &dump[..dump.len() - 40];
    let db = Database::open(&path).unwrap();
    assert_eq!(db.import(cut).unwrap_err().kind(), ErrorKind::InvalidDump);
    assert_eq!(
        db.import(dump.as_slice()).unwrap_err().kind(),
        ErrorKind::ImportIncomplete
    );
    assert_eq!(
        db.export(Vec::new()).unwrap_err().kind(),
        ErrorKind::ImportIncomplete
    );
    drop(db);
    assert_eq!(
        Database::open(&path).unwrap_err().kind(),
        ErrorKind::ImportIncomplete
    );
}

const PROMOTED_DATABASE_ENV: &str = "RHIZODB_PROMOTED_IMPORT_DATABASE";

#[test]
#[ignore = "child process of the promoted writer's killed import test, selected by RHIZODB_PROMOTED_IMPORT_DATABASE"]
fn promoted_killed_import_child() {
    let (Ok(dump), Ok(path)) = (
        std::env::var(KILLED_DUMP_ENV),
        std::env::var(PROMOTED_DATABASE_ENV),
    ) else {
        return;
    };
    let reader = StoppingReader {
        file: std::fs::File::open(dump).unwrap(),
        reads: 0,
        stop: "exit".to_owned(),
    };
    let db = Database::open(path).unwrap();
    db.promote(1, b"a").unwrap();
    db.import(io::BufReader::new(reader)).unwrap();
}

#[test]
fn a_promoted_writer_whose_import_died_midway_refuses_the_open_and_a_promotion() {
    let directory = tempfile::tempdir().unwrap();
    let dump = directory.path().join("graph.jsonl");
    let source = db();
    run(
        &source,
        "UNWIND range(1, 50000) AS i INSERT (:N {i: i, s: 'a property that makes the dump long'})",
    );
    source
        .export(std::fs::File::create(&dump).unwrap())
        .unwrap();
    let path = directory.path().join("new.rhizodb");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "promoted_killed_import_child",
            "--exact",
            "--ignored",
            "--nocapture",
        ])
        .env(KILLED_DUMP_ENV, &dump)
        .env(PROMOTED_DATABASE_ENV, &path)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(KILLED_EXIT));
    match Database::open(&path) {
        Err(error) => assert_eq!(error.kind(), ErrorKind::ImportIncomplete, "{error}"),
        Ok(db) => {
            let promoted = db.promote(1, b"a").map(drop).unwrap_err();
            assert_eq!(promoted.kind(), ErrorKind::ImportIncomplete, "{promoted}");
        }
    }
}

const ORPHANED_DUMP_ENV: &str = "RHIZODB_ORPHANED_IMPORT_DUMP";
const ORPHANED_DATABASE_ENV: &str = "RHIZODB_ORPHANED_IMPORT_DATABASE";

#[test]
#[ignore = "child process of the orphaned import test, selected by RHIZODB_ORPHANED_IMPORT_DATABASE"]
fn orphaned_import_child() {
    let Ok(path) = std::env::var(ORPHANED_DATABASE_ENV) else {
        return;
    };
    let options = rhizodb::OpenOptions::new().multi_process(true);
    match std::env::var(ORPHANED_DUMP_ENV) {
        Ok(dump) => {
            let reader = StoppingReader {
                file: std::fs::File::open(dump).unwrap(),
                reads: 0,
                stop: "exit".to_owned(),
            };
            options
                .open(path)
                .unwrap()
                .import(io::BufReader::new(reader))
                .unwrap();
        }
        Err(_) => {
            let error = options.open(path).map(drop).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ImportIncomplete, "{error}");
        }
    }
}

#[test]
fn a_process_that_joins_after_the_importing_process_died_refuses_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let dump = directory.path().join("graph.jsonl");
    let source = db();
    run(
        &source,
        "UNWIND range(1, 50000) AS i INSERT (:N {i: i, s: 'a property that makes the dump long'})",
    );
    source
        .export(std::fs::File::create(&dump).unwrap())
        .unwrap();
    let path = directory.path().join("new.rhizodb");
    let holder = rhizodb::OpenOptions::new()
        .multi_process(true)
        .open(&path)
        .unwrap();
    let child = |dump: Option<&std::path::Path>| {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "orphaned_import_child",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env(ORPHANED_DATABASE_ENV, &path)
            .stdout(std::process::Stdio::null());
        if let Some(dump) = dump {
            command.env(ORPHANED_DUMP_ENV, dump);
        }
        command.status().unwrap()
    };
    assert_eq!(child(Some(&dump)).code(), Some(KILLED_EXIT));
    assert!(child(None).success(), "a joiner opened the partial file");
    drop(holder);
}

#[test]
fn a_dump_that_fails_in_its_first_batch_leaves_a_new_database() {
    let db = db();
    assert_eq!(
        db.import(&FIXTURE.as_bytes()[..FIXTURE.len() - 10])
            .unwrap_err()
            .kind(),
        ErrorKind::InvalidDump
    );
    db.import(FIXTURE.as_bytes()).unwrap();
}

struct Failing {
    left: usize,
}

impl io::Write for Failing {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::Error::other("disk full"));
        }
        let taken = buffer.len().min(self.left);
        self.left -= taken;
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl io::Read for Failing {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let at = FIXTURE.len() - self.left;
        if self.left < FIXTURE.len() / 2 {
            return Err(io::Error::other("connection reset"));
        }
        let taken = buffer.len().min(self.left).min(7);
        buffer[..taken].copy_from_slice(&FIXTURE.as_bytes()[at..at + taken]);
        self.left -= taken;
        Ok(taken)
    }
}

#[test]
fn a_failing_reader_or_writer_fails_as_io() {
    let db = imported(FIXTURE);
    for left in [0, 1, 100, FIXTURE.len() - 1] {
        assert_eq!(
            db.export(Failing { left }).unwrap_err().kind(),
            ErrorKind::Io
        );
    }
    let copy = support::db();
    let reader = io::BufReader::new(Failing {
        left: FIXTURE.len(),
    });
    assert_eq!(copy.import(reader).unwrap_err().kind(), ErrorKind::Io);
}

struct Zeros {
    left: usize,
    read: Arc<std::sync::atomic::AtomicUsize>,
}

impl io::Read for Zeros {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let taken = buffer.len().min(self.left);
        buffer[..taken].fill(b'0');
        self.left -= taken;
        self.read.fetch_add(taken, Ordering::Relaxed);
        Ok(taken)
    }
}

#[test]
fn a_line_longer_than_the_cap_fails_before_it_is_read_whole() {
    let header = r#"{"type":"header","format":"rhizodb-dump","version":1,"next_node_id":0,"next_relationship_id":0}"#;
    let end = r#"{"type":"end","nodes":0,"relationships":0}"#;
    let dump = format!("{header}\r\n{end}\n");
    let at_cap = rhizodb::OpenOptions::new()
        .max_dump_line_bytes(header.len() + 1)
        .in_memory()
        .unwrap();
    at_cap.import(dump.as_bytes()).unwrap();
    let below = rhizodb::OpenOptions::new()
        .max_dump_line_bytes(header.len())
        .in_memory()
        .unwrap();
    let error = below.import(dump.as_bytes()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidDump, "{error}");
    assert!(error.to_string().contains("dump line 1"), "{error}");

    let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cap = 1 << 20;
    let db = rhizodb::OpenOptions::new()
        .max_dump_line_bytes(cap)
        .in_memory()
        .unwrap();
    let zeros = io::BufReader::new(Zeros {
        left: 256 << 20,
        read: Arc::clone(&read),
    });
    assert_eq!(db.import(zeros).unwrap_err().kind(), ErrorKind::InvalidDump);
    assert!(read.load(Ordering::Relaxed) <= 2 * cap);
}

#[test]
fn a_dump_larger_than_one_batch_imports_whole() {
    let db = db();
    db.create_keyword_index("words", IndexTarget::Label("Item"), &["text"])
        .unwrap();
    db.create_property_index("item_i", IndexTarget::Label("Item"), "i")
        .unwrap();
    run(
        &db,
        "UNWIND range(0, 24999) AS i INSERT (:Item {i: i, text: 'word ' + toString(i % 10)})",
    );
    run(
        &db,
        "MATCH (a:Item) WHERE a.i % 2 = 0 MATCH (b:Item {i: a.i + 1}) INSERT (a)-[:NEXT]->(b)",
    );
    let dump = exported(&db);
    let copy = imported(&dump);
    assert_eq!(exported(&copy), dump);
    assert_eq!(
        single(
            &copy,
            "CALL db.index.keyword.queryNodes('words', 'word', 100000) YIELD node RETURN count(node)"
        ),
        Value::Integer(25_000)
    );
    assert_eq!(
        single(&copy, "MATCH ()-[r:NEXT]->() RETURN count(r)"),
        Value::Integer(12_500)
    );
}

#[test]
fn an_export_while_a_writer_commits_holds_one_commit_whole() {
    let db = Arc::new(db());
    run(&db, "INSERT (:Counter {n: 0})");
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let db = Arc::clone(&db);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) || i < 20 {
                i += 1;
                let parameters = Parameters::from([("i".to_owned(), Value::Integer(i))]);
                let mut tx = db.begin_write().unwrap();
                tx.execute(
                    "UNWIND range(1, 50) AS j INSERT (:Tick {i: $i})",
                    &parameters,
                )
                .unwrap();
                tx.execute("MATCH (c:Counter) SET c.n = $i", &parameters)
                    .unwrap();
                tx.commit().unwrap();
            }
        })
    };
    for _ in 0..10 {
        let copy = imported(&exported(&db));
        let n = match single(&copy, "MATCH (c:Counter) RETURN c.n") {
            Value::Integer(n) => n,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            single(&copy, "MATCH (t:Tick) RETURN count(t)"),
            Value::Integer(n * 50)
        );
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

struct Interrupted<'a> {
    dump: &'a [u8],
    at: usize,
    pause_at: usize,
    pause: Option<Box<dyn FnOnce() + 'a>>,
}

impl io::Read for Interrupted<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.pause_at
            && let Some(pause) = self.pause.take()
        {
            pause();
        }
        let rest = &self.dump[self.at..];
        let count = rest.len().min(buffer.len()).min(4096);
        buffer[..count].copy_from_slice(&rest[..count]);
        self.at += count;
        Ok(count)
    }
}

#[test]
#[ignore = "left out of mise run check, run by mise run random"]
fn a_write_from_another_thread_waits_for_the_whole_import() {
    let source = db();
    run(&source, "UNWIND range(1, 25000) AS i INSERT (:Item {i: i})");
    let dump = exported(&source);
    let second_batch = dump
        .match_indices('\n')
        .nth(15_000)
        .map(|(at, _)| at)
        .unwrap();
    let target = db();
    let (start, started) = std::sync::mpsc::channel::<()>();
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let other = &target;
        let writer = scope.spawn(move || {
            started.recv().unwrap();
            run(other, "INSERT (:Intruder)");
            finish.send(()).unwrap();
        });
        let input = Interrupted {
            dump: dump.as_bytes(),
            at: 0,
            pause_at: second_batch,
            pause: Some(Box::new(|| {
                start.send(()).unwrap();
                let landed = finished.recv_timeout(std::time::Duration::from_millis(500));
                assert!(landed.is_err(), "a write landed between two batches");
            })),
        };
        let imported = target.import(io::BufReader::new(input));
        assert_eq!(imported.map_err(|error| error.to_string()), Ok(()));
        writer.join().unwrap();
    });
    assert_eq!(
        single(&target, "MATCH (n:Intruder) RETURN id(n)"),
        Value::Integer(25000)
    );
    assert_eq!(
        single(&target, "MATCH (n:Item) RETURN count(n)"),
        Value::Integer(25000)
    );
}

#[test]
fn a_process_of_the_session_writes_only_after_another_process_imported() {
    let directory = tempfile::tempdir().unwrap();
    let dump = directory.path().join("graph.jsonl");
    let source = db();
    run(
        &source,
        "UNWIND range(1, 100000) AS i INSERT (:N {i: i, s: 'a property that makes the dump long'})",
    );
    run(&source, "MATCH (n:N) WHERE id(n) % 2 = 1 DELETE n");
    source
        .export(std::fs::File::create(&dump).unwrap())
        .unwrap();
    let path = directory.path().join("graph.rhizodb");
    let holder = Arc::new(
        rhizodb::OpenOptions::new()
            .multi_process(true)
            .open(&path)
            .unwrap(),
    );
    let paused = directory.path().join("paused");
    let mut importer = paused_importer(&dump, &path, &paused);
    let imported = Arc::new(AtomicBool::new(false));
    let writer = {
        let holder = Arc::clone(&holder);
        let imported = Arc::clone(&imported);
        std::thread::spawn(move || {
            let mut ids = Vec::new();
            while !imported.load(Ordering::SeqCst) {
                ids.extend(ints(&run(&holder, "INSERT (n:Other) RETURN id(n)")));
            }
            ids
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    std::fs::remove_file(&paused).unwrap();
    assert!(importer.wait().unwrap().success());
    imported.store(true, Ordering::SeqCst);
    let ids = writer.join().unwrap();
    assert!(ids.iter().all(|id| *id >= 100000), "{ids:?}");
    drop(holder);
    let reopened = Database::open(&path).unwrap();
    run(&reopened, "MATCH (n:Other) DELETE n");
    assert_eq!(
        exported(&reopened).lines().skip(1).collect::<Vec<_>>(),
        std::fs::read_to_string(&dump)
            .unwrap()
            .lines()
            .skip(1)
            .collect::<Vec<_>>()
    );
}

#[test]
fn an_import_where_no_write_is_taken_fails_as_a_write_does() {
    let directory = tempfile::tempdir().unwrap();
    let source = db();
    run(&source, "INSERT (:A {x: 1})");
    let dump = exported(&source);
    let unread = || io::BufReader::new(io::Cursor::new(dump.clone().into_bytes()));
    let path = directory.path().join("read-only.rhizodb");
    drop(Database::open(&path).unwrap());
    let read_only = rhizodb::OpenOptions::new()
        .read_only(true)
        .open(&path)
        .unwrap();
    assert_eq!(
        read_only.import(unread()).unwrap_err().kind(),
        ErrorKind::ReadOnly
    );
    let replica = rhizodb::OpenOptions::new()
        .replica(true)
        .open(directory.path().join("replica.rhizodb"))
        .unwrap();
    assert_eq!(
        replica.import(unread()).unwrap_err().kind(),
        ErrorKind::NotWriter
    );
    let path = directory.path().join("fenced.rhizodb");
    Database::open(&path).unwrap().promote(1, b"w").unwrap();
    let fenced = Database::open(&path).unwrap();
    assert_eq!(
        fenced.import(unread()).unwrap_err().kind(),
        ErrorKind::NotWriter
    );
    fenced.promote(1, b"w").unwrap();
    fenced.import(unread()).unwrap();
    assert_eq!(exported(&fenced), dump);
}

fn header_only(next_node: &str, next_relationship: &str) -> String {
    format!(
        "{{\"type\":\"header\",\"format\":\"rhizodb-dump\",\"version\":1,\
         \"next_node_id\":{next_node},\"next_relationship_id\":{next_relationship}}}\n\
         {{\"type\":\"end\",\"nodes\":0,\"relationships\":0}}\n"
    )
}

#[test]
fn a_header_at_the_id_limit_imports_and_takes_no_new_element() {
    let max = i64::MAX.to_string();
    let db = imported(&header_only(&max, &max));
    assert_eq!(
        error_kind(&db, "INSERT (n) RETURN id(n)"),
        ErrorKind::IdSpaceExhausted
    );
    let again = imported(&exported(&db));
    assert_eq!(exported(&again), header_only(&max, &max));
    assert_eq!(
        error_kind(&again, "INSERT (n) RETURN id(n)"),
        ErrorKind::IdSpaceExhausted
    );
}

#[test]
fn the_last_ids_below_the_limit_are_given_once_and_their_export_imports() {
    let below = (i64::MAX - 1).to_string();
    let db = imported(&header_only(&below, &below));
    assert_eq!(ints(&run(&db, "INSERT (n) RETURN id(n)")), [i64::MAX - 1]);
    assert_eq!(
        error_kind(&db, "INSERT (n) RETURN id(n)"),
        ErrorKind::IdSpaceExhausted
    );
    assert_eq!(
        ints(&run(&db, "MATCH (n) INSERT (n)-[r:R]->(n) RETURN id(r)")),
        [i64::MAX - 1]
    );
    assert_eq!(
        error_kind(&db, "MATCH (n) INSERT (n)-[r:R]->(n) RETURN id(r)"),
        ErrorKind::IdSpaceExhausted
    );
    assert_eq!(ints(&run(&db, "MATCH (n) RETURN count(n)")), [1]);
    let dump = exported(&db);
    let copy = imported(&dump);
    assert_eq!(exported(&copy), dump);
    assert_eq!(
        ints(&run(&copy, "MATCH (n)-[r]->(n) RETURN id(r)")),
        [i64::MAX - 1]
    );
    assert_eq!(
        error_kind(&copy, "INSERT (n) RETURN id(n)"),
        ErrorKind::IdSpaceExhausted
    );
}

#[test]
fn a_header_past_the_id_limit_fails_as_an_invalid_dump() {
    let past = (i64::MAX as u64 + 1).to_string();
    assert_eq!(
        import_error(&header_only(&past, "0")),
        ErrorKind::InvalidDump
    );
    assert_eq!(
        import_error(&header_only("0", &past)),
        ErrorKind::InvalidDump
    );
}

#[test]
fn version_three_adds_points_and_only_a_dump_with_one_takes_it() {
    let db = imported(WITH_POINTS);
    assert_eq!(
        run(&db, "MATCH (n) WHERE n.at IS NOT NULL RETURN n.at, n.route"),
        [[
            Value::Point(Point::new(Crs::Wgs84, &[-0.0, 51.5]).unwrap()),
            Value::List(vec![
                Value::Point(Point::new(Crs::Cartesian3d, &[1.0, 2.0, 3.0]).unwrap()),
                Value::Point(Point::new(Crs::Wgs84_3d, &[180.0, -90.0, 1e300]).unwrap()),
            ]),
        ]]
    );
    assert_eq!(
        single(&db, "MATCH ()-[r:SEES]->() RETURN r.from"),
        Value::Point(Point::new(Crs::Cartesian, &[0.5, -2.0]).unwrap())
    );
    assert_eq!(exported(&db), WITH_POINTS);
    run(&db, "MATCH (n) WHERE n.at IS NOT NULL SET n.route = [1]");
    assert!(exported(&db).starts_with(r#"{"type":"header","format":"rhizodb-dump","version":3,"#));
    run(&db, "MATCH ()-[r:SEES]->() DELETE r");
    run(&db, "MATCH (n) WHERE n.at IS NOT NULL DETACH DELETE n");
    assert!(exported(&db).starts_with(r#"{"type":"header","format":"rhizodb-dump","version":3,"#));
}

#[test]
fn every_write_that_stores_a_newer_value_raises_the_dump_version() {
    let version = |db: &Database| {
        let dump = exported(db);
        dump[..dump.find(",\"next_node_id\"").unwrap()]
            .rsplit(':')
            .next()
            .unwrap()
            .to_string()
    };
    for (value, expected) in [
        ("point({x: 1, y: 2})", "3"),
        ("uuid('550e8400-e29b-41d4-a716-446655440000')", "4"),
        ("vector([1, 2], 2, INT8)", "5"),
    ] {
        for query in [
            "CREATE ({at: VALUE})",
            "CREATE ({at: [1, VALUE]})",
            "CREATE (n) SET n.at = VALUE",
            "CREATE (n) SET n += {at: VALUE}",
            "CREATE ()-[:R {at: VALUE}]->()",
            "CREATE ()-[r:R]->() SET r.at = VALUE",
            "CREATE ()-[r:R]->() SET r += {at: [VALUE]}",
            "MERGE (n {at: VALUE})",
        ] {
            if value.starts_with("vector(") && query.contains("VALUE]") {
                continue;
            }
            let query = query.replace("VALUE", value);
            let db = db();
            run(&db, "CREATE ({at: 1})-[:R {at: [2]}]->()");
            assert_eq!(version(&db), "1", "{query}");
            run(&db, &query);
            assert_eq!(version(&db), expected, "{query}");
            assert_eq!(version(&imported(&exported(&db))), expected, "{query}");
        }
    }
    let db = db();
    let mut tx = db.begin_write().unwrap();
    tx.execute("CREATE ({at: point({x: 1, y: 2})})", &Parameters::new())
        .unwrap();
    drop(tx);
    assert_eq!(version(&db), "1");
}

#[test]
fn version_four_adds_uuids_and_a_database_that_stored_one_keeps_it() {
    let db = imported(WITH_UUIDS);
    assert_eq!(
        single(&db, "MATCH (n:Place) RETURN n.id"),
        Value::Uuid("550e8400-e29b-41d4-a716-446655440000".parse().unwrap())
    );
    assert_eq!(exported(&db), WITH_UUIDS);
    run(&db, "MATCH (n:Place) REMOVE n.id");
    assert_eq!(
        exported(&db),
        WITH_POINTS.replacen("\"version\":3", "\"version\":4", 1)
    );
}

#[test]
fn version_five_adds_vectors_and_a_database_that_stored_one_keeps_it() {
    let db = imported(WITH_VECTORS);
    assert_eq!(
        run(&db, "MATCH (n:Doc) RETURN n.embedding, n.grades"),
        [[
            Value::Vector(Vector::from_floats(&[0.5, -1.0, 2.0], CoordinateType::Float32).unwrap()),
            Value::Vector(
                Vector::from_integers(&[-128, 0, 127], CoordinateType::Integer8).unwrap()
            ),
        ]]
    );
    assert_eq!(exported(&db), WITH_VECTORS);
    run(&db, "MATCH (n:Doc) REMOVE n.embedding, n.grades");
    assert_eq!(
        exported(&db),
        WITH_UUIDS.replacen("\"version\":4", "\"version\":5", 1)
    );
}

#[test]
fn a_copy_of_a_database_that_no_longer_holds_a_newer_value_exports_the_same_version() {
    for (fixture, tag, removal) in [
        (
            WITH_POINTS,
            "$point",
            "MATCH (n:Place)-[r:SEES]->() REMOVE n.at, n.route, r.from",
        ),
        (WITH_UUIDS, "$uuid", "MATCH (n:Place) REMOVE n.id"),
        (
            WITH_VECTORS,
            "$vector",
            "MATCH (n:Doc) REMOVE n.embedding, n.grades",
        ),
    ] {
        let db = imported(fixture);
        run(&db, removal);
        let dump = exported(&db);
        assert!(!dump.contains(tag), "{removal}: {dump}");
        assert_eq!(exported(&imported(&dump)), dump, "{removal}");
    }
}
