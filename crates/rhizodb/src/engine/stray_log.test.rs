use super::*;

fn entries(names: &[(&str, u64)]) -> Vec<(String, u64)> {
    names
        .iter()
        .map(|(name, inode)| ((*name).to_owned(), *inode))
        .collect()
}

#[test]
fn a_name_the_directory_lists_in_another_letter_case_takes_the_listed_case() {
    let listed = entries(&[("Graph.rhizodb", 7), ("Graph.rhizodb-shm", 8)]);
    assert_eq!(
        listed_name("graph.rhizodb", 7, listed),
        Listed::As("Graph.rhizodb".to_owned())
    );
}

// ast-grep-ignore
// A volume that ignores Unicode normalization lists a name in the form its creation gave, and full case folding maps ß to SS, which no lowercasing of the two names matches.
#[test]
fn a_name_the_directory_lists_in_another_unicode_form_or_folding_takes_the_listed_one() {
    let decomposed = "gra\u{0308}ph.rhizodb";
    let listed = entries(&[(decomposed, 7)]);
    assert_eq!(
        listed_name("gr\u{00e4}ph.rhizodb", 7, listed),
        Listed::As(decomposed.to_owned())
    );
    let listed = entries(&[("STRASSE.rhizodb", 7)]);
    assert_eq!(
        listed_name("stra\u{00df}e.rhizodb", 7, listed),
        Listed::As("STRASSE.rhizodb".to_owned())
    );
}

#[test]
fn a_name_the_directory_lists_as_it_is_stays() {
    let listed = entries(&[("graph.rhizodb", 7), ("Graph.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), Listed::AsIs);
}

// ast-grep-ignore
// A listing taken while another process renames its new database into place can hold the file under no name of its inode, and one that holds it under two names other than a staging name cannot tell which one is the file's.
#[test]
fn a_listing_with_no_name_or_two_names_of_the_file_settles_nothing() {
    let listed = entries(&[("Graph.rhizodb", 9)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), Listed::Unsettled);
    let listed = entries(&[("Graph.rhizodb", 7), ("GRAPH.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), Listed::Unsettled);
}

// ast-grep-ignore
// The staging name another process renames its new database from can still be listed beside the new name, and counts for nothing.
#[test]
fn a_staging_name_listed_beside_the_file_counts_for_nothing() {
    let listed = entries(&[(".Graph.rhizodb.creating", 7), ("Graph.rhizodb", 7)]);
    assert_eq!(
        listed_name("graph.rhizodb", 7, listed),
        Listed::As("Graph.rhizodb".to_owned())
    );
    let listed = entries(&[(".Graph.rhizodb.creating", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), Listed::Unsettled);
}

// ast-grep-ignore
// A resolved path whose name the directory does not list, as realpath on macOS can return while other processes change the directory, resolves to the name the directory lists for the same inode; on a volume that keeps letter case apart, the inode is read under the stored name here.
#[cfg(unix)]
#[test]
fn a_resolved_name_the_directory_does_not_list_takes_the_listed_name_of_its_inode() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let stored = directory.join("Graph.rhizodb");
    std::fs::write(&stored, b"").unwrap();
    let place = Place::of_resolved(
        &directory.join("graph.rhizodb"),
        |_| inode_of(&stored),
        listing,
    )
    .unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(place.directory, directory);
}

#[test]
fn a_resolved_name_the_directory_lists_stays() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let path = directory.join("Graph.rhizodb");
    std::fs::write(&path, b"").unwrap();
    let place = Place::of_resolved(&path, inode_of, listing).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
}

#[test]
fn a_resolved_file_that_is_gone_keeps_its_name() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let place = Place::of_resolved(&directory.join("graph.rhizodb"), inode_of, listing).unwrap();
    assert_eq!(place.name, "graph.rhizodb");
}

// ast-grep-ignore
// A realpath that keeps the letter case it was given, as macOS can while other processes change the directory, still yields the name the directory lists, through the path of_file takes. The given spelling reads the stored file's inode, as a volume that ignores letter case reads it, so this runs on any Unix volume.
#[cfg(unix)]
#[test]
fn a_file_whose_path_resolves_in_another_letter_case_takes_the_name_its_directory_lists() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let stored = directory.join("Graph.rhizodb");
    std::fs::write(&stored, b"").unwrap();
    let given = directory.join("graph.rhizodb");
    let place = Place::of_file_resolved_by(
        &given,
        |path| Ok(path.to_path_buf()),
        |_| inode_of(&stored),
        listing,
    )
    .unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(place.directory, directory);
}

// ast-grep-ignore
// On macOS the volume ignores letter case, so of_file resolves a path in another letter case to the name the directory stores.
#[cfg(target_os = "macos")]
#[test]
fn a_path_in_another_letter_case_resolves_to_the_name_its_directory_lists() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    std::fs::write(directory.join("Graph.rhizodb"), b"").unwrap();
    let place = Place::of_resolved(&directory.join("graph.rhizodb"), inode_of, listing).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    let place = Place::of_file(&directory.join("graph.rhizodb")).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(place.directory, directory);
}

// ast-grep-ignore
// A listing taken while another process renames its new database into place can hold it under its staging name alone, and the next one settles it.
#[cfg(unix)]
#[test]
fn a_resolved_name_waits_for_a_listing_that_settles() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let stored = directory.join("Graph.rhizodb");
    std::fs::write(&stored, b"").unwrap();
    let inode = inode_of(&stored).unwrap().unwrap();
    let mut lists = 0;
    let place = Place::of_resolved(
        &directory.join("graph.rhizodb"),
        |_| Ok(Some(inode)),
        |_| {
            lists += 1;
            Ok(if lists == 1 {
                vec![(".Graph.rhizodb.creating".to_owned(), inode)]
            } else {
                vec![("Graph.rhizodb".to_owned(), inode)]
            })
        },
    )
    .unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(lists, 2);
}

#[test]
fn a_listing_that_never_settles_fails_rather_than_keep_a_name_it_cannot_find() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let error = Place::of_resolved(
        &directory.join("graph.rhizodb"),
        |_| Ok(Some(7)),
        |_| Ok(vec![("Graph.rhizodb".to_owned(), 9)]),
    )
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Other);
    let error = crate::storage::StorageError::from(EngineError::from(error));
    assert_eq!(error.kind(), crate::ErrorKind::Storage);
}
