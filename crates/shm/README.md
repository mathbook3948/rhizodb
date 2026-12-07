# rhizodb-shm

The platform calls of [`rhizodb`](https://crates.io/crates/rhizodb): a shared mapping of a file seen only as atomic words, byte-range locks, growth of a file with its blocks reserved, whether a file lies on a local file system, how many hard links a file has, a sync of a file's data alone and of a directory, and a move of a file on Windows that never replaces another. `rhizodb` forbids `unsafe` code, so these calls live here.

This crate is an implementation detail of `rhizodb`. Its API makes no stability promise beyond what `rhizodb` needs, and it may change in any release. Use `rhizodb` instead.

## License

Licensed under either of

 * Apache License, Version 2.0
   ([LICENSE-APACHE](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
 * MIT license
   ([LICENSE-MIT](https://github.com/mathbook3948/rhizodb/blob/main/LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.
