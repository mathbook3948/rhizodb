//! Host code that the database calls back: procedure bodies that fail, panic, or use the
//! database they run in, and readers and writers of dumps and snapshots that panic. After each,
//! every lock must be given back, the next writer on any thread or process must get in, and the
//! file must reopen and pass the check.

mod support;

use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::IndexTarget;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use rhizodb::Procedure;
use rhizodb::ProcedureOutput;
use rhizodb::Value;
use rhizodb::ValueType;
use support::*;

const CHILD_DATABASE_ENV: &str = "RHIZODB_HOST_CALLBACK_DATABASE";

/// Runs `work` on its own thread and fails the test when it has not ended within 60 s, so a
/// lock that was never given back fails instead of hanging.
fn within<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (send, receive) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(catch_unwind(AssertUnwindSafe(work)));
    });
    match receive.recv_timeout(Duration::from_secs(60)) {
        Ok(Ok(value)) => value,
        Ok(Err(panic)) => std::panic::resume_unwind(panic),
        Err(_) => panic!("the work did not end within 60 s, so a lock was kept"),
    }
}

fn kind<T>(result: Result<T, rhizodb::Error>) -> Result<(), ErrorKind> {
    result.map(drop).map_err(|error| error.kind())
}

fn reopens_whole(path: &std::path::Path) {
    let db = Database::open(path).unwrap();
    db.check().unwrap();
    run(&db, "INSERT (:AfterReopen)");
}

fn exploding() -> Procedure {
    Procedure::new("host.boom", |args| match args.first() {
        Some(Value::Integer(7)) | Some(Value::Null) | None => panic!("a host procedure panicked"),
        _ => Ok(vec![vec![Value::Integer(1)]].into()),
    })
    .parameter("i", ValueType::Any)
    .output("r")
}

#[test]
fn a_panicking_procedure_rolls_its_write_back_and_gives_every_lock_back() {
    for options in [OpenOptions::new(), parallel_options()] {
        for how in ["write query", "write transaction", "read transaction"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("graph.rhizodb");
            let opened = options.clone();
            let at = path.clone();
            within(move || {
                let db = opened.open(&at).unwrap();
                run(&db, "UNWIND range(1, 20) AS i INSERT (:A {i: i})");
                db.register_procedure(exploding()).unwrap();
                let panicked = catch_unwind(AssertUnwindSafe(|| {
                    match how {
                    "write query" => drop(db.execute(
                        "MATCH (a:A) SET a.touched = true WITH a CALL host.boom(a.i) YIELD r RETURN count(r)",
                        &Parameters::new(),
                    )),
                    "write transaction" => {
                        let mut tx = db.begin_write().unwrap();
                        tx.execute("INSERT (:InTransaction)", &Parameters::new())
                            .unwrap();
                        let panicked = catch_unwind(AssertUnwindSafe(|| {
                            drop(tx.execute("CALL host.boom(null) YIELD r RETURN r", &Parameters::new()))
                        }));
                        assert_eq!(
                            kind(tx.execute("RETURN 1", &Parameters::new())),
                            Err(ErrorKind::TransactionAborted)
                        );
                        assert_eq!(kind(tx.commit()), Err(ErrorKind::TransactionAborted));
                        if let Err(panic) = panicked {
                            std::panic::resume_unwind(panic);
                        }
                    }
                    _ => {
                        let tx = db.begin_read().unwrap();
                        let panicked = catch_unwind(AssertUnwindSafe(|| {
                            drop(tx.execute("CALL host.boom(null) YIELD r RETURN r", &Parameters::new()))
                        }));
                        let counted = tx.execute("MATCH (a:A) RETURN count(a)", &Parameters::new()).unwrap();
                        assert_eq!(ints(counted.rows()), [20]);
                        if let Err(panic) = panicked {
                            std::panic::resume_unwind(panic);
                        }
                    }
                }
                }));
                assert!(panicked.is_err(), "{how}: the procedure did not panic");
                assert_eq!(
                    ints(&run(&db, "MATCH (a:A) WHERE a.touched RETURN count(a)")),
                    [0]
                );
                assert_eq!(
                    ints(&run(&db, "MATCH (n:InTransaction) RETURN count(n)")),
                    [0]
                );
                std::thread::scope(|scope| {
                    scope
                        .spawn(|| run(&db, "INSERT (:FromAnotherThread)"))
                        .join()
                        .unwrap();
                });
                run(&db, "INSERT (:FromThisThread)");
                assert_eq!(
                    ints(&run(
                        &db,
                        "MATCH (a:A), (b:A) WHERE a.i < 3 RETURN count(*)"
                    )),
                    [40]
                );
                db.check().unwrap();
            });
            reopens_whole(&path);
        }
    }
}

#[test]
fn a_procedure_runs_on_the_thread_of_its_query() {
    let db = parallel_options().in_memory().unwrap();
    run(&db, "UNWIND range(1, 500) AS i INSERT (:A {i: i})");
    let threads = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let seen = Arc::clone(&threads);
    db.register_procedure(
        Procedure::new("host.where", move |_| {
            seen.lock().unwrap().insert(std::thread::current().id());
            Ok(vec![vec![Value::Integer(1)]].into())
        })
        .parameter("i", ValueType::Any)
        .output("r"),
    )
    .unwrap();
    for query in [
        "MATCH (a:A) CALL host.where(a.i) YIELD r RETURN count(r)",
        "MATCH (a:A), (b:A) WHERE b.i < 3 CALL host.where(a.i) YIELD r RETURN count(r)",
        "MATCH (a:A) WHERE EXISTS { CALL host.where(a.i) YIELD r RETURN r } RETURN count(a)",
    ] {
        run(&db, query);
    }
    assert_eq!(
        *threads.lock().unwrap(),
        std::collections::HashSet::from([std::thread::current().id()])
    );
}

type Reached = Arc<Mutex<Weak<Database>>>;

/// A procedure that runs `action` on the database it reaches through a `Weak`, and returns
/// whether it succeeded or the kind it failed with.
fn reentering(reached: &Reached, action: &'static str) -> Procedure {
    let reached = Arc::clone(reached);
    Procedure::new("host.reenter", move |_| {
        let db = reached
            .lock()
            .unwrap()
            .upgrade()
            .ok_or("the database closed")?;
        let outcome = match action {
            "read" => kind(db.execute("MATCH (n) RETURN count(n)", &Parameters::new())),
            "write" => kind(db.execute("INSERT (:Inner)", &Parameters::new())),
            "begin_read" => kind(db.begin_read()),
            "begin_write" => kind(db.begin_write()),
            "compact" => kind(db.compact()),
            "check" => kind(db.check()),
            "stats" => kind(db.stats()),
            "snapshot" => kind(db.snapshot()),
            "export" => kind(db.export(Vec::new())),
            "create_index" => kind(db.create_property_index("by_x", IndexTarget::Label("A"), "x")),
            "demote" => kind(db.demote(Duration::from_millis(100))),
            "register" => {
                kind(db.register_procedure(Procedure::new("host.other", |_| {
                    Ok(ProcedureOutput::new())
                })))
            }
            other => unreachable!("{other}"),
        };
        Ok(vec![vec![Value::String(format!("{outcome:?}"))]].into())
    })
    .output("r")
}

#[test]
fn a_procedure_that_uses_its_own_database_gets_the_kinds_its_thread_would() {
    let writes = "Err(WriteTransactionOnThisThread)";
    for (action, while_writing) in [
        ("read", "Ok(())"),
        ("write", writes),
        ("begin_read", "Ok(())"),
        ("begin_write", writes),
        ("compact", writes),
        ("check", writes),
        ("stats", "Ok(())"),
        ("snapshot", "Ok(())"),
        ("export", "Ok(())"),
        ("create_index", writes),
        ("demote", writes),
        ("register", "Ok(())"),
    ] {
        for writing in [true, false] {
            within(move || {
                let directory = tempfile::tempdir().unwrap();
                let db = Arc::new(Database::open(directory.path().join("graph.rhizodb")).unwrap());
                run(&db, "INSERT (:A {x: 1})");
                let reached: Reached = Arc::new(Mutex::new(Arc::downgrade(&db)));
                db.register_procedure(reentering(&reached, action)).unwrap();
                let query = if writing {
                    "INSERT (:B) WITH 1 AS one CALL host.reenter() YIELD r RETURN r"
                } else {
                    "CALL host.reenter() YIELD r RETURN r"
                };
                let want = if writing { while_writing } else { "Ok(())" };
                assert_eq!(
                    run(&db, query),
                    [vec![Value::String(want.to_owned())]],
                    "{action} while the query {}",
                    if writing { "writes" } else { "reads" }
                );
                db.check().unwrap();
            });
        }
    }
}

#[test]
fn a_procedure_that_holds_its_database_keeps_the_file_open_and_one_that_holds_a_weak_does_not() {
    let directory = tempfile::tempdir().unwrap();
    let held = directory.path().join("held.rhizodb");
    {
        let db = Arc::new(Database::open(&held).unwrap());
        let captured = Arc::clone(&db);
        db.register_procedure(
            Procedure::new("host.count", move |_| {
                Ok(captured
                    .execute("MATCH (n) RETURN count(n)", &Parameters::new())?
                    .rows()
                    .to_vec()
                    .into())
            })
            .output("n"),
        )
        .unwrap();
        assert_eq!(ints(&run(&db, "CALL host.count() YIELD n RETURN n")), [0]);
    }
    assert_eq!(
        Database::open(&held).unwrap_err().kind(),
        ErrorKind::DatabaseAlreadyOpen
    );
    let weak = directory.path().join("weak.rhizodb");
    {
        let db = Arc::new(Database::open(&weak).unwrap());
        let reached = Arc::downgrade(&db);
        db.register_procedure(
            Procedure::new("host.count", move |_| {
                let db = reached.upgrade().ok_or("the database closed")?;
                Ok(db
                    .execute("MATCH (n) RETURN count(n)", &Parameters::new())?
                    .rows()
                    .to_vec()
                    .into())
            })
            .output("n"),
        )
        .unwrap();
        assert_eq!(ints(&run(&db, "CALL host.count() YIELD n RETURN n")), [0]);
    }
    reopens_whole(&weak);
}

struct PanicsAtRead<R> {
    inner: R,
    reads: usize,
    at: usize,
}

impl<R: std::io::Read> std::io::Read for PanicsAtRead<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.reads += 1;
        assert!(self.reads != self.at, "a host reader panicked");
        let end = buffer.len().min(4096);
        self.inner.read(&mut buffer[..end])
    }
}

struct PanicsAtWrite(usize);

impl std::io::Write for PanicsAtWrite {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0 -= 1;
        assert!(self.0 != 0, "a host writer panicked");
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_reader_or_writer_that_panics_gives_every_lock_back() {
    let source = db();
    run(
        &source,
        "UNWIND range(1, 40000) AS i INSERT (:N {i: i, s: 'a property that makes the dump long'})",
    );
    let mut dump = Vec::new();
    source.export(&mut dump).unwrap();
    for exported in [1, 2, 50] {
        assert!(catch_unwind(AssertUnwindSafe(|| source.export(PanicsAtWrite(exported)))).is_err());
        std::thread::scope(|scope| {
            scope
                .spawn(|| run(&source, "INSERT (:AfterExport)"))
                .join()
                .unwrap();
        });
    }
    let dump = Arc::new(dump);
    for multi_process in [false, true] {
        for (at, committed) in [(1, false), (600, true)] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("graph.rhizodb");
            let (at_path, dump) = (path.clone(), Arc::clone(&dump));
            within(move || {
                let db = Arc::new(
                    OpenOptions::new()
                        .multi_process(multi_process)
                        .open(&at_path)
                        .unwrap(),
                );
                let waiting = {
                    let db = Arc::clone(&db);
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(50));
                        run(&db, "INSERT (:Waiter)");
                    })
                };
                let reader = std::io::BufReader::new(PanicsAtRead {
                    inner: std::io::Cursor::new(dump.to_vec()),
                    reads: 0,
                    at,
                });
                assert!(catch_unwind(AssertUnwindSafe(|| db.import(reader))).is_err());
                waiting.join().unwrap();
                let again = if committed {
                    ErrorKind::ImportIncomplete
                } else {
                    ErrorKind::DatabaseNotEmpty
                };
                assert_eq!(db.import(dump.as_slice()).unwrap_err().kind(), again);
            });
            if committed {
                assert_eq!(
                    Database::open(&path).unwrap_err().kind(),
                    ErrorKind::ImportIncomplete
                );
            } else {
                reopens_whole(&path);
            }
        }
    }
    let directory = tempfile::tempdir().unwrap();
    let writer = Database::open(directory.path().join("writer.rhizodb")).unwrap();
    run(&writer, "UNWIND range(1, 20000) AS i INSERT (:N {i: i})");
    writer.compact().unwrap();
    let snapshot = writer.snapshot().unwrap();
    let mut stream = vec![0; usize::try_from(snapshot.len()).unwrap()];
    let mut offset = 0;
    while offset < stream.len() {
        offset += snapshot
            .read_at(offset as u64, &mut stream[offset..])
            .unwrap();
    }
    drop(snapshot);
    let replica = directory.path().join("replica.rhizodb");
    for at in [1, 5, 40] {
        let reader = PanicsAtRead {
            inner: std::io::Cursor::new(stream.clone()),
            reads: 0,
            at,
        };
        assert!(
            catch_unwind(AssertUnwindSafe(|| Database::install_snapshot(
                &replica, reader
            )))
            .is_err()
        );
        let left: Vec<_> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with("replica"))
            .collect();
        assert!(
            left.is_empty(),
            "an install that panicked at read {at} left {left:?}"
        );
    }
    Database::install_snapshot(&replica, stream.as_slice())
        .unwrap()
        .check()
        .unwrap();
}

#[test]
fn a_host_panic_with_transactions_and_a_snapshot_open_gives_every_lock_back() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let at = path.clone();
    within(move || {
        let db = Database::open(&at).unwrap();
        run(&db, "INSERT (:Before)");
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let mut tx = db.begin_write().unwrap();
            tx.execute("INSERT (:Lost)", &Parameters::new()).unwrap();
            let _read = db.begin_read().unwrap();
            let _snapshot = db.snapshot().unwrap();
            panic!("the host panicked");
        }));
        assert!(panicked.is_err());
        std::thread::scope(|scope| {
            scope.spawn(|| run(&db, "INSERT (:After)")).join().unwrap();
        });
        assert_eq!(ints(&run(&db, "MATCH (n:Lost) RETURN count(n)")), [0]);
        db.compact().unwrap();
        db.check().unwrap();
    });
    reopens_whole(&path);
}

#[test]
#[ignore = "child process of the session panic test, selected by RHIZODB_HOST_CALLBACK_DATABASE"]
fn session_writer_child() {
    let Ok(path) = std::env::var(CHILD_DATABASE_ENV) else {
        return;
    };
    let db = OpenOptions::new().multi_process(true).open(path).unwrap();
    run(&db, "INSERT (:Child)");
}

#[test]
fn a_panic_in_a_session_gives_the_session_write_lock_back_to_other_processes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.rhizodb");
    let db = OpenOptions::new().multi_process(true).open(&path).unwrap();
    db.register_procedure(exploding()).unwrap();
    for how in [
        "procedure in a write query",
        "procedure in a write transaction",
        "host in a write transaction",
    ] {
        let panicked = catch_unwind(AssertUnwindSafe(|| match how {
            "procedure in a write query" => drop(db.execute(
                "INSERT (:X) WITH 1 AS one CALL host.boom(null) YIELD r RETURN r",
                &Parameters::new(),
            )),
            "procedure in a write transaction" => {
                let mut tx = db.begin_write().unwrap();
                drop(tx.execute("CALL host.boom(null) YIELD r RETURN r", &Parameters::new()));
            }
            _ => {
                let mut tx = db.begin_write().unwrap();
                tx.execute("INSERT (:Y)", &Parameters::new()).unwrap();
                panic!("the host panicked");
            }
        }));
        assert!(panicked.is_err(), "{how}");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["session_writer_child", "--exact", "--ignored"])
            .env(CHILD_DATABASE_ENV, &path)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if started.elapsed() > Duration::from_secs(60) {
                child.kill().unwrap();
                panic!("{how}: another process still waits for the write lock");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{how}");
        run(&db, "INSERT (:Own)");
    }
    assert_eq!(ints(&run(&db, "MATCH (c:Child) RETURN count(c)")), [3]);
    assert_eq!(ints(&run(&db, "MATCH (n:X|Y) RETURN count(n)")), [0]);
    db.check().unwrap();
    drop(db);
    reopens_whole(&path);
}
