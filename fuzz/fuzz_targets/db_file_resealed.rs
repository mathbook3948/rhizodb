#![no_main]

#[path = "../../crates/rhizodb/tests/support/db_file.rs"]
mod db_file;

use std::path::Path;
use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use rhizodb::SealedPagesForFuzzing;

fn directory() -> &'static tempfile::TempDir {
    static DIRECTORY: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIRECTORY.get_or_init(|| {
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            tempfile::tempdir_in(shm).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        }
    })
}

fn pristine() -> &'static (Vec<u8>, SealedPagesForFuzzing) {
    static PRISTINE: OnceLock<(Vec<u8>, SealedPagesForFuzzing)> = OnceLock::new();
    PRISTINE.get_or_init(|| {
        let file = db_file::pristine(&directory().path().join("pristine.rhizodb"));
        let pages = SealedPagesForFuzzing::find(&file).unwrap();
        (file, pages)
    })
}

fuzz_target!(|bytes: &[u8]| {
    let (pristine, pages) = pristine();
    let mut file = db_file::damage(pristine.clone(), bytes);
    pages.reseal(&mut file);
    db_file::open_and_probe(&directory().path().join("damaged.rhizodb"), &file);
});
