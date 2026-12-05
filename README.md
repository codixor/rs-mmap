# rs-mmap

Safe file snapshots, verified and trusted memory maps, and fixed-layout records for Rust. Version 0.4.2 requires Rust 1.99 or later.

## Reading a file

`ReadOnlyFile::view` reads a range from an open file. If memmap2 can verify that the OS prevents changes and truncation, the view maps the original pages directly. For an ordinary file, it copies only the requested range into private memory. Use `FileView::is_file_mapped()` to check which happened. Both kinds of view can outlive the file handle.

```rust
# #[cfg(any(unix, windows))] {
use rs_mmap::ReadOnlyFile;
use std::io::Write;

let mut file = tempfile::tempfile()?;
file.write_all(b"first\nlast\n")?;
let source = ReadOnlyFile::new(file)?;
let first = source.view(0, 5)?;
assert_eq!(&*first, b"first");
assert!(source.with_suffix(5, |tail| tail == b"last\n")?);
# }
# Ok::<(), rs_mmap::MmapError>(())
```

On Windows, ordinary snapshots use explicit read offsets even when two sources share a cloned file handle. When Windows forbids an independent handle, coordinate any external cursor operations with reads so that restoring the original cursor is meaningful.

The source records the length at open. Shrinking the file during a snapshot can produce an I/O error. Concurrent writes can produce a mixture of old and new bytes during the read. After the read, the returned bytes are stable. Opening a complete ordinary file with `ReadOnlyMmap::open` snapshots its entire contents.

A snapshot larger than 64 MiB (`DEFAULT_MAX_SNAPSHOT`) returns `MmapError::SnapshotTooLarge` instead of copying silently. Read a smaller window, use `with_suffix`, raise the limit with `ReadOnlyFile::max_snapshot` or `MmapOptions::max_snapshot`, or map the file as described next. The limit also applies to `map_readwrite` and `map_copy`. Direct views and anonymous allocations are exempt. The Tokio method `snapshot_async` always copies into one owned vector and checks the limit even for directly mappable files.

## Mapping a stable file without copying

For a file that is complete and will not be rewritten, such as a closed log segment or a static asset, `ReadOnlyFile::new_stable` makes every view map the original pages. Nothing is copied, any size is accepted, and views can still outlive the source. On Windows the source creates one file-mapping object and maps every view from it, so repeated windows do not pay for a new mapping object each time. `MmapOptions::map_stable` does the same for one range of a path.

Both are `unsafe` because the OS does not enforce the promise: the file must not be modified or truncated, by any handle or process, until the source and every derived view or clone have been dropped, including gaps between windows. For a single `map_stable` call, keep the file immutable through the last derived view. Changed bytes become visible in existing views, and reading past a truncated end terminates the process. An active log does not meet this contract; follow it with `ReadOnlyFile::new`. After rotation, use a stable source only for a closed segment that all writers will leave unchanged.

After establishing that guarantee, construct the stable source and request checked windows with `source.view(offset, len)`.

| File | Constructor | Copies? |
| --- | --- | --- |
| May still change (active log, config) | `ReadOnlyFile::new` | Yes, one window at a time |
| Sealed memfd or fs-verity file | `ReadOnlyFile::new` | No, the OS guarantees stability |
| Complete and never rewritten | `unsafe ReadOnlyFile::new_stable` | No, the caller guarantees stability |

## Writing and persistence

`MmapOptions::map_readwrite` takes a private snapshot and holds the original file handle for write-back. `flush_range(offset, len)` writes just that range and syncs the file's data. `flush()` writes the whole snapshot. Unflushed edits are discarded on drop. Concurrent writers require coordination, and multi-byte writes are not transactional. Use `map_copy()` for edits that should stay private.

```rust
# #[cfg(any(unix, windows))] {
use rs_mmap::MmapOptions;
use std::io::Write;

let mut file = tempfile::NamedTempFile::new()?;
file.write_all(b"abcdef")?;
let mut bytes = MmapOptions::new().path(file.path()).offset(1).len(3).map_readwrite()?;
bytes[1] = b'X';
bytes.flush_range(1, 1)?;
assert_eq!(std::fs::read(file.path())?, b"abXdef");
# }
# Ok::<(), rs_mmap::MmapError>(())
```

## Fixed-layout records

The `zerocopy-views` feature adds `MmapStruct<T>` and checked typed references and slices. A record occupies exactly the native byte layout of one `T: ZeroCopyView`. Choose a stable layout and define byte order when sharing files between machines. `create` refuses to overwrite an existing path. `flush` writes in place; `flush_atomic` replaces the file through a synced temporary file and a rename. Both constructors resolve relative destinations once. Later working-directory changes cannot redirect the replacement. Coordinate external path changes because replacement targets the current entry at that absolute path. A directory sync can fail after replacement. The rename creates a new file, so other open handles and locks keep the old one. `ByteArrayExt` reads and writes bounded, zero-padded UTF-8 fields.

```rust
# #[cfg(all(feature = "zerocopy-views", any(unix, windows)))] {
use rs_mmap::{ByteArrayExt, MmapStruct};

let dir = tempfile::tempdir()?;
let path = dir.path().join("label");
let mut label = MmapStruct::create(&path, [0u8; 16])?;
label.set_str("Málaga")?;
label.flush()?;
drop(label);
let reopened = MmapStruct::<[u8; 16]>::open(path)?;
assert_eq!(reopened.as_slice().as_str()?, "Málaga");
# }
# Ok::<(), Box<dyn std::error::Error>>(())
```

## memmap2 compatibility

On native targets, `rs_mmap::compat` re-exports memmap2 0.9.12 and permits compatible 0.9.x updates. Existing memmap2 handles keep their type identity. `ReadOnlyMmap::from(map)` adopts an immutable map, and `Mmap::<ReadWrite>::from(map)` adopts a mutable map with native flush semantics. Both preserve the mapped address. The compatibility namespace exposes memmap2's original safety contracts.

```rust
# #[cfg(any(unix, windows))] {
use rs_mmap::{compat, ReadOnlyMmap};

let mut raw = compat::MmapMut::map_anon(4)?;
raw.copy_from_slice(b"data");
let map = raw.make_read_only()?;
let address = map.as_ptr();
let shared = ReadOnlyMmap::from(map);
assert_eq!(address, shared.as_ptr());
# }
# Ok::<(), std::io::Error>(())
```

## Migrating from 0.3

Ordinary files still use safe snapshots. Version 0.4 adds the unsafe stable-file constructors described above and a default 64 MiB snapshot limit. Applications matching on `MemoryAdvice` must remove uses of `DontNeed`, `Cold`, and `PageOut`. Use a smaller window or configure `max_snapshot` when upgrading callers that take larger snapshots.

## Shared mappings

Enable `shared` on Unix or Windows targets with 64-bit atomics. Defaults are unchanged. Ordinary `map_readwrite()` still creates a snapshot and writes it back only on explicit flush. A `SharedMmap` is live. Another process sees writes without a flush. Call `flush()` for file writeback and data synchronization.

```rust
# #[cfg(all(feature = "shared", target_os = "linux", target_has_atomic = "64"))] {
use rs_mmap::SharedMmap;
use std::sync::atomic::Ordering;

let writer = SharedMmap::sealed(64)?;
let reader = SharedMmap::from_sealed_fd(&writer)?;
writer.write_from(8, b"ready")?;
writer.atomic_u64(0)?.store(1, Ordering::Release);
if reader.atomic_u64(0)?.load(Ordering::Acquire) == 1 {
    let mut bytes = [0; 5];
    reader.read_into(8, &mut bytes)?;
    assert_eq!(&bytes, b"ready");
}
# }
# Ok::<(), rs_mmap::MmapError>(())
```

For an ordinary writable file, use the unsafe `MmapOptions::map_shared` constructor. Keep the file from shrinking below the mapped extent for the entire mapping lifetime, including after growth. The physical extent covers complete eight-byte words. For example, a logical 13-byte window at offset zero needs at least 16 bytes of backing. Supply the logical length with `.len(13)`. The constructor rejects insufficient backing. Linux `sealed(len)` rounds its descriptor up automatically and exposes the requested logical length. Reopening the descriptor exposes the padded length. Both shrink and grow seals are checked before trusting a supplied descriptor.

**Interprocess access protocol.** All participants, including descriptor recipients, must coordinate conflicting accesses over the full physical words, including padding and future growth. Size seals alone cannot coordinate access. Use the same aligned 64-bit atomic words and native byte order in every mapping. Mixing independent byte stores, overlapping atomic widths or ordinary concurrent writes is outside that protocol. The checked `atomic_u8`, `atomic_u32`, `atomic_u64` and `atomic_u64_slice` views use a common word width internally. Smaller stores preserve adjacent fields with compare-and-exchange. Offsets are bytes, alignment follows the file offset, and the slice count is in words. No live byte references escape. Copies spanning words can see multiple updates. Use an application publication protocol for coherent records. Visibility and durability are separate.

`grow(self, new_len)` consumes the old view and reopens the same file. Growth inside existing backing works on supported native targets. Linux and Windows can also extend the file, subject to filesystem, seals and open handles. Elsewhere extend the file first. Failed growth consumes the handle and an extension can remain on disk. No shrinking is offered. Coordinate the expanded word range before growth. Newly visible bytes may already contain peer data, and Windows does not guarantee zero-filled file extension. Initialize new fields under exclusive coordination before publishing them.

On Linux 5.4 and later, `release_pages` requests `MADV_PAGEOUT` on the intersecting pages. This preserves the contents and validity of outstanding views. The kernel can keep some or all pages resident. Use `flush` for durability. Unsupported kernels can return an I/O error. There is no destructive discard fallback.

## Migrating from 0.2

| Earlier API | 0.4.2 equivalent |
| --- | --- |
| Shared writable mapping, `.shared()` | Enable `shared` and use `map_shared` with atomic views or copies. |
| Private mapping, `.private()` | Use `map_copy()` for private edits. |
| Stable read-only mappings | Use `new_stable` or `map_stable` only while the file stays immutable. Windows reuses a mapping object across windows. External section import remains unavailable. |
| `AsyncMmap` | Enable `tokio`. Use builder methods `open_async`, `map_readonly_async`, `map_readwrite_async`, `Arc<ReadOnlyFile>::snapshot_async` and `Arc<Mmap<ReadWrite>>::flush_async`. These run on the blocking pool. Later direct page accesses can still block. Cancelling a wait does not cancel work already running. |
| `MemoryAdvice::DontNeed` | Linux `release_pages(range)` on shared or known stable read-only file mappings. The kernel operates at page granularity. Snapshots, private and unclassified imported maps are rejected. |
| `MemoryAdvice::Cold`, `MemoryAdvice::PageOut` | No direct equivalent. Releasing residency has different semantics. |
| Protection flags | Choose a typed mode. Changing page permissions underneath outstanding Rust references can invalidate their access guarantees. |
| Resize | Consume a shared mapping with `grow`. Existing views cannot survive remapping and truncation would invalidate peers. |
| `NumaBinder` | Enable `numa` for mapping-bound `bind_to_node(NumaNode(...))`. Linux requests a policy for future faults on known anonymous storage and live tmpfs mappings, including ordinary memfd storage. Success does not move existing pages or guarantee placement. Ordinary shared disk files, direct read-only files, heap storage and unclassified imports are rejected. |

## Platform checks

WebAssembly supports owned bytes and checked slices. Native file mappings and the Tokio wrappers are unavailable there. The development toolchain is Rust 1.100. Linux CI checks dependency policy, bounded fuzzing, Miri on the in-memory atomic logic and the public API against 0.4.0 and 0.4.1. Run `bash scripts/target-matrix.sh` separately for cross-target checks. Only `src/trusted.rs` may contain unsafe Rust, including in tests and benchmarks.

Run `cargo bench --bench file_windows` for snapshots and positional reads, plus a verified sealed mapping on Linux. For the original trusted mapping comparison on native systems run `cargo test --release --lib trusted_file_windows -- --ignored`. Both use a 64 MiB fixture by default. [Historical measurements](https://github.com/codixor/rs-mmap/tree/v0.2.3/benchmarks) predate this release.

## Releases

Pushes to `main` run the checks only. To publish, push a `v<version>` tag that matches the package version in `Cargo.toml`. After the tagged commit passes the checks, the workflow publishes `rs-mmap` to crates.io and creates the GitHub release for that tag.
