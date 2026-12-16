# WinFsp performance

This page reports how the WinFsp adapter performs on a hosted Windows VM, and
explains how to run the benchmark yourself and read its log.

In short:

- Use default writeback for repeated reads and for applications that sync
  after several writes. In this workload the default copies a 4 MiB file in
  120 ms and updates 32 scattered pages in 133 ms.
- Small-file creation takes about two seconds for 32 files with either write
  policy.
- If you sync each overwrite separately, the server spends most of its time
  waiting on storage.

## Write policies compared

| Policy | Behavior |
| --- | --- |
| Default | Uses the Cache Manager for eligible handles. |
| `--buffered` | Batches writes in the driver without using the Windows file cache for the mounted files. |
| `--sync` | Publishes each write before replying. |
| `--direct-image` | Bypasses the cache of the backing file only. |

## Application workload

These results come from [Windows Server 2025, WinFsp 2.1.25156, release build `3347315`](https://github.com/GodTamIt/btrfs-driver/actions/runs/49851049690).
Each column gives the median **elapsed milliseconds** for the whole operation
over two runs in opposite policy order. The [shared client](PERFORMANCE.md#application-workload)
checks the files through the mount and after detaching the image.

| Operation | Default | `--sync` | Default with `--direct-image` |
| --- | ---: | ---: | ---: |
| Write 4 MiB and sync | 116 | 997 | 146 |
| Read back 4 MiB | 1.3 | 9.5 | 1.4 |
| Copy 4 MiB and sync the destination | 120 | 1,009 | 142 |
| Read 256 scattered pages | 1.2 | 35.1 | 1.2 |
| Update 32 pages with four syncs | 133 | 1,013 | 154 |
| Create 32 small files | 1,973 | 1,988 | 2,133 |
| Scan 32 directory entries | 0.53 | 0.59 | 0.56 |
| Read 32 small files | 5.3 | 15.7 | 5.5 |
| Save eight documents by replacing the originals | 1,040 | 800 | 970 |
| Rename eight files | 281 | 285 | 263 |
| Delete eight files | 451 | 358 | 572 |

These short, cached runs describe one hosted VM, not a physical drive. The
direct-image trials follow the cached-image trials, so for a balanced
comparison of backing file policies, use the eight-trial test below.

## Read, write and metadata rates

The [WinFsp client](../crates/btrfs-winfsp/examples/winfsp-bench) isolates
reads, overwrites and metadata calls. These are median **rates** over eight
trials on the same VM.

| Operation | Unit | Default | `--buffered` | `--sync` | Default with `--direct-image` |
| --- | --- | ---: | ---: | ---: | ---: |
| First read | MiB/s | 418 | 484 | 480 | 53 |
| Repeated reads | MiB/s | 5,924 | 512 | 510 | 5,662 |
| Reads after reopen | MiB/s | 6,361 | 525 | 514 | 6,248 |
| Handle metadata | calls/s | 28,201 | 14,679 | 14,043 | 27,888 |
| Open and close | pairs/s | 6,623 | 4,116 | 3,898 | 6,672 |
| Directory enumeration | scans/s | 1,884 | 1,665 | 1,641 | 1,870 |
| Overwrite 4 MiB, one final sync | MiB/s | 43.50 | 35.02 | 2.54 | 32.16 |
| Overwrite 4 MiB, sync every 128 KiB | MiB/s | 2.50 | 2.44 | 2.48 | 2.37 |

In every default trial, the batched overwrite published a single 4 MiB
generation. Bypassing the image cache made the first read slower in all eight
trials.

### Where synced writes spend their time

For the 256 individually synced writes, the median server times were:

| Phase | Median |
| --- | ---: |
| Planning | 0.20 ms |
| Publication | 47.30 ms |
| Handoff | 0.23 ms |

Barriers accounted for 98.5% of the sum of these phases across all writes,
excluding client, caching and dispatch time. With `--direct-image` the
barrier share fell to 14.3%, but the transfers themselves took longer: the
median publication time was 49.05 ms.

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
`VERIFIED winfsp-workload`. For noncached backing images, also check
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
