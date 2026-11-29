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

#[test]
fn a_name_the_directory_lists_as_it_is_stays() {
    let listed = entries(&[("graph.rhizodb", 7), ("Graph.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), None);
}

#[test]
fn a_listed_name_of_another_file_or_another_spelling_is_never_taken() {
    let listed = entries(&[("Graph.rhizodb", 9), ("copy.rhizodb", 7)]);
    assert_eq!(listed_name("graph.rhizodb", 7, listed), None);
}

#[test]
fn the_place_of_a_file_is_the_name_its_directory_lists() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("Graph.rhizodb");
    std::fs::write(&path, b"").unwrap();
    let place = Place::of_file(&path).unwrap();
    assert_eq!(place.name, "Graph.rhizodb");
    let listed = std::fs::read_dir(&place.directory)
        .unwrap()
        .any(|entry| entry.unwrap().file_name() == "Graph.rhizodb");
    assert!(listed);
}

// ast-grep-ignore
// realpath on macOS can return the letter case it was given while other processes change the directory, which a place in that case stands for here: the log and the side file beside the file are found under the name the directory lists.
#[cfg(target_os = "macos")]
#[test]
fn a_place_in_another_letter_case_takes_the_name_its_directory_lists() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("Graph.rhizodb"), b"").unwrap();
    let place = Place {
        directory: std::fs::canonicalize(directory.path()).unwrap(),
        name: "graph.rhizodb".to_owned(),
    };
    assert_eq!(place.listed().unwrap().name, "Graph.rhizodb");
}
