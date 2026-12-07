//! Opens database files read-only, in this process and in child processes, and checks that
//! read-only opens share a file, keep out an open that writes, refuse every write, and leave
//! every file as it was.

mod support;

use std::collections::BTreeMap;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::time::Duration;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Position;
use rhizodb::Procedure;
use rhizodb::Role;
use rhizodb::VectorMetric;
use support::*;

const DATABASE_ENV: &str = "RHIZODB_READ_ONLY_DATABASE";
const MODE_ENV: &str = "RHIZODB_READ_ONLY_MODE";

fn read_only() -> OpenOptions {
    OpenOptions::new().read_only(true)
}

/// Every file in `directory` with its bytes, but the side file of a multi-process session,
/// which a read-only open creates beside the database file and changes as processes join.
fn files(directory: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| !path.to_string_lossy().ends_with("-shm"))
        .map(|path| {
            let bytes = std::fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn graph_file() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = Database::open(&path).unwrap();
    db.create_property_index("item_i", IndexTarget::Label("Item"), "i")
        .unwrap();
    run(
        &db,
        "UNWIND range(1, 100) AS i INSERT (:Item {i: i, text: 'item ' + toString(i)})",
    );
    (directory, path)
}

/// Runs `run` on a thread of its own and fails, naming `what` and the files of `directory`, when
/// it has not returned within a minute, as a lock wait that never ends leaves it.
fn within<T: Send + 'static>(
    what: &str,
    directory: &Path,
    run: impl FnOnce() -> T + Send + 'static,
) -> T {
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done.send(run());
    });
    finished
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| {
            let names: Vec<_> = std::fs::read_dir(directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            panic!("{what} did not return within a minute, as a lock wait that never ends leaves it; the directory holds {names:?}")
        })
}

fn count(db: &Database) -> i64 {
    ints(&run(db, "MATCH (n:Item) RETURN count(n)"))[0]
}

#[test]
fn a_read_only_database_refuses_every_write_serves_every_read_and_changes_no_file() {
    let (directory, path) = graph_file();
    let backup = tempfile::tempdir().unwrap();
    let before = files(directory.path());
    let writer = Database::in_memory().unwrap();
    run(&writer, "INSERT (:Item {i: 0})");
    let changes = writer.changes_since(&Position::start(), 1 << 20).unwrap();
    let mut dump = Vec::new();
    writer.export(&mut dump).unwrap();
    {
        let db = read_only().open(&path).unwrap();
        let none = Parameters::new();
        let refusals = [
            ("execute", db.execute("INSERT (:Item)", &none).map(drop)),
            ("begin_write", db.begin_write().map(drop)),
            (
                "create_property_index",
                db.create_property_index("other", IndexTarget::Label("Item"), "text"),
            ),
            (
                "create_keyword_index",
                db.create_keyword_index("words", IndexTarget::Label("Item"), &["text"]),
            ),
            (
                "create_vector_index",
                db.create_vector_index(
                    "near",
                    IndexTarget::Label("Item"),
                    "v",
                    2,
                    VectorMetric::Cosine,
                ),
            ),
            ("drop_index", db.drop_index("item_i").map(drop)),
            ("compact", db.compact()),
            ("import", db.import(dump.as_slice())),
            ("acknowledge", db.acknowledge(b"peer", &db.position())),
            ("forget_peer", db.forget_peer(b"peer").map(drop)),
            ("apply", db.apply(&changes).map(drop)),
            ("promote", db.promote(1, b"writer").map(drop)),
            ("demote", db.demote(Duration::ZERO).map(drop)),
            (
                "install_snapshot",
                read_only()
                    .install_snapshot(directory.path().join("installed.rhizodb"), &[][..])
                    .map(drop),
            ),
        ];
        for (call, result) in refusals {
            let error = result.expect_err(call);
            assert_eq!(error.kind(), ErrorKind::ReadOnly, "{call}: {error}");
        }
        assert_eq!(
            db.execute("INSERT (:Item)", &none).unwrap_err().kind(),
            ErrorKind::ReadOnly,
            "a refused demotion leaves writes refused as read-only"
        );
        let error = read_only().open(&path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
        assert_eq!(count(&db), 100);
        assert_eq!(
            db.role(),
            Role::Writer,
            "the role the file records, though it refuses writes"
        );
        assert_eq!(
            ints(&run(&db, "MATCH (n:Item {i: 42}) RETURN n.i")),
            [42],
            "the property index serves reads"
        );
        let snapshot = db.begin_read().unwrap();
        assert_eq!(
            ints(
                snapshot
                    .execute("MATCH (n) RETURN count(n)", &none)
                    .unwrap()
                    .rows()
            ),
            [100]
        );
        drop(snapshot);
        let mut exported = Vec::new();
        db.export(&mut exported).unwrap();
        let copy = Database::in_memory().unwrap();
        copy.import(exported.as_slice()).unwrap();
        assert_eq!(count(&copy), 100);
        let stream = db.snapshot().unwrap();
        let mut bytes = vec![0; usize::try_from(stream.len()).unwrap()];
        let mut offset = 0;
        while offset < bytes.len() {
            offset += stream.read_at(offset as u64, &mut bytes[offset..]).unwrap();
        }
        drop(stream);
        let installed = backup.path().join("installed.rhizodb");
        assert_eq!(
            count(&Database::install_snapshot(&installed, bytes.as_slice()).unwrap()),
            100
        );
        let backed_up = backup.path().join("backup.rhizodb");
        db.backup_to(&backed_up).unwrap();
        assert_eq!(count(&Database::open(&backed_up).unwrap()), 100);
        assert!(db.stats().unwrap().file_bytes > 0);
        db.check().unwrap();
        db.register_procedure(Procedure::new("test.nothing", |_| Ok(Vec::new().into())))
            .unwrap();
        assert_eq!(db.changes_since(&db.position(), 1 << 20).unwrap().len(), 0);
    }
    let error = read_only().replica(true).open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotReplica, "{error}");
    assert_eq!(files(directory.path()), before);
}

#[test]
fn a_read_only_open_creates_no_file_where_there_is_no_database() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.rhizodb");
    let empty = directory.path().join("empty.rhizodb");
    std::fs::write(&empty, b"").unwrap();
    let before = files(directory.path());
    for path in [&missing, &empty] {
        let error = read_only().open(path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DatabaseNotFound, "{error}");
        let error = read_only().create(true).open(path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DatabaseNotFound, "{error}");
    }
    assert_eq!(files(directory.path()), before);
    assert_eq!(
        read_only().in_memory().unwrap_err().kind(),
        ErrorKind::DatabaseNotFound
    );
}

#[test]
fn a_file_in_an_older_graph_format_fails_to_open_read_only_and_stays_as_it_was() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format-13.db"),
        &path,
    )
    .unwrap();
    let before = files(directory.path());
    let error = read_only().open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ReadOnly, "{error}");
    assert_eq!(files(directory.path()), before);
    let upgraded = Database::open(&path).unwrap();
    drop(upgraded);
    read_only().open(&path).unwrap();
}

#[test]
#[ignore = "child process of the read-only process tests, selected by RHIZODB_READ_ONLY_DATABASE"]
fn read_only_child() {
    let Ok(path) = std::env::var(DATABASE_ENV) else {
        return;
    };
    let db = match std::env::var(MODE_ENV).as_deref() {
        Ok("crash") => {
            let db = Database::open(&path).unwrap();
            run(&db, "UNWIND range(101, 150) AS i INSERT (:Item {i: i})");
            std::process::exit(0);
        }
        Ok("write") => Database::open(&path).unwrap(),
        _ => read_only().open(&path).unwrap(),
    };
    let mut stdout = std::io::stdout();
    writeln!(stdout, "ready {}", count(&db)).unwrap();
    stdout.flush().unwrap();
    let mut rest = Vec::new();
    std::io::stdin().read_to_end(&mut rest).unwrap();
    writeln!(stdout, "still {}", count(&db)).unwrap();
    stdout.flush().unwrap();
}

/// A child process that holds the database open until it is told to close it.
struct Holder {
    child: Child,
    stdout: BufReader<ChildStdout>,
}

impl Holder {
    fn spawn(path: &Path, mode: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["read_only_child", "--exact", "--ignored", "--nocapture"])
            .env(DATABASE_ENV, path)
            .env(MODE_ENV, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut holder = Self { child, stdout };
        assert_eq!(holder.line_starting("ready "), "100");
        holder
    }

    fn line_starting(&mut self, prefix: &str) -> String {
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "the child exited before printing {prefix:?}"
            );
            if let Some(rest) = line.trim_end().strip_prefix(prefix) {
                return rest.to_owned();
            }
        }
    }

    /// Lets the child read once more and close the database, and waits for it to exit.
    fn close(mut self) {
        drop(self.child.stdin.take());
        assert_eq!(self.line_starting("still "), "100");
        assert!(self.child.wait().unwrap().success());
    }
}

impl Holder {
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// Starts a read-only child and kills it after `delay`, wherever its open has got to.
fn kill_while_opening(path: &Path, delay: Duration) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["read_only_child", "--exact", "--ignored", "--nocapture"])
        .env(DATABASE_ENV, path)
        .env(MODE_ENV, "read")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(delay);
    child.kill().unwrap();
    child.wait().unwrap();
}

fn next(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *seed;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[test]
fn read_only_processes_killed_at_any_point_leave_the_session_to_the_rest_and_then_to_a_writer() {
    let (directory, path) = graph_file();
    let before = files(directory.path());
    let mut seed = seed();
    let mut holders: Vec<Holder> = (0..3).map(|_| Holder::spawn(&path, "read")).collect();
    for round in 0..8 {
        let victim = (next(&mut seed) % holders.len() as u64) as usize;
        holders.swap_remove(victim).kill();
        kill_while_opening(&path, Duration::from_millis(next(&mut seed) % 40));
        holders.push(Holder::spawn(&path, "read"));
        assert_eq!(
            count(&read_only().open(&path).unwrap()),
            100,
            "round {round}"
        );
        let error = Database::open(&path).unwrap_err();
        assert_eq!(
            error.kind(),
            ErrorKind::DatabaseAlreadyOpen,
            "round {round}: {error}"
        );
    }
    for holder in holders {
        holder.kill();
    }
    kill_while_opening(&path, Duration::from_millis(next(&mut seed) % 40));
    assert_eq!(files(directory.path()), before);
    assert_eq!(count(&Database::open(&path).unwrap()), 100);
}

#[test]
fn an_open_by_a_new_name_is_refused_while_a_session_holds_the_file_by_its_old_one() {
    let (directory, path) = graph_file();
    let holder = Holder::spawn(&path, "read");
    let renamed = directory.path().join("renamed.rhizodb");
    std::fs::rename(&path, &renamed).unwrap();
    let error = read_only().open(&renamed).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
    let error = Database::open(&renamed).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
    holder.close();
    assert_eq!(count(&read_only().open(&renamed).unwrap()), 100);
}

impl Drop for Holder {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

#[test]
fn read_only_processes_share_the_file_and_keep_out_a_writer_that_keeps_them_out() {
    let (directory, path) = graph_file();
    let before = files(directory.path());
    let first = Holder::spawn(&path, "read");
    let second = Holder::spawn(&path, "read");
    assert_eq!(count(&read_only().open(&path).unwrap()), 100);
    let error = Database::open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
    first.close();
    let error = Database::open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
    second.close();
    assert_eq!(files(directory.path()), before);
    let writer = Holder::spawn(&path, "write");
    let error = read_only().open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::DatabaseAlreadyOpen, "{error}");
    writer.close();
    assert_eq!(count(&read_only().open(&path).unwrap()), 100);
}

#[test]
fn a_file_of_an_older_engine_minor_is_read_as_it_is_and_left_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/engine-1-1.rhizodb"),
        &path,
    )
    .unwrap();
    let before = files(directory.path());
    // The engine reads the old minor without a rewrite, so the open reaches the graph, which
    // refuses the fixture's older graph format.
    let error = read_only().open(&path).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::ReadOnly, "{error}");
    assert!(error.to_string().contains("older format"), "{error}");
    assert_eq!(files(directory.path()), before);
}

#[test]
fn a_read_only_open_after_a_writer_exits_without_closing_replays_its_commits_where_it_can_sync() {
    let (directory, path) = graph_file();
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["read_only_child", "--exact", "--ignored", "--nocapture"])
        .env(DATABASE_ENV, &path)
        .env(MODE_ENV, "crash")
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    let before = files(directory.path());
    let opened = {
        let path = path.clone();
        within("a read-only open", directory.path(), move || {
            read_only().open(&path)
        })
    };
    if cfg!(windows) {
        let error = opened.map(drop).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::ReadOnly, "{error}");
    } else {
        let db = opened.unwrap();
        assert_eq!(count(&db), 150);
        db.check().unwrap();
    }
    assert_eq!(files(directory.path()), before);
    let reopened = within("an open for writing", directory.path(), move || {
        Database::open(&path)
    });
    assert_eq!(count(&reopened.unwrap()), 150);
}

/// A range lock over every byte of the file, which a mount that forwards a whole-file lock as a
/// range lock takes on the file it serves, keeps out a writer, a writer that joins a session
/// included, while it is a reader's shared one, and a writer keeps it out in turn. A read-only open
/// opens beside such a reader and is refused beside such a writer.
/// Where it expects the file free it waits for the lock, since a child that another test spawns
/// holds a copy of every descriptor of this process until it runs its program.
#[cfg(target_os = "linux")]
#[test]
fn a_whole_file_lock_that_a_mount_forwards_as_a_range_lock_keeps_writers_out() {
    use rhizodb_shm::Lock;
    let (_directory, path) = graph_file();
    let forwarded = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    let every_byte = i64::MAX as u64;
    let try_take = |kind| rhizodb_shm::try_lock(&forwarded, 0, every_byte, kind).unwrap();
    let take = |kind| rhizodb_shm::lock(&forwarded, 0, every_byte, kind).unwrap();
    let refused = |options: OpenOptions, what: &str| {
        let error = options
            .open(&path)
            .err()
            .unwrap_or_else(|| panic!("{what} opened beside a forwarded lock"));
        assert_eq!(
            error.kind(),
            ErrorKind::DatabaseAlreadyOpen,
            "{what}: {error}"
        );
    };
    let writer = Database::open(&path).unwrap();
    assert!(
        !try_take(Lock::Shared),
        "a reader through a mount locked the file beside a writer"
    );
    drop(writer);
    take(Lock::Exclusive);
    refused(
        read_only(),
        "a read-only open beside a writer through a mount",
    );
    take(Lock::Shared);
    refused(OpenOptions::new(), "a writer");
    assert_eq!(count(&read_only().open(&path).unwrap()), 100);
    let session = Holder::spawn(&path, "read");
    refused(
        OpenOptions::new().multi_process(true),
        "a writer of the session",
    );
    rhizodb_shm::unlock(&forwarded, 0, every_byte).unwrap();
    drop(OpenOptions::new().multi_process(true).open(&path).unwrap());
    session.close();
}
