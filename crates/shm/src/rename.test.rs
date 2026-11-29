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

#[test]
fn a_move_between_paths_longer_than_max_path_moves_the_file() {
    let directory = tempfile::tempdir().unwrap();
    let mut deep = directory.path().to_path_buf();
    for level in 0..6 {
        deep.push(format!("{level}-{}", "d".repeat(50)));
    }
    fs::create_dir_all(&deep).unwrap();
    let from = deep.join("staging");
    let to = deep.join("target");
    assert!(to.as_os_str().len() > 260, "{}", to.display());
    fs::write(&from, b"copy").unwrap();
    rename_without_replacing(&from, &to).unwrap();
    assert_eq!(fs::read(&to).unwrap(), b"copy");
    assert!(!from.exists());
    fs::write(&from, b"again").unwrap();
    let error = rename_without_replacing(&from, &to).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists, "{error}");
}

#[test]
fn a_drive_path_and_a_share_take_the_verbatim_prefix_and_a_verbatim_path_keeps_its_own() {
    let wide = |path: &str| {
        String::from_utf16(&super::sys::verbatim(std::path::Path::new(path)).unwrap()).unwrap()
    };
    assert_eq!(wide(r"C:\data\graph.rhizodb"), r"\\?\C:\data\graph.rhizodb");
    assert_eq!(
        wide(r"C:/data/./x/../graph.rhizodb"),
        r"\\?\C:\data\graph.rhizodb"
    );
    assert_eq!(
        wide(r"\\server\share\graph.rhizodb"),
        r"\\?\UNC\server\share\graph.rhizodb"
    );
    assert_eq!(
        wide(r"\\?\C:\data\graph.rhizodb"),
        r"\\?\C:\data\graph.rhizodb"
    );
}
