use std::fs;

use super::rename_without_replacing;

#[test]
fn a_move_to_a_free_name_moves_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let from = directory.path().join("staging");
    let to = directory.path().join("target");
    fs::write(&from, b"copy").unwrap();
    rename_without_replacing(&from, &to).unwrap();
    assert_eq!(fs::read(&to).unwrap(), b"copy");
    assert!(!from.exists());
}

#[test]
fn a_move_to_a_taken_name_fails_and_changes_neither_file() {
    let directory = tempfile::tempdir().unwrap();
    let from = directory.path().join("staging");
    let to = directory.path().join("target");
    fs::write(&from, b"copy").unwrap();
    fs::write(&to, b"theirs").unwrap();
    let error = rename_without_replacing(&from, &to).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
    assert_eq!(fs::read(&to).unwrap(), b"theirs");
    assert_eq!(fs::read(&from).unwrap(), b"copy");
}

#[test]
fn a_move_leaves_the_file_with_one_link() {
    let directory = tempfile::tempdir().unwrap();
    let from = directory.path().join("staging");
    let to = directory.path().join("target");
    fs::write(&from, b"copy").unwrap();
    rename_without_replacing(&from, &to).unwrap();
    assert_eq!(crate::link_count(&fs::File::open(&to).unwrap()).unwrap(), 1);
}
