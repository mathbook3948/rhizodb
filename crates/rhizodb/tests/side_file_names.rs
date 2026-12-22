//! Opens databases whose names lie where another database of the same directory keeps a file
//! beside its own (its session's side file, a segment of its log, the name its creation is
//! staged under), and checks that every way to open refuses the path before it writes or removes
//! anything, while a file that merely has such a name and holds no database refuses nothing.

mod support;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use rhizodb::Database;
use rhizodb::Error;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use support::*;

const SIDE: &str = "graph-shm";
const SEGMENT: &str = "graph-wal-0000000000000001";
const STAGING: &str = ".graph.creating";

const REPLICA: &str = "an open as a replica";

type Way = (&'static str, fn(&Path) -> Result<Database, Error>);

fn install(path: &Path) -> Result<Database, Error> {
    let source = db();
    run(&source, "INSERT (:Installed)");
    let mut bytes = Vec::new();
    source
        .snapshot()
        .unwrap()
        .reader()
        .read_to_end(&mut bytes)
        .unwrap();
    OpenOptions::new()
        .force_install(true)
        .install_snapshot(path, bytes.as_slice())
}

/// Every way to open a path that writes, which also creates the file when there is none.
const WRITING: [Way; 4] = [
    ("an open", |path| Database::open(path)),
    ("an open for several processes", |path| {
        OpenOptions::new().multi_process(true).open(path)
    }),
    (REPLICA, |path| OpenOptions::new().replica(true).open(path)),
    ("an install of a snapshot", install),
];

/// Every way to open a path that needs a file there.
const READING: [Way; 2] = [
    ("a read-only open", |path| {
        OpenOptions::new().read_only(true).open(path)
    }),
    ("a read-only open for several processes", |path| {
        OpenOptions::new()
            .read_only(true)
            .multi_process(true)
            .open(path)
    }),
];

/// Every way to open a file that a writer wrote, which opens as a replica only once demoted.
fn ways_to_a_written_file() -> Vec<Way> {
    WRITING
        .into_iter()
        .filter(|(way, _)| *way != REPLICA)
        .chain(READING)
        .collect()
}

/// Creates a database of `items` items at `path` and closes it.
fn database_at(path: &Path, items: i64) {
    let db = Database::open(path).unwrap();
    run(
        &db,
        &format!("UNWIND range(1, {items}) AS i INSERT (:Item {{i: i}})"),
    );
}

/// Puts the file of a closed database of `items` items at `path`, whatever name `path` has.
fn database_file_at(path: &Path, items: i64) {
    let apart = tempfile::tempdir().unwrap();
    let built = apart.path().join("built");
    database_at(&built, items);
    std::fs::copy(built, path).unwrap();
}

fn items(path: &Path) -> i64 {
    let db = Database::open(path).unwrap();
    ints(&run(&db, "MATCH (n:Item) RETURN count(n)"))[0]
}

fn files(directory: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

/// Checks that each of `ways` refuses `path` with [`ErrorKind::Storage`] and leaves every file
/// of `directory` as it was.
fn assert_refused(directory: &Path, path: &Path, ways: &[Way], case: &str) {
    let before = files(directory);
    for (way, open) in ways {
        let name = path.file_name().unwrap().to_str().unwrap();
        match open(path) {
            Ok(_) => panic!("{case}: {way} of {name} was accepted"),
            Err(error) => assert_eq!(
                error.kind(),
                ErrorKind::Storage,
                "{case}: {way} of {name}: {error}"
            ),
        }
        let after = files(directory);
        assert_eq!(
            after.keys().collect::<Vec<_>>(),
            before.keys().collect::<Vec<_>>(),
            "{case}: {way} of {name} added or removed a file"
        );
        assert!(
            after == before,
            "{case}: {way} of {name} wrote to a file it refused"
        );
    }
}

#[test]
fn a_path_where_another_database_keeps_a_file_is_refused_and_nothing_is_written() {
    for kept in [SIDE, SEGMENT, STAGING] {
        let directory = tempfile::tempdir().unwrap();
        database_at(&directory.path().join("graph"), 100);
        let path = directory.path().join(kept);
        assert_refused(directory.path(), &path, &WRITING, "no file at the path");

        database_file_at(&path, 7);
        let ways = ways_to_a_written_file();
        assert_refused(directory.path(), &path, &ways, "a database at the path");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}

#[test]
fn a_path_whose_side_file_or_log_segment_name_holds_a_database_is_refused_and_nothing_is_written() {
    for kept in [SIDE, SEGMENT] {
        let directory = tempfile::tempdir().unwrap();
        let other = directory.path().join(kept);
        database_at(&other, 100);
        let path = directory.path().join("graph");
        assert_refused(directory.path(), &path, &WRITING, "no file at the path");
        assert_eq!(items(&other), 100, "the database named {kept}");

        database_file_at(&path, 7);
        let ways = ways_to_a_written_file();
        assert_refused(directory.path(), &path, &ways, "a database at the path");

        std::fs::rename(&other, directory.path().join("moved")).unwrap();
        assert_eq!(items(&path), 7, "the database beside the one named {kept}");
        assert_eq!(items(&directory.path().join("moved")), 100);
    }
}

#[test]
fn a_database_is_never_created_under_a_name_that_stages_the_creation_of_another() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(STAGING);
    assert_refused(directory.path(), &path, &WRITING, "no file beside the path");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn a_file_that_holds_no_database_never_refuses_a_database_named_after_it() {
    for name in [SIDE, SEGMENT] {
        for (way, open) in WRITING {
            let directory = tempfile::tempdir().unwrap();
            let notes = directory.path().join("graph");
            std::fs::write(&notes, vec![b'n'; 10_000]).unwrap();
            let path = directory.path().join(name);
            let db = open(&path).unwrap_or_else(|error| panic!("{way} of {name}: {error}"));
            drop(db);
            Database::open(&path).unwrap_or_else(|error| panic!("a second open: {error}"));
            assert_eq!(std::fs::read(&notes).unwrap(), vec![b'n'; 10_000]);
        }
    }
}

#[test]
fn files_of_a_databases_own_names_that_hold_no_database_never_refuse_it() {
    let leftovers: [(&str, &[u8]); 3] = [
        (SIDE, &[b's'; 10_000]),
        (SEGMENT, &[]),
        (STAGING, &[b'c'; 10_000]),
    ];
    let written = ways_to_a_written_file().into_iter().map(|way| (way, true));
    let missing = WRITING.into_iter().map(|way| (way, false));
    for ((way, open), stored) in written.chain(missing) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph");
        if stored {
            database_at(&path, 100);
        }
        for (name, bytes) in leftovers {
            std::fs::write(directory.path().join(name), bytes).unwrap();
        }
        let db = open(&path).unwrap_or_else(|error| panic!("{way}, stored {stored}: {error}"));
        drop(db);
    }
}

#[test]
fn a_staging_file_that_an_interrupted_creation_left_whole_never_refuses_the_database() {
    for (way, open) in WRITING {
        let directory = tempfile::tempdir().unwrap();
        database_file_at(&directory.path().join(STAGING), 0);
        let path = directory.path().join("graph");
        let db = open(&path).unwrap_or_else(|error| panic!("{way}: {error}"));
        drop(db);
        Database::open(&path).unwrap_or_else(|error| panic!("a second open after {way}: {error}"));
    }
}

#[test]
fn processes_of_one_session_open_the_database_beside_its_live_side_file_and_log() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    let shared = OpenOptions::new().multi_process(true);
    let writer = shared.open(&path).unwrap();
    run(&writer, "INSERT (:Item)");
    assert!(directory.path().join(SIDE).exists());
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["session_child", "--exact", "--ignored", "--nocapture"])
        .env(DATABASE_ENV, &path)
        .status()
        .unwrap();
    assert!(status.success());
}

const DATABASE_ENV: &str = "RHIZODB_SIDE_FILE_NAMES_DATABASE";

#[test]
#[ignore = "child process of the side file name tests, selected by RHIZODB_SIDE_FILE_NAMES_DATABASE"]
fn session_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let joined = OpenOptions::new().multi_process(true).open(&path).unwrap();
    assert_eq!(
        ints(&run(&joined, "MATCH (n:Item) RETURN count(n)")),
        [1],
        "a process that joins the session"
    );
    drop(joined);
    let reader = OpenOptions::new()
        .read_only(true)
        .multi_process(true)
        .open(&path)
        .unwrap();
    assert_eq!(ints(&run(&reader, "MATCH (n:Item) RETURN count(n)")), [1]);
}

/// A volume that tells letter case apart keeps `graph-SHM` as a file of its own, which no open of
/// `graph` touches.
#[cfg(target_os = "linux")]
#[test]
fn a_name_in_another_letter_case_is_a_database_of_its_own_where_the_volume_tells_case_apart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph");
    let other = directory.path().join("graph-SHM");
    database_at(&path, 100);
    database_at(&other, 7);
    assert_eq!(items(&path), 100);
    assert_eq!(items(&other), 7);
    let shared = OpenOptions::new().multi_process(true);
    drop(shared.open(&path).unwrap());
    drop(shared.open(&other).unwrap());
    assert_eq!(items(&other), 7);
}

/// A volume that ignores letter case stores `graph-SHM` where `graph` keeps its side file.
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn a_name_in_another_letter_case_is_refused_where_the_volume_ignores_case() {
    for kept in ["graph-SHM", "GRAPH-WAL-0000000000000001", ".Graph.Creating"] {
        let directory = tempfile::tempdir().unwrap();
        database_at(&directory.path().join("graph"), 100);
        let path = directory.path().join(kept);
        assert_refused(directory.path(), &path, &WRITING, "no file at the path");
    }
    let directory = tempfile::tempdir().unwrap();
    database_at(&directory.path().join("Graph-SHM"), 100);
    let path = directory.path().join("graph");
    assert_refused(directory.path(), &path, &WRITING, "no file at the path");
}
