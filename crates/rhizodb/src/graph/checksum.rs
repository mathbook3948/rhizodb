use std::sync::OnceLock;

use crc32fast::Hasher;

/// A fresh CRC-32 hasher. The hasher picks its implementation for the CPU once per process and
/// every later one copies that choice, since a part read checks a checksum on each read.
pub(crate) fn hasher() -> Hasher {
    static PROTOTYPE: OnceLock<Hasher> = OnceLock::new();
    PROTOTYPE.get_or_init(Hasher::new).clone()
}

/// The CRC-32 of `bytes`.
pub(crate) fn hash(bytes: &[u8]) -> u32 {
    let mut hasher = hasher();
    hasher.update(bytes);
    hasher.finalize()
}
