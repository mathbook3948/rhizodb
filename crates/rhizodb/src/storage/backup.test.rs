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

fn link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

fn remove(staging: &Path) -> io::Result<()> {
    fs::remove_file(staging)
}

fn sharing_violation() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "another process holds the staging file open",
    )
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
        remove,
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
        remove,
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
    publish(&staging, &target, no_renames, link, remove).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"copy");
    assert!(!staging.exists());
}

#[test]
fn a_file_system_that_can_neither_move_nor_link_fails_the_backup_and_leaves_the_target_alone() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.staging");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    let error = publish(&staging, &target, no_renames, no_links, remove).unwrap_err();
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
    let error = publish(
        &staging,
        &target,
        no_renames,
        |from, to| {
            fs::write(to, b"theirs")?;
            fs::hard_link(from, to)
        },
        remove,
    )
    .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::BackupTargetExists);
    assert_eq!(fs::read(&target).unwrap(), b"theirs");
}

// ast-grep-ignore
// A scanner that holds the staging file for a moment, as on Windows, fails its removal a few times, which the backup retries until the link is the file's only name.
#[test]
fn a_staging_name_that_a_link_left_is_removed_again_until_it_goes() {
    let directory = tempfile::tempdir().unwrap();
    let staging = directory.path().join(".backup.rhizodb.backup-1-2-3");
    let target = directory.path().join("backup.rhizodb");
    fs::write(&staging, b"copy").unwrap();
    let mut tries = 0;
    publish(&staging, &target, no_renames, link, |staging| {
        tries += 1;
        if tries < 3 {
            return Err(sharing_violation());
        }
        fs::remove_file(staging)
    })
    .unwrap();
    assert_eq!(tries, 3);
    assert_eq!(fs::read(&target).unwrap(), b"copy");
    assert!(!staging.exists());
}

#[test]
fn a_backup_whose_staging_name_stays_succeeds_and_its_open_names_that_staging_name() {
    let directory = tempfile::tempdir().unwrap();
    let source = crate::Database::in_memory().unwrap();
    source
        .execute("INSERT (:Person {name: 'Ada'})", &crate::Parameters::new())
        .unwrap();
    let staging = directory.path().join(".backup.rhizodb.backup-1-2-3");
    let target = directory.path().join("backup.rhizodb");
    let copy = directory.path().join("copy.rhizodb");
    source.backup_to(&copy).unwrap();
    fs::rename(&copy, &staging).unwrap();
    let mut tries = 0;
    publish(&staging, &target, no_renames, link, |_| {
        tries += 1;
        Err(sharing_violation())
    })
    .unwrap();
    assert_eq!(tries, super::REMOVALS);
    assert!(staging.exists());
    let segment = directory
        .path()
        .join(".backup.rhizodb.backup-1-2-3-wal-0000000000000001");
    fs::write(&segment, b"").unwrap();
    let live = directory.path().join(".backup.rhizodb.backup-4-5-6");
    fs::copy(&target, &live).unwrap();
    let refusal = || {
        let error = crate::Database::open(&target).map(drop).unwrap_err();
        let mut chain = error.to_string();
        let mut cause = std::error::Error::source(&error);
        while let Some(next) = cause {
            chain.push_str(&format!(": {next}"));
            cause = next.source();
        }
        chain
    };
    let chain = refusal();
    assert!(chain.contains(".backup.rhizodb.backup-1-2-3"), "{chain}");
    assert!(!chain.contains("-wal-"), "{chain}");
    assert!(
        !chain.contains("backup-4-5-6"),
        "a copy of the same size under a staging name is not the second link: {chain}"
    );
    fs::remove_file(&staging).unwrap();
    let linked = directory.path().join("linked by hand.rhizodb");
    fs::hard_link(&target, &linked).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, directory.path().join("a symlink.rhizodb")).unwrap();
    let chain = refusal();
    assert!(
        !chain.contains("a symlink.rhizodb"),
        "a symlink is no second link: {chain}"
    );
    assert!(
        chain.contains("remove its other name linked by hand.rhizodb beside it"),
        "{chain}"
    );
    let also = directory.path().join("also linked.rhizodb");
    fs::hard_link(&target, &also).unwrap();
    let chain = refusal();
    assert!(
        chain.contains(
            "remove its other names also linked.rhizodb, linked by hand.rhizodb beside it"
        ),
        "{chain}"
    );
    fs::remove_file(&also).unwrap();
    fs::remove_file(&linked).unwrap();
    let reopened = crate::Database::open(&target).unwrap();
    assert_eq!(
        reopened
            .execute("MATCH (p:Person) RETURN p.name", &crate::Parameters::new())
            .unwrap()
            .rows(),
        [vec![crate::Value::String("Ada".to_owned())]]
    );
}

// ast-grep-ignore
// A backup whose name cannot be made durable once it lies at the target is removed again while the target still names the copy, so a retry is not refused as a backup that exists, and the failure says so.
#[test]
fn a_backup_whose_directory_cannot_be_synced_is_removed_so_a_retry_can_make_it() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    fs::write(&target, b"copy").unwrap();
    let copy = super::identity(&target).ok();
    let error =
        super::settle(&target, copy, |_| Err(io::Error::other("no sync here"))).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    let (context, io) = error.io_cause().unwrap();
    assert!(context.contains("was removed again"), "{context}");
    assert_eq!(io.to_string(), "no sync here");
    assert!(!target.exists());
}

// ast-grep-ignore
// A file that took the target's name after the copy, which is not the copy, stays when the sync fails, and the failure says the target may need removing.
#[test]
fn a_failed_sync_never_removes_a_file_that_is_not_the_copy() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    let other = directory.path().join("other.rhizodb");
    fs::write(&other, b"copy").unwrap();
    let copy = super::identity(&other).ok();
    fs::write(&target, b"theirs").unwrap();
    let error =
        super::settle(&target, copy, |_| Err(io::Error::other("no sync here"))).unwrap_err();
    let (context, _) = error.io_cause().unwrap();
    assert!(context.contains("remove it before backing up"), "{context}");
    assert_eq!(fs::read(&target).unwrap(), b"theirs");
}

#[test]
fn a_backup_whose_directory_syncs_stays() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    fs::write(&target, b"copy").unwrap();
    let copy = super::identity(&target).ok();
    super::settle(&target, copy, |_| Ok(())).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"copy");
}

// ast-grep-ignore
// Where no identity of the copy could be read, a failed sync never removes the target, on every platform.
#[test]
fn a_failed_sync_without_the_copys_identity_leaves_the_target() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    fs::write(&target, b"copy").unwrap();
    let error =
        super::settle(&target, None, |_| Err(io::Error::other("no sync here"))).unwrap_err();
    let (context, _) = error.io_cause().unwrap();
    assert!(context.contains("remove it before backing up"), "{context}");
    assert_eq!(fs::read(&target).unwrap(), b"copy");
}

// ast-grep-ignore
// A file system may give a file that takes the target's name after the copy is gone the copy's volume and file number, so the identity also holds what tells the two apart, and that file stays.
#[cfg(unix)]
#[test]
fn a_file_that_reuses_the_copys_file_number_is_not_taken_for_the_copy() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    fs::write(&target, b"copy").unwrap();
    let copy = super::identity(&target).ok();
    fs::remove_file(&target).unwrap();
    fs::write(&target, b"another file").unwrap();
    let error =
        super::settle(&target, copy, |_| Err(io::Error::other("no sync here"))).unwrap_err();
    let (context, _) = error.io_cause().unwrap();
    assert!(context.contains("remove it before backing up"), "{context}");
    assert_eq!(fs::read(&target).unwrap(), b"another file");
}

// ast-grep-ignore
// A whole backup whose directory sync fails leaves no target behind on Unix, so a retry to the same path makes the backup, which it could not while the failed one left the copy there.
#[cfg(unix)]
#[test]
fn a_backup_retried_after_its_directory_failed_to_sync_succeeds() {
    use crate::engine::any_fs::in_memory;
    use crate::engine::store::EngineOptions;
    use crate::storage::Storage as _;
    use crate::storage::WriteTransaction as _;
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("backup.rhizodb");
    let storage = in_memory(EngineOptions::default()).unwrap();
    let mut write = storage.begin_write().unwrap();
    write
        .put(crate::storage::Table::Metadata, b"key", b"value")
        .unwrap();
    write.commit().unwrap();
    let error = super::write_with(&storage, &target, |_| Err(io::Error::other("no sync here")))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Storage);
    assert!(!target.exists());
    super::write_with(&storage, &target, |_| Ok(())).unwrap();
    assert!(target.exists());
}
