# WinFsp performance

This page reports how the WinFsp adapter performs on a hosted Windows VM, and
explains how to run the benchmark yourself and read its log.

In short:

- Cached reads and renames run at about the speed of NTFS on the same machine.
  Updating scattered pages takes up to a third longer.
- Large writes, copies and replacing synced documents take two to three times
  as long. A sync here is a complete commit, which issues about twice as many
  requests to the disk.
- Mount on a drive letter if you create many small files. That takes about twice
  as long as on NTFS, and four times as long if the volume is mounted in a folder:
  a filter driver such as Windows Defender's then opens the parent directory
  several times to look up each new name.
- Listing a directory takes four times as long and reading small files six
  times, because each request makes a round trip to the server.
- Use the default policy. With `--sync`, every change waits for storage: copies
  take seven times as long, and small files over thirty times.

## Write policies compared

| Policy | Behavior |
| --- | --- |
| Default | Uses the Cache Manager for eligible handles. |
| `--buffered` | Batches writes in the driver without using the Windows file cache for the mounted files. |
| `--sync` | Publishes each write before replying. |
| `--direct-image` | Bypasses the cache of the backing file only. |

## Application workload

These results come from [Windows Server 2025, WinFsp 2.1.25156, release build `f60a81c`](https://github.com/GodTamIt/btrfs-driver/actions/runs/52233754067).
Each column gives the median **elapsed milliseconds** for the whole operation
over eight trials with alternating policy order. NTFS is an ordinary directory
on the volume that holds the image. The mounts use a drive letter unless the
column says otherwise. The
[shared client](PERFORMANCE.md#application-workload) checks the files through
the mount and after detaching the image.

| Operation | NTFS | Default | Default in a folder | Default with `--direct-image` | `--sync` |
| --- | ---: | ---: | ---: | ---: | ---: |
| Write 4 MiB and sync | 26.9 | 71.0 | 60.1 | 81.0 | 411 |
| Read back 4 MiB | 0.72 | 0.90 | 0.99 | 1.07 | 9.1 |
| Copy 4 MiB and sync the destination | 26.4 | 59.8 | 49.2 | 57.6 | 421 |
| Read 256 scattered pages | 1.08 | 1.23 | 1.33 | 1.29 | 43.1 |
| Update 32 pages with four syncs | 36.4 | 48.7 | 46.4 | 44.9 | 352 |
| Create 32 small files | 10.5 | 21.6 | 44.5 | 21.2 | 705 |
| Scan 32 directory entries | 0.14 | 0.60 | 0.60 | 0.56 | 0.63 |
| Read 32 small files | 0.96 | 6.0 | 6.8 | 6.0 | 16.8 |
| Save eight documents by replacing the originals | 36.4 | 106 | 110 | 113 | 263 |
| Rename eight files | 3.8 | 3.6 | 4.1 | 3.7 | 86.0 |
| Delete eight files | 1.2 | 2.2 | 2.2 | 2.2 | 167 |

These short, cached runs describe one hosted VM, not a physical drive. Compare
the columns with each other rather than with another run: the same operations
on NTFS vary by a factor of two between hosted VMs, and their disk can stall for
seconds.

## Read, write and metadata rates

The [WinFsp client](../crates/btrfs-winfsp/examples/winfsp-bench) isolates
reads, overwrites and metadata calls. These are median **rates** over eight
trials on the same VM.

| Operation | Unit | Default | `--buffered` | `--sync` | Default with `--direct-image` |
| --- | --- | ---: | ---: | ---: | ---: |
| First read | MiB/s | 403 | 459 | 456 | 80 |
| Repeated reads | MiB/s | 6,909 | 461 | 461 | 6,800 |
| Reads after reopen | MiB/s | 7,044 | 469 | 468 | 6,898 |
| Handle metadata | calls/s | 28,889 | 14,490 | 13,864 | 28,846 |
| Open and close | pairs/s | 4,941 | 3,305 | 3,248 | 4,861 |
| Directory enumeration | scans/s | 1,495 | 1,309 | 1,326 | 1,455 |
| Overwrite 4 MiB, one final sync | MiB/s | 87.2 | 76.1 | 9.0 | 78.3 |
| Overwrite 4 MiB, sync every 128 KiB | MiB/s | 10.1 | 9.5 | 8.9 | 9.9 |

Bypassing the image cache makes the first read much slower.

### Where synced writes spend their time

For individually synced writes under the batching policies, the median server
times were:

| Phase | Median |
| --- | ---: |
| Planning | 0.31 ms |
| Publication | 10.77 ms |
| Handoff | 0.14 ms |

Barriers accounted for 93.7% of the sum of these phases with a cached image,
excluding client, caching and dispatch time. With `--direct-image`, the
transfers themselves take longer and the barriers less.

Each publication issues five transfers: the data, two copies of its tree blocks,
the primary superblock and the previous publication's backup. This disk takes
about 1.6 ms for each one, whether they are issued one at a time or together.

## Run on Windows

Install the [build prerequisites](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64),
use a trusted [fixture set](VALIDATION.md#1-get-the-fixture-set), and put
`TEMP` on local NTFS with at least 512 MiB free. Then, from Developer
PowerShell:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo build --locked --release -p btrfs-winfsp --bin btrfs-winfsp --example winfsp-bench
if ($LASTEXITCODE) { throw 'Build failed' }
& target/release/examples/winfsp-bench.exe target/release/btrfs-winfsp.exe --trials 8 2>&1 | Tee-Object bench.log
if ($LASTEXITCODE) { throw 'Benchmark failed' }
cargo test --locked --release -p btrfs-winfsp --test workload -- --ignored --nocapture
```

Alternatively, dispatch the [WinFsp benchmark](../.github/workflows/winfsp-bench.yml)
workflow and download `winfsp-bench`.

Either way, require both `VERIFIED winfsp-bench` and
`VERIFIED winfsp-workload`. For mounts in a folder and noncached backing images,
also check `VERIFIED winfsp-folder-workload` and
`VERIFIED winfsp-direct-workload`.

After a failure, confirm that the server has exited and the directory mount
has detached before you remove any retained copies.

## Read the benchmark log

Each trial starts seven servers in turn, each with a new, synchronized copy of
the same 256 MiB image:

- **Read-only arms:** `off` (no caching), `lookups` (adapter path and EA
  sizes) and `full` (also host caching).
- **Writable arms:** `writable` (`--sync`), `buffered`, `writeback` (default)
  and `direct` (default plus `--direct-image`).

Each arm checks reads, handle lengths, names and EA size. Read-only arms must
leave the image unchanged. Writable arms verify overwrites through another
handle and reopen the image with the Rust reader after unmount.

### Pair the records

Use a multiple of eight trials to balance read-only order, writable rotation
and overwrite order. Pair `BENCH` records by trial and operation:

- `arm_order` identifies the server's position.
- `target_order` identifies which overwrite ran first.

Application syncs and server barriers are different counts.

### Trace publications

`BTRFS_TRACE_PUBLICATION=1` enables one `BTRFS_TIMING` line per successful
publication.

- `staged_bytes` excludes holes and reservations.
- `writes` and `written_bytes` include metadata, replicas and superblocks.
- `barriers_us` lists flush times **included in** `publication_us`.

The server reports over its entire lifetime, so a publication's proximity to
a `BENCH` line doesn't associate it with that operation.
