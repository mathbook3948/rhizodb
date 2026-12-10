use std::sync::Arc;
use std::sync::OnceLock;

use super::block_file::BlockFile;
use super::block_file::BlockSize;
use super::block_file::FileSystem;
use super::error::EngineError;
use super::header::Header;
use super::layout::BLOCK;
use super::layout::BlockRef;
use super::layout::HEADER_SLOTS;
use super::layout::WAL_BLOCK;
use super::mem_fs::MemFs;
use super::page::PageHeader;
use super::page::is_sealed;
use super::page::page_seed;
use super::page::reseal_for_fuzzing;
use super::snapshot::install;
use super::snapshot::seal;
use super::snapshot::unseal;
use super::store::CheckpointMode;
use super::store::Engine;
use super::store::EngineOptions;
use super::wal_format::SegmentHeader;
use super::wal_format::decode_record;
use super::wal_format::encode_record;
use super::wal_format::seal_record;
use crate::storage::Entry;
use crate::storage::ReadTransaction;
use crate::storage::Storage;
use crate::storage::StorageError;
use crate::storage::Table;
use crate::storage::WriteTransaction;

fn block_of(bytes: &[u8], size: usize) -> Vec<u8> {
    let mut block = bytes.to_vec();
    block.resize(size, 0);
    block
}

/// Decodes `bytes` with the engine decoder its first byte picks, and fails when a decoded value
/// does not encode back to the bytes it came from. A panic anywhere is a bug the fuzzer reports.
pub(crate) fn decode_formats(bytes: &[u8]) -> Result<(), String> {
    let Some((&choice, rest)) = bytes.split_first() else {
        return Ok(());
    };
    match choice % 5 {
        0 => {
            let block = block_of(rest, BLOCK);
            if let Ok(header) = Header::decode(&block)
                && header.encode() != block
            {
                return Err(format!("header {header:?} encodes to other bytes"));
            }
        }
        1 => {
            let block = block_of(rest, WAL_BLOCK);
            if let Ok(header) = SegmentHeader::decode(&block)
                && header.encode() != block
            {
                return Err(format!("segment header {header:?} encodes to other bytes"));
            }
        }
        2 => {
            let at = rest
                .get(12..20)
                .and_then(|raw| <[u8; 8]>::try_from(raw).ok())
                .map(u64::from_le_bytes)
                .and_then(|raw| BlockRef::from_raw(raw).ok())
                .unwrap_or(BlockRef::NULL);
            let blocks = rest.len().div_ceil(BLOCK).max(1);
            let page = block_of(rest, blocks * BLOCK);
            if let Ok(header) = PageHeader::open(0, &page, at) {
                let mut again = page.clone();
                header
                    .seal(0, &mut again)
                    .map_err(|error| error.to_string())?;
                if again != page {
                    return Err(format!("page header {header:?} seals to other bytes"));
                }
            }
        }
        _ => {
            let mut record = rest.to_vec();
            if choice % 5 == 4 && record.len() >= 54 {
                seal_record(0, &mut record).map_err(|error| error.to_string())?;
            }
            if let Ok((decoded, length)) = decode_record(0, &record) {
                let mut again = encode_record(&decoded).map_err(|error| error.to_string())?;
                seal_record(0, &mut again).map_err(|error| error.to_string())?;
                if again != record[..length] {
                    return Err(format!("record {decoded:?} encodes to other bytes"));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "fuzz.test.rs"]
mod tests;

const FILE: &str = "fuzzed.rhizo";

fn fuzz_options() -> EngineOptions {
    EngineOptions {
        segment_target: 1 << 20,
        memtable_limit: u64::MAX,
        wal_limit: u64::MAX,
        checkpoint: CheckpointMode::Inline,
        cache_bytes: 64 * BLOCK,
        reclaim_slack: 64 << 10,
        stage_floor: 8,
        max_retained_bytes: EngineOptions::default().max_retained_bytes,
        pin_limit: EngineOptions::default().pin_limit,
        build: 0,
        admit_after_open: false,
        ..EngineOptions::default()
    }
}

type Image = (Vec<u8>, Vec<(Table, Entry)>);

fn everything(engine: &Engine<MemFs>) -> Result<Vec<(Table, Entry)>, StorageError> {
    let read = engine.begin_read()?;
    let mut all = Vec::new();
    for table in Table::ALL {
        for (key, value) in read.scan_prefix(table, &[])? {
            if read.get(table, &key)?.as_deref() != Some(value.as_slice()) {
                return Err(EngineError::corrupt("a get differs from the scan").into());
            }
            all.push((table, (key, value)));
        }
    }
    Ok(all)
}

fn build_image() -> Result<Image, String> {
    let fs = Arc::new(MemFs::default());
    let engine =
        Engine::open(Arc::clone(&fs), FILE, fuzz_options()).map_err(|error| error.to_string())?;
    let mut write = engine.begin_write().map_err(|error| error.to_string())?;
    for index in 0..120u32 {
        let key = [
            index.to_be_bytes().as_slice(),
            &vec![b'k'; (index % 5) as usize * 300],
        ]
        .concat();
        let value = vec![index as u8; [3, 900, 1500, 5000][(index % 4) as usize]];
        let table = Table::ALL[(index % 3) as usize];
        write
            .put(table, &key, &value)
            .map_err(|error| error.to_string())?;
    }
    write.commit().map_err(|error| error.to_string())?;
    engine.checkpoint().map_err(|error| error.to_string())?;
    let expected = everything(&engine).map_err(|error| error.to_string())?;
    drop(engine);
    let file = fs
        .open(FILE, BlockSize::new(BLOCK).ok_or("block size")?)
        .map_err(|error| error.to_string())?;
    let blocks = file.block_count().map_err(|error| error.to_string())?;
    let mut image = vec![0; blocks as usize * BLOCK];
    file.read(0, &mut image)
        .map_err(|error| error.to_string())?;
    Ok((image, expected))
}

fn image() -> Result<&'static Image, String> {
    static IMAGE: OnceLock<Result<Image, String>> = OnceLock::new();
    IMAGE
        .get_or_init(build_image)
        .as_ref()
        .map_err(Clone::clone)
}

fn xor_pairs(target: &mut [u8], bytes: &[u8]) {
    for pair in bytes.as_chunks::<4>().0 {
        let offset =
            (usize::from(pair[0]) << 16 | usize::from(pair[1]) << 8 | usize::from(pair[2]))
                % target.len();
        target[offset] ^= pair[3];
    }
}

/// Damages a cleanly closed database file by `bytes`, read as pairs of a three-byte offset and a
/// byte to xor there, opens it, and reads every entry. Opening or reading may fail, but a panic,
/// or entries that differ from the undamaged file's without an error, is a bug.
pub(crate) fn open_damaged_file(bytes: &[u8]) -> Result<(), String> {
    let (pristine, expected) = image()?;
    let mut damaged = pristine.clone();
    xor_pairs(&mut damaged, bytes);
    let fs = Arc::new(MemFs::default());
    let size = BlockSize::new(BLOCK).ok_or("block size")?;
    let file = fs.create(FILE, size).map_err(|error| error.to_string())?;
    file.write(0, &damaged).map_err(|error| error.to_string())?;
    drop(file);
    let Ok(engine) = Engine::open(fs, FILE, fuzz_options()) else {
        return Ok(());
    };
    match everything(&engine) {
        Ok(found) if &found != expected => {
            Err("damage changed what reads return without an error".to_owned())
        }
        Ok(_) => engine.check().map(drop).or(Ok(())),
        Err(_) => Ok(()),
    }
}

const PAGE_BLOCKS: usize = 8;

/// The seed of a database's page checksums, and the first block and block count of every page
/// in a file of it.
pub(crate) type Pages = (u64, Vec<(usize, usize)>);

fn sealed_in(seed: u64, bytes: &[u8], first: usize) -> Vec<(usize, usize)> {
    let blocks = bytes.len() / BLOCK;
    let mut pages = Vec::new();
    let mut block = first;
    while block < blocks {
        let found = (1..=PAGE_BLOCKS.min(blocks - block))
            .find(|count| is_sealed(seed, &bytes[block * BLOCK..(block + count) * BLOCK]));
        if let Some(count) = found {
            pages.push((block, count));
        }
        block += found.unwrap_or(1);
    }
    pages
}

/// Finds every page of the undamaged database `file` by its checksum.
pub(crate) fn find_pages_in(file: &[u8]) -> Result<Pages, String> {
    let header = Header::decode(file.get(..BLOCK).ok_or("the file has no header")?)
        .map_err(|error| error.to_string())?;
    let seed = page_seed(header.database_id);
    Ok((seed, sealed_in(seed, file, HEADER_SLOTS as usize)))
}

/// Writes the checksum of every page of `pages` in `file` again, leaving out the pages that a
/// shortened `file` no longer holds whole.
pub(crate) fn reseal_pages((seed, pages): &Pages, file: &mut [u8]) {
    for (block, count) in pages {
        if let Some(page) = file.get_mut(block * BLOCK..(block + count) * BLOCK) {
            reseal_for_fuzzing(*seed, page);
        }
    }
}

fn find_pages() -> Result<Pages, String> {
    find_pages_in(&image()?.0)
}

fn pages() -> Result<&'static Pages, String> {
    static PAGES: OnceLock<Result<Pages, String>> = OnceLock::new();
    PAGES.get_or_init(find_pages).as_ref().map_err(Clone::clone)
}

/// Damages a cleanly closed database file by `bytes` as [`open_damaged_file`] does, writes the
/// checksum of every page again so the damage passes it, opens the file, reads every entry, and
/// checks it. Damage under a valid checksum may read as other entries, so only a panic, a hang,
/// or an allocation the fuzzer bounds is a bug.
pub(crate) fn open_resealed_file(bytes: &[u8]) -> Result<(), String> {
    let (pristine, _) = image()?;
    let mut damaged = pristine.clone();
    xor_pairs(&mut damaged, bytes);
    reseal_pages(pages()?, &mut damaged);
    let Ok(engine) = open_image(&damaged) else {
        return Ok(());
    };
    let _ = everything(&engine);
    let _ = engine.check();
    Ok(())
}

fn open_image(image: &[u8]) -> Result<Engine<MemFs>, String> {
    let fs = Arc::new(MemFs::default());
    let size = BlockSize::new(BLOCK).ok_or("block size")?;
    let file = fs.create(FILE, size).map_err(|error| error.to_string())?;
    file.write(0, image).map_err(|error| error.to_string())?;
    drop(file);
    Engine::open(fs, FILE, fuzz_options()).map_err(|error| error.to_string())
}

const FILE_BLOCKS_AT: usize = 40;

type Stream = (Vec<u8>, u64, Vec<(Table, Entry)>, Pages);

fn build_stream() -> Result<Stream, String> {
    let (image, expected) = image()?;
    let fs = Arc::new(MemFs::default());
    let size = BlockSize::new(BLOCK).ok_or("block size")?;
    let file = fs.create(FILE, size).map_err(|error| error.to_string())?;
    file.write(0, image).map_err(|error| error.to_string())?;
    drop(file);
    let engine = Engine::open(fs, FILE, fuzz_options()).map_err(|error| error.to_string())?;
    let export = engine.export(&[]).map_err(|error| error.to_string())?;
    let mut stream = vec![0; usize::try_from(export.len()).map_err(|error| error.to_string())?];
    let read = export
        .read_at(0, &mut stream)
        .map_err(|error| error.to_string())?;
    stream.truncate(read);
    let logical = unseal(&stream);
    let file_blocks = logical
        .get(FILE_BLOCKS_AT..FILE_BLOCKS_AT + 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or("the stream holds no manifest")?;
    let (seed, _) = pages()?;
    let pages = (*seed, sealed_in(*seed, &logical, 0));
    Ok((logical, file_blocks, expected.clone(), pages))
}

fn stream() -> Result<&'static Stream, String> {
    static STREAM: OnceLock<Result<Stream, String>> = OnceLock::new();
    STREAM
        .get_or_init(build_stream)
        .as_ref()
        .map_err(Clone::clone)
}

/// Damages a snapshot stream of a database by `bytes`, read as pairs of a three-byte offset and a
/// byte to xor there, seals its chunks again so the damage passes their checksums, and installs
/// it. Installing may fail, but a panic, or an installed database whose entries differ from the
/// source's without an error, is a bug. A file length the damage raised past four times the
/// source's is left out, since memory holds the file the install writes.
pub(crate) fn install_damaged_stream(bytes: &[u8]) -> Result<(), String> {
    let Ok(engine) = install_damaged(bytes, false)? else {
        return Ok(());
    };
    let (_, _, expected, _) = stream()?;
    match everything(&engine) {
        Ok(found) if &found != expected => {
            Err("damage changed what reads return without an error".to_owned())
        }
        Ok(_) => engine.check().map(drop).or(Ok(())),
        Err(_) => Ok(()),
    }
}

/// Damages a snapshot stream as [`install_damaged_stream`] does, and also writes the checksum
/// of every page it carries again, so the installed file's pages pass theirs, installs it,
/// reads every entry, and checks it. Damage under a valid checksum may read as other entries,
/// so only a panic, a hang, or an allocation the fuzzer bounds is a bug.
pub(crate) fn install_resealed_stream(bytes: &[u8]) -> Result<(), String> {
    if let Ok(engine) = install_damaged(bytes, true)? {
        let _ = everything(&engine);
        let _ = engine.check();
    }
    Ok(())
}

fn install_damaged(bytes: &[u8], reseal: bool) -> Result<Result<Engine<MemFs>, String>, String> {
    let (pristine, file_blocks, _, pages) = stream()?;
    let mut damaged = pristine.clone();
    xor_pairs(&mut damaged, bytes);
    if reseal {
        reseal_pages(pages, &mut damaged);
    }
    let claimed = damaged
        .get(FILE_BLOCKS_AT..FILE_BLOCKS_AT + 8)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u64::from_le_bytes);
    if claimed > file_blocks.saturating_mul(4) {
        return Ok(Err("the damage claims too long a file".to_owned()));
    }
    let sealed = seal(&damaged);
    Ok(install(
        Arc::new(MemFs::default()),
        FILE,
        sealed.as_slice(),
        fuzz_options(),
        true,
    )
    .map_err(|error| error.to_string()))
}
