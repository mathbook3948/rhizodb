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
        Some("Graph.rhizodb".to_owned())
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
        Some(decomposed.to_owned())
    );
    let listed = entries(&[("STRASSE.rhizodb", 7)]);
    assert_eq!(
        listed_name("stra\u{00df}e.rhizodb", 7, listed),
        Some("STRASSE.rhizodb".to_owned())
    );
}

#[test]
fn a_name_the_directory_lists_as_it_is_stays() {
    let listed = entries(&[("graph.rhizodb", 7), ("Graph.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), None);
}

#[test]
fn a_listed_name_of_another_file_is_never_taken() {
    let listed = entries(&[("Graph.rhizodb", 9)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), None);
}

#[test]
fn two_listed_names_of_the_file_leave_the_name_as_it_is() {
    let listed = entries(&[("Graph.rhizodb", 7), ("GRAPH.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), None);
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
    let place =
        Place::of_resolved(&directory.join("graph.rhizodb"), |_| inode_of(&stored)).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(place.directory, directory);
}

#[test]
fn a_resolved_name_the_directory_lists_stays() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let path = directory.join("Graph.rhizodb");
    std::fs::write(&path, b"").unwrap();
    let place = Place::of_resolved(&path, inode_of).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
}

#[test]
fn a_resolved_file_that_is_gone_keeps_its_name() {
    let directory = tempfile::tempdir().unwrap();
    let directory = std::fs::canonicalize(directory.path()).unwrap();
    let place = Place::of_resolved(&directory.join("graph.rhizodb"), inode_of).unwrap();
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
    let place =
        Place::of_file_resolved_by(&given, |path| Ok(path.to_path_buf()), |_| inode_of(&stored))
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
    let place = Place::of_resolved(&directory.join("graph.rhizodb"), inode_of).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    let place = Place::of_file(&directory.join("graph.rhizodb")).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    assert_eq!(place.directory, directory);
}
