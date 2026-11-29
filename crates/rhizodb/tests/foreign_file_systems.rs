//! Opens database files on file systems the engine does not know to be local, such as a FUSE or
//! an SMB mount, which the `foreign-file-systems` workflow mounts over a local directory, and
//! checks that multi-process access and, on Linux, read-only opens are refused there without
//! leaving a side file behind.

mod support;

use std::fs::File;
use std::path::Path;
use std::path::PathBuf;

use rhizodb::Database;
use rhizodb::ErrorKind;
use rhizodb::OpenOptions;
use rhizodb::Parameters;
use support::*;

const MOUNTS_ENV: &str = "RHIZODB_FOREIGN_MOUNTS";
const NAME: &str = "graph.rhizodb";

struct Mount {
    name: String,
    mounted: PathBuf,
    source: PathBuf,
}

fn mounts() -> Vec<Mount> {
    let listed = std::env::var(MOUNTS_ENV)
        .unwrap_or_else(|_| panic!("{MOUNTS_ENV} lists no mounts as name=mounted:source;..."));
    let mounts: Vec<Mount> = listed
        .split(';')
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (name, paths) = entry.split_once('=').expect("name=mounted:source");
            let (mounted, source) = paths.split_once(':').expect("mounted:source");
            Mount {
                name: name.to_owned(),
                mounted: PathBuf::from(mounted),
                source: PathBuf::from(source),
            }
        })
        .collect();
    assert!(!mounts.is_empty(), "{MOUNTS_ENV} lists no mounts");
    mounts
}

fn fresh(mount: &Mount, test: &str) -> (PathBuf, PathBuf) {
    let directory = format!("{test}-{}", std::process::id());
    std::fs::create_dir_all(mount.source.join(&directory)).unwrap();
    (
        mount.mounted.join(&directory).join(NAME),
        mount.source.join(&directory).join(NAME),
    )
}

fn side_file(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap().to_os_string();
    name.push("-shm");
    path.with_file_name(name)
}

fn written(path: &Path) {
    let db = Database::open(path).unwrap();
    db.execute(
        "UNWIND range(1, 50) AS i INSERT (:N {i: i})",
        &Parameters::new(),
    )
    .unwrap();
}

fn refused(options: &OpenOptions, path: &Path, mount: &Mount) {
    match options.open(path) {
        Ok(_) => panic!("{}: a read-only open through the mount opened", mount.name),
        Err(error) => assert_eq!(
            error.kind(),
            ErrorKind::DatabaseAlreadyOpen,
            "{}: {error}",
            mount.name
        ),
    }
}

fn counted(db: &Database) -> rhizodb::Value {
    single(db, "MATCH (n:N) RETURN count(*)")
}

#[test]
#[ignore = "run by the foreign-file-systems workflow, which mounts the file systems it lists"]
fn a_foreign_mount_is_not_local_while_its_source_is() {
    for mount in mounts() {
        let (mounted, source) = fresh(&mount, "local");
        File::create(&source).unwrap();
        let through_mount = File::open(&mounted).unwrap();
        assert!(
            !rhizodb_shm::is_local(&through_mount).unwrap(),
            "{}: a file on the mount counts as local",
            mount.name
        );
        assert!(
            rhizodb_shm::is_local(&File::open(&source).unwrap()).unwrap(),
            "{}: the source directory does not count as local",
            mount.name
        );
    }
}

#[test]
#[ignore = "run by the foreign-file-systems workflow, which mounts the file systems it lists"]
fn a_multi_process_open_on_a_foreign_mount_is_refused_and_leaves_no_side_file() {
    for mount in mounts() {
        let (mounted, source) = fresh(&mount, "refused");
        written(&mounted);
        for options in [
            OpenOptions::new().multi_process(true),
            OpenOptions::new().multi_process(true).create(false),
        ] {
            let error = options.open(&mounted).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Storage, "{}: {error}", mount.name);
            assert!(
                !side_file(&source).exists(),
                "{}: a refused open left a side file",
                mount.name
            );
        }
        assert_eq!(counted(&Database::open(&mounted).unwrap()), int(50));
    }
}

#[test]
#[ignore = "run by the foreign-file-systems workflow, which mounts the file systems it lists"]
fn a_read_only_open_on_a_foreign_mount_is_refused_and_leaves_no_side_file() {
    for mount in mounts() {
        let (mounted, source) = fresh(&mount, "read-only");
        written(&mounted);
        for options in [
            OpenOptions::new().read_only(true),
            OpenOptions::new().read_only(true).multi_process(true),
        ] {
            refused(&options, &mounted, &mount);
            assert!(
                !side_file(&source).exists(),
                "{}: a refused read-only open left a side file",
                mount.name
            );
        }
        assert_eq!(counted(&Database::open(&mounted).unwrap()), int(50));
    }
}

#[test]
#[ignore = "run by the foreign-file-systems workflow, which mounts the file systems it lists"]
fn a_read_only_open_on_a_foreign_mount_refuses_a_file_a_local_session_holds() {
    for mount in mounts() {
        let (mounted, source) = fresh(&mount, "session");
        written(&source);
        let session = OpenOptions::new()
            .multi_process(true)
            .open(&source)
            .unwrap();
        assert!(side_file(&source).exists(), "{}", mount.name);
        refused(&OpenOptions::new().read_only(true), &mounted, &mount);
        drop(session);
        assert!(!side_file(&source).exists(), "{}", mount.name);
    }
}

#[test]
#[ignore = "run by the foreign-file-systems workflow, which mounts the file systems it lists"]
fn a_read_only_open_on_a_foreign_mount_refuses_a_file_a_local_writer_holds() {
    for mount in mounts() {
        let (mounted, source) = fresh(&mount, "writer");
        written(&source);
        let writer = Database::open(&source).unwrap();
        refused(&OpenOptions::new().read_only(true), &mounted, &mount);
        drop(writer);
    }
}
