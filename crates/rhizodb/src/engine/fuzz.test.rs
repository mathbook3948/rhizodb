use proptest::collection::vec;
use proptest::prelude::*;

use super::*;
use crate::engine::header::FORMAT_MINOR;
use crate::engine::layout::ExtentId;
use crate::engine::layout::TableId;
use crate::engine::page::PageKind;
use crate::engine::wal_format::Op;
use crate::engine::wal_format::batch_record;
use crate::engine::wal_format::checkpoint_record;

#[test]
fn valid_encodings_of_every_format_round_trip() {
    let header = Header {
        minor: FORMAT_MINOR,
        generation: 3,
        next_extent: ExtentId(1),
        ..Header::default()
    };
    assert_eq!(
        decode_formats(&[[0].as_slice(), &header.encode()].concat()),
        Ok(())
    );
    let segment = SegmentHeader {
        first_lsn: 1,
        ..SegmentHeader::default()
    };
    assert_eq!(
        decode_formats(&[[1].as_slice(), &segment.encode()].concat()),
        Ok(())
    );
    let at = BlockRef::new(ExtentId(2), 5).unwrap();
    let mut page = vec![0; BLOCK];
    PageHeader {
        kind: PageKind::Leaf,
        format: 1,
        table: TableId(0x100),
        level: 0,
        flags: 0,
        cells: 0,
        free: 0,
        at,
        lsn: 1,
        generation: 1,
    }
    .seal(0, &mut page)
    .unwrap();
    assert_eq!(decode_formats(&[[2].as_slice(), &page].concat()), Ok(()));
    let ops = [Op::DeleteRange {
        table: TableId(0x100),
        start: vec![1],
        end: vec![2],
    }];
    let mut record = batch_record(4, 5, 77, ops.iter().map(Op::borrowed)).unwrap();
    record[20..28].copy_from_slice(&9u64.to_le_bytes());
    seal_record(0, &mut record).unwrap();
    assert_eq!(decode_formats(&[[3].as_slice(), &record].concat()), Ok(()));
    let mut checkpoint = checkpoint_record(4, 5, 3, 2);
    seal_record(0, &mut checkpoint).unwrap();
    assert_eq!(
        decode_formats(&[[3].as_slice(), &checkpoint].concat()),
        Ok(())
    );
}

#[test]
fn the_undamaged_file_reads_back() {
    assert_eq!(open_damaged_file(&[]), Ok(()));
}

#[test]
fn the_undamaged_stream_installs_and_reads_back() {
    assert_eq!(install_damaged_stream(&[]), Ok(()));
}

#[test]
fn a_stream_whose_range_count_or_history_length_is_forged_fails_to_install() {
    for at in 48..64 {
        assert_eq!(install_damaged_stream(&[0, 0, at, 0xff]), Ok(()));
    }
}

fn names_a_checksum(image: &[u8]) -> bool {
    let named = |error: String| error.contains("checksum");
    match open_image(image) {
        Err(error) => named(error),
        Ok(engine) => {
            everything(&engine).is_err_and(|error| named(error.to_string()))
                || engine.check().is_err_and(|error| named(error.to_string()))
        }
    }
}

#[test]
fn the_pages_found_by_their_checksums_are_every_page_the_file_reads() {
    let (image, expected) = image().unwrap();
    let (seed, pages) = pages().unwrap();
    let mut kinds = Vec::new();
    let mut only_pages = vec![0; image.len()];
    only_pages[..HEADER_SLOTS as usize * BLOCK]
        .copy_from_slice(&image[..HEADER_SLOTS as usize * BLOCK]);
    for (block, count) in pages {
        let page = &image[block * BLOCK..(block + count) * BLOCK];
        let at = BlockRef::from_raw(u64::from_le_bytes(page[12..20].try_into().unwrap())).unwrap();
        kinds.push(PageHeader::open(*seed, page, at).unwrap().kind);
        only_pages[block * BLOCK..(block + count) * BLOCK].copy_from_slice(page);
    }
    for kind in [
        PageKind::Leaf,
        PageKind::Branch,
        PageKind::ValueRun,
        PageKind::Catalog,
    ] {
        assert!(kinds.contains(&kind), "no {kind:?} page");
    }
    let engine = open_image(&only_pages).unwrap();
    assert_eq!(&everything(&engine).unwrap(), expected);
    engine.check().unwrap();
}

#[test]
fn a_damaged_page_passes_its_checksum_once_resealed() {
    let (image, _) = image().unwrap();
    let (seed, pages) = pages().unwrap();
    for (block, count) in pages {
        let mut damaged = image.clone();
        let page = &mut damaged[block * BLOCK..(block + count) * BLOCK];
        *page.last_mut().unwrap() ^= 1;
        assert!(names_a_checksum(&damaged), "page at block {block}");
        reseal_for_fuzzing(*seed, &mut damaged[block * BLOCK..(block + count) * BLOCK]);
        assert!(
            !names_a_checksum(&damaged),
            "resealed page at block {block}"
        );
    }
}

#[test]
fn a_damaged_page_of_a_stream_passes_its_checksum_once_resealed() {
    let (logical, _, _, (_, pages)) = stream().unwrap();
    let (image_seed, image_pages) = pages_of_image();
    assert!(!pages.is_empty());
    assert!(pages.len() <= image_pages.len());
    let names_a_checksum = |installed: Result<Engine<MemFs>, String>| match installed {
        Err(error) => error.contains("checksum"),
        Ok(engine) => {
            everything(&engine).is_err_and(|error| error.to_string().contains("checksum"))
                || engine
                    .check()
                    .is_err_and(|error| error.to_string().contains("checksum"))
        }
    };
    for (block, count) in pages {
        let at = (block + count) * BLOCK - 1;
        let damage = [(at >> 16) as u8, (at >> 8) as u8, at as u8, 1];
        assert!(at < logical.len() && *image_seed != 0);
        assert!(
            names_a_checksum(install_damaged(&damage, false).unwrap()),
            "page at block {block}"
        );
        assert!(
            !names_a_checksum(install_damaged(&damage, true).unwrap()),
            "resealed page at block {block}"
        );
    }
}

#[test]
fn a_damaged_page_of_a_database_file_passes_its_checksum_once_resealed() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pages.rhizodb");
    let db = crate::Database::open(&path).unwrap();
    db.execute(
        "UNWIND range(1, 300) AS i INSERT (:Item {i: i, text: 'word ' + toString(i)})",
        &crate::Parameters::new(),
    )
    .unwrap();
    drop(db);
    let file = std::fs::read(&path).unwrap();
    let pages = find_pages_in(&file).unwrap();
    assert!(!pages.1.is_empty());
    let names_a_checksum = |damaged: &[u8]| {
        std::fs::write(&path, damaged).unwrap();
        match crate::Database::open(&path) {
            Err(error) => error.to_string().contains("checksum"),
            Ok(db) => db
                .check()
                .is_err_and(|error| error.to_string().contains("checksum")),
        }
    };
    for (block, count) in &pages.1 {
        let mut damaged = file.clone();
        damaged[(block + count) * BLOCK - 1] ^= 1;
        assert!(names_a_checksum(&damaged), "page at block {block}");
        reseal_pages(&pages, &mut damaged);
        assert!(
            !names_a_checksum(&damaged),
            "resealed page at block {block}"
        );
    }
}

#[test]
fn the_undamaged_stream_installs_once_resealed() {
    assert_eq!(install_resealed_stream(&[]), Ok(()));
}

fn pages_of_image() -> &'static Pages {
    pages().unwrap()
}

#[test]
fn the_undamaged_file_reads_back_once_resealed() {
    assert_eq!(open_resealed_file(&[]), Ok(()));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(crate::test_scale::cases(256)))]

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_damaged_file_never_panics_or_reads_differently(damage in vec(any::<u8>(), 4..64)) {
        prop_assert_eq!(open_damaged_file(&damage), Ok(()));
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_damaged_file_under_valid_checksums_never_panics(damage in vec(any::<u8>(), 4..64)) {
        prop_assert_eq!(open_resealed_file(&damage), Ok(()));
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_damaged_stream_never_panics_or_installs_differently(damage in vec(any::<u8>(), 4..64)) {
        prop_assert_eq!(install_damaged_stream(&damage), Ok(()));
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn a_damaged_stream_under_valid_checksums_never_panics(damage in vec(any::<u8>(), 4..64)) {
        prop_assert_eq!(install_resealed_stream(&damage), Ok(()));
    }

    #[test]
    #[ignore = "left out of mise run check, run by mise run random"]
    fn arbitrary_bytes_never_break_a_decoder(choice in 0u8..10, rest in vec(any::<u8>(), 0..5000)) {
        let input = [[choice].as_slice(), &rest].concat();
        prop_assert_eq!(decode_formats(&input), Ok(()));
    }
}
