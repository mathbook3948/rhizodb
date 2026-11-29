use std::fs;
use std::io;
use std::path::Path;

use super::publish;
use crate::error::ErrorKind;

fn no_links(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "no hard links here",
    ))
}

fn no_renames(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no renames here",
    ))
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[test]
fn a_file_system_with_a_rename_that_never_replaces_gets_the_backup_moved_and_never_linked() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    publish(
        &staging,
        &target,
        super::rename_without_replacing,
        |_, _| panic!("a link leaves the target with two names until its staging name goes"),
    )
    .unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"copy");
    assert!(!staging.exists());
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[test]
fn a_move_into_place_keeps_a_file_created_at_the_target_first() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    let error = publish(
        &staging,
        &target,
        |from, to| {
            fs::write(to, b"theirs")?;
            super::rename_without_replacing(from, to)
        },
        |_, _| panic!("a move that found the target taken is not retried as a link"),
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::BackupTargetExists);
    assert_eq!(fs::read(&target).unwrap(), b"theirs");
}

#[test]
fn a_file_system_without_that_rename_gets_the_backup_linked_into_place() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    publish(&staging, &target, no_renames, |from, to| {
        fs::hard_link(from, to)
    })
    .unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"copy");
    assert!(!staging.exists());
}

#[test]
fn a_file_system_that_can_neither_move_nor_link_fails_the_backup_and_leaves_the_target_alone() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    let error = publish(&staging, &target, no_renames, no_links).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    let (context, io) = error.io_cause().unwrap();
    assert!(context.contains("no renames here"), "{context}");
    assert!(
        context.contains("the file system may support neither"),
        "{context}"
    );
    assert_eq!(io.kind(), io::ErrorKind::PermissionDenied);
    assert!(!target.exists());
    assert_eq!(fs::read(&staging).unwrap(), b"copy");
}

#[test]
fn a_file_created_at_the_target_before_the_link_is_kept() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    let error = publish(&staging, &target, no_renames, |from, to| {
        fs::write(to, b"theirs")?;
        fs::hard_link(from, to)
    })
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::BackupTargetExists);
    assert_eq!(fs::read(&target).unwrap(), b"theirs");
}
