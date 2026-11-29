use super::*;
use crate::engine::block_file::BlockFile;
use crate::engine::block_file::FileSystem;

// ast-grep-ignore
// A snapshot install renames its staging file over the database file while it still holds both open and locked, so no other open takes the old file in between, which needs Windows to rename over a file that handles hold open and locked.
#[test]
fn a_rename_replaces_a_file_that_open_and_locked_handles_hold() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("graph.rhizo"), b"old").unwrap();
    std::fs::write(directory.path().join("graph.rhizo-staging"), b"new").unwrap();
    let fs = OsFs::new(directory.path());
    let size = crate::engine::block_file::BlockSize::new(crate::engine::layout::BLOCK).unwrap();
    let old = fs.open("graph.rhizo", size).unwrap();
    old.lock().unwrap();
    let staging = fs.open("graph.rhizo-staging", size).unwrap();
    staging.lock().unwrap();
    fs.rename("graph.rhizo-staging", "graph.rhizo").unwrap();
    assert!(!directory.path().join("graph.rhizo-staging").exists());
    drop((old, staging));
    assert_eq!(
        std::fs::read(directory.path().join("graph.rhizo")).unwrap(),
        b"new"
    );
}
