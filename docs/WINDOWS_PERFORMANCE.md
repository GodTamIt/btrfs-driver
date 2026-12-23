# WinFsp performance

This page reports how the WinFsp adapter performs on a hosted Windows VM, and
explains how to run the benchmark yourself and read its log.

In short:

- Reads, page updates and renames run at about the speed of NTFS on the same
  machine. Large writes take one and a half to two times as long, and copies
  two to three times.
- Creating, listing, reading and replacing small files takes three to six times
  as long. Each request makes a round trip to the server. A new file causes about
  twenty of them, because a filter driver such as Windows Defender's opens the
  parent directory several times to look up the name.
- Use the default policy. With `--sync`, every change waits for storage: copies
  take five times as long, and small files over thirty times.

## Write policies compared

| Policy | Behavior |
| --- | --- |
| Default | Uses the Cache Manager for eligible handles. |
| `--buffered` | Batches writes in the driver without using the Windows file cache for the mounted files. |
| `--sync` | Publishes each write before replying. |
| `--direct-image` | Bypasses the cache of the backing file only. |

## Application workload

These results come from [Windows Server 2025, WinFsp 2.1.25156, release build `6aae58c`](https://github.com/GodTamIt/btrfs-driver/actions/runs/51122764261).
Each column gives the median **elapsed milliseconds** for the whole operation
over eight trials with alternating policy order. NTFS is an ordinary directory
on the volume that holds the image. The
[shared client](PERFORMANCE.md#application-workload) checks the files through
the mount and after detaching the image.

| Operation | NTFS | Default | Default with `--direct-image` | `--sync` |
| --- | ---: | ---: | ---: | ---: |
| Write 4 MiB and sync | 44.2 | 68.0 | 63.3 | 445 |
| Read back 4 MiB | 0.77 | 1.09 | 0.97 | 5.4 |
| Copy 4 MiB and sync the destination | 42.8 | 85.2 | 74.8 | 440 |
| Read 256 scattered pages | 0.83 | 0.99 | 0.98 | 21.1 |
| Update 32 pages with four syncs | 42.9 | 48.8 | 58.1 | 379 |
| Create 32 small files | 5.5 | 24.6 | 23.9 | 806 |
| Scan 32 directory entries | 0.09 | 0.33 | 0.31 | 0.54 |
| Read 32 small files | 0.51 | 3.2 | 3.0 | 10.8 |
| Save eight documents by replacing the originals | 36.3 | 132 | 109 | 302 |
| Rename eight files | 2.3 | 2.2 | 2.0 | 96.8 |
| Delete eight files | 0.54 | 1.2 | 1.2 | 180 |

These short, cached runs describe one hosted VM, not a physical drive. Compare
the columns with each other rather than with another run: the same operations
on NTFS vary by a factor of two between hosted VMs, and their disk can stall for
seconds. On [another VM](https://github.com/GodTamIt/btrfs-driver/actions/runs/51246363907)
whose disk took half as long again to flush, the 4 MiB write took 2.1 times as
long as on NTFS and the copy 2.9 times, while the other ratios stayed close to
these.

## Read, write and metadata rates

The [WinFsp client](../crates/btrfs-winfsp/examples/winfsp-bench) isolates
reads, overwrites and metadata calls. These are median **rates** over eight
trials on the same VM.

| Operation | Unit | Default | `--buffered` | `--sync` | Default with `--direct-image` |
| --- | --- | ---: | ---: | ---: | ---: |
| First read | MiB/s | 763 | 899 | 921 | 73 |
| Repeated reads | MiB/s | 7,883 | 907 | 912 | 7,993 |
| Reads after reopen | MiB/s | 7,945 | 904 | 902 | 8,363 |
| Handle metadata | calls/s | 49,797 | 26,014 | 25,730 | 50,437 |
| Open and close | pairs/s | 11,629 | 6,961 | 7,011 | 11,695 |
| Directory enumeration | scans/s | 2,977 | 2,689 | 2,690 | 2,970 |
| Overwrite 4 MiB, one final sync | MiB/s | 69.2 | 72.0 | 9.0 | 44.9 |
| Overwrite 4 MiB, sync every 128 KiB | MiB/s | 9.7 | 10.3 | 9.0 | 9.7 |

Bypassing the image cache makes the first read much slower.

### Where synced writes spend their time

For individually synced writes under the batching policies, the median server
times were:

| Phase | Median |
| --- | ---: |
| Planning | 0.18 ms |
| Publication | 11.33 ms |
| Handoff | 0.10 ms |

Barriers accounted for 96.9% of the sum of these phases with a cached image,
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
