# WinFsp mount benchmark

Run the [client](../crates/btrfs-winfsp/examples/winfsp-bench) and server from
one release build on Windows x64. Use only the trusted [smoke fixtures](VALIDATION.md#1-get-the-fixture-set).
Install the [Windows build prerequisites](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64)
and put `TEMP` on a local NTFS volume with at least 512 MiB of scratch space.
From Developer PowerShell at the workspace root:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo build --locked --release -p btrfs-winfsp --bin btrfs-winfsp --example winfsp-bench
if ($LASTEXITCODE) { throw 'Build failed' }
& target/release/examples/winfsp-bench.exe target/release/btrfs-winfsp.exe --trials 6 2>&1 | Tee-Object bench.log
if ($LASTEXITCODE) { throw 'Benchmark failed' }
```

Alternatively, dispatch [WinFsp benchmark](../.github/workflows/winfsp-bench.yml)
from GitHub Actions and download the `winfsp-bench` log artifact. Use only
successful runs ending in `VERIFIED winfsp-bench`. Record the revision,
Windows and WinFsp versions, hardware and storage with local results.

## Trials

The client verifies both fixture hashes and contents before and after the run.
It seeds a private 256 MiB copy of `populated.img` with deterministic data and
64 files with two user EAs each. Every arm starts a new server, NTFS directory
mount and byte-for-byte copy of that seed. The client calls `sync_all` on
both the initial copy before seeding and each arm's copy before mounting, so
the first timed flush does not have to write out the copy. One trial runs
these arms:

| Mode | Adapter path and EA size caches | WinFsp file and directory info timeouts | Regular file cache |
| --- | --- | --- | --- |
| `off` | Off | Zero | Disabled on open |
| `lookups` | On | Zero | Disabled on open |
| `full` | On | `u32::MAX` | Allowed |
| `writable` | Off | Zero | Disabled; `--sync` publishes each write |
| `buffered` | Off | Zero | Disabled; the driver batches writes |
| `writeback` | Off | Infinite file, zero directory | Windows Cache Manager and driver batching |

Even trials reverse the three read-only arms. Compare `lookups` with `off`
to measure the adapter changes, and `full` with `lookups` to measure the host
cache policy. Pair rows by trial and operation. Report the number of verified
pairs and median rates or paired ratios. Three writable arms follow the
read-only trials. Compare `--write --sync`, `--write --buffered` and `--write`
at the same application flush points.

Use a multiple of six trials to balance both orders. Rotate the three
writable modes one place each trial. All three modes run `overwrite-batch`
first on odd trials and `overwrite-sync` first on even trials. Each mode
runs in every position with each target first. `arm_order` counts from 1 to
6 within the trial. The `target_order` on overwrite `BENCH` rows counts from
1 to 2 within the arm.

Each arm checks every read pass, handle length and directory listing, then
queries the Windows EA size of one listed file. The read-only arms check
write denial and compare the entire image with the seed after unmount.
Each writable arm compares the original and replacement bytes through a
separate handle opened before the first write. After clean unmount
the Rust reader opens the image and verifies both overwritten files and the
read file. These checks do not simulate power loss. If the client retains a
scratch directory on failure, confirm the server has exited and the mount has
detached before deleting it.

## Server timings

The client sets `BTRFS_TRACE_PUBLICATION=1` on each writable server, not on
the offline seed preparation. It drains server stderr during the run and
adds `trial`, `mode` and `arm_order` to each `BTRFS_TIMING` line in `bench.log`
after server exit. A writable arm without timing lines fails verification.

Group timing lines by trial and mode. The server emits one line per
successful publication. `staged_bytes` excludes holes and reservations;
`writes` and `written_bytes` include metadata, replicas and superblocks.
`planning_us`, `publication_us` and `handoff_us` measure encoding and
placement, device I/O and generation installation respectively. The
comma-separated `barriers_us` are included in `publication_us`, in order.
These records
cover the whole server lifetime, including work outside timed operations.
Their position relative to `BENCH` rows does not identify the operation
that triggered a publication.

## Default Windows writeback

[Six verified trials](https://github.com/GodTamIt/btrfs-driver/actions/runs/49758448077)
at `ddbcc2b` used WinFsp 2.1 on a hosted Windows VM. The default arm passed
`--write` with no cache override. These are median rates on independent,
synchronized copies. Compare columns within this run, not absolute rates
across different hosted VMs.

| Operation | Unit | `--sync` | `--buffered` | Default |
| --- | --- | ---: | ---: | ---: |
| First read | MiB/s | 664.81 | 666.42 | 560.73 |
| Repeated reads | MiB/s | 674.47 | 671.34 | 8,340.19 |
| Reads after reopen | MiB/s | 680.03 | 668.02 | 8,370.79 |
| Handle metadata | operations/s | 22,705 | 22,457 | 42,699 |
| Open and close | operations/s | 5,028 | 4,995 | 7,248 |
| Enumeration | operations/s | 1,633 | 1,637 | 1,758 |
| Batched overwrite | MiB/s | 2.50 | 39.34 | 37.87 |
| Synced overwrite | MiB/s | 2.49 | 2.60 | 2.33 |

The default wins on repeated reads, including after reopening, but not on
first reads or batch throughput. Its batch rates ranged from 13.54 to
59.81 MiB/s. Both buffered policies published one 4 MiB generation per batch
in every trial. For the default's 192 individually synchronized writes,
median planning, publication and handoff times were 0.22, 42.47 and 0.24 ms.
Barriers took 98.8% of the combined time. Directory, security, EA and volume
queries use separate zero timeouts; only file information needs the infinite
timeout for caching.

## Cache Manager writeback

[Six verified trials](https://github.com/GodTamIt/btrfs-driver/actions/runs/49714527816)
at `8305694` used `windows-2025` image `20261207.335.1`, WinFsp 2.1.25156
and synchronized private NTFS image copies. Median results:

| Operation | Unit | Immediate | Buffered | Writeback |
| --- | --- | ---: | ---: | ---: |
| First read | MiB/s | 438.62 | 440.82 | 387.86 |
| Repeated reads | MiB/s | 445.98 | 443.67 | 6,422.47 |
| Reads after reopen | MiB/s | 447.01 | 446.78 | 6,224.16 |
| Handle metadata | ops/s | 13,756 | 13,914 | 376,980 |
| Open and close | ops/s | 2,854 | 2,865 | 4,294 |
| Directory listing | ops/s | 996 | 987 | 1,468 |
| Batched overwrite | MiB/s | 2.65 | 41.22 | 47.30 |
| Synced overwrite | MiB/s | 2.66 | 2.61 | 2.64 |

Caching improved repeat reads in every trial but reduced first-pass throughput.
The buffered and writeback arms each published one 4 MiB generation plus 32
128 KiB generations per trial. Immediate mode published 64 per trial. The
median generation handoff took 0.29–0.31 ms across these modes; device
publication took 44.5–45.3 ms. Batching did not remove the cost of each
explicit barrier. This workload uses single-name files eligible for caching,
not the uncached hard-link fallback.

[Six further trials](https://github.com/GodTamIt/btrfs-driver/actions/runs/49720246660)
at `ca435ea` passed `--write` without a cache switch for the buffered arm
and `--write --sync` for the immediate arm. Each default batch still published
one 4 MiB generation. Median rates in MiB/s:

| Operation | `--sync` | Default | `--writeback` |
| --- | ---: | ---: | ---: |
| First read | 478.39 | 484.57 | 433.73 |
| Repeated reads | 486.43 | 486.13 | 7,179.96 |
| Batched overwrite | 3.73 | 59.63 | 54.07 |
| Synced overwrite | 3.78 | 3.83 | 3.71 |

The order of the two batched write rates reversed between VMs. Both
buffered policies outperformed immediate publication on batched overwrites;
neither removed the storage cost of a flush after every block.

## Synchronized copies and server measurements

[Four verified pairs](https://github.com/GodTamIt/btrfs-driver/actions/runs/49704117991)
at `ae8e081` used `windows-2025` image `20261213.340.1` and WinFsp 2.1.25156.
The image copy was synchronized and both target orders ran in both arm orders.
Median throughput in MiB/s:

| Operation | Immediate | Buffered |
| --- | ---: | ---: |
| `overwrite-batch` | 2.49 | 37.64 |
| `overwrite-sync` | 2.21 | 2.50 |

Every immediate arm published 64 generations of 128 KiB. Every buffered arm
published one generation of 4 MiB and 32 of 128 KiB. The batch survived all
32 writes in every trial. This workload does not interleave Explorer queries,
namespace edits or other clients with the writes.

| Staged bytes | Samples | Planning (ms) | Publication (ms) | Data barrier (ms) | Primary barrier (ms) | Secondary barrier (ms) | Handoff (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 128 KiB | 384 | 0.32 | 46.56 | 37.44 | 4.16 | 4.11 | 2.18 |
| 4 MiB | 4 | 0.88 | 93.51 | 83.78 | 4.12 | 4.23 | 2.31 |

Each column is a separate median. Across the 384 small commits, barriers
accounted for 99.7% of total publication time and 94.9% of planning,
publication and handoff combined. This excludes staging, queueing and the
client round trip. The high barrier cost is specific to this storage stack.
The gap from earlier trials is consistent with an expensive first flush of
a dirty copy, but those runs used different VMs and did not time barriers.

## Earlier hosted measurements

The runs below used unsynced image copies and always timed `overwrite-batch`
first. They do not isolate the cost of the first image flush.

[Four verified trials](https://github.com/GodTamIt/btrfs-driver/actions/runs/49668836916)
at `0e3b656` used `windows-2025` image `20261207.335.1`, WinFsp 2.1.25156
and Rust 1.100.1. Median rates on one hosted VM:

| Operation | Unit | Off | Lookups | Full | Writable |
| --- | --- | ---: | ---: | ---: | ---: |
| First read | MiB/s | 758 | 746 | 641 | 755 |
| Repeated reads | MiB/s | 763 | 756 | 6,726 | 763 |
| Reads after reopen | MiB/s | 766 | 779 | 7,019 | 770 |
| Handle metadata | ops/s | 21,007 | 20,704 | 495,442 | 20,176 |
| Open and close | ops/s | 5,131 | 5,601 | 9,141 | 4,998 |
| Directory listing | ops/s | 1,187 | 1,673 | 2,356 | 1,174 |
| Batched overwrite | MiB/s | — | — | — | 1.43 |
| Synced overwrite | MiB/s | — | — | — | 3.22 |

Full caching improved repeated reads and metadata queries in every trial,
but reduced first-pass throughput. The two overwrite workloads ran in fixed
order on different files. Their difference does not establish a benefit
from requesting extra flushes. These measurements do not compare Windows
with a Linux kernel mount or characterize physical drive performance.

### Buffered writes

Two more hosted runs on the same runner image each verified four pairs with
both writable modes. Rates below are medians in MiB/s. The second run also
used overlapped reads for read-only images and single-pass EA enumeration.
The jobs did not share a VM; compare modes within each row, not between jobs.

| Revision | Batch, immediate | Batch, buffered | Sync, immediate | Sync, buffered |
| --- | ---: | ---: | ---: | ---: |
| [`31342c2`](https://github.com/GodTamIt/btrfs-driver/actions/runs/49677472316) | 1.13 | 2.02 | 2.45 | 2.45 |
| [`594e446`](https://github.com/GodTamIt/btrfs-driver/actions/runs/49678990272) | 1.04 | 2.12 | 2.27 | 2.35 |

Buffering increased the batch rate in all eight pairs. Per-block flushes
showed no consistent gain. The single-client benchmark does not establish a
throughput gain from overlapped I/O on concurrent reads.

## Timed work

One client uses ordinary Windows file handles. `BENCH` rows report elapsed
monotonic seconds, application bytes and MiB/s or operations/s. File transfers
use 128 KiB blocks. Timings exclude setup, mount, unmount, rewind, buffer
preparation, data comparisons and listing validation. Only `open-close` and
`enumerate` include opening and closing handles.

| Operation | Timed work per arm |
| --- | --- |
| `read-first` | Read 24 MiB once. |
| `read-repeat` | Sum eight rereads on the same handle. |
| `read-reopen` | Sum four rereads, closing and reopening before each pass. |
| `stat-handle` | Query file metadata and check the length 1,024 times. |
| `open-close` | Open and close all 64 EA-bearing files eight times. |
| `enumerate` | Collect the names in that directory 32 times. |
| `overwrite-batch` | Overwrite 4 MiB, then call `sync_all` once. |
| `overwrite-sync` | Overwrite a different 4 MiB file with `sync_all` after every block. |

The benchmark does not purge the NTFS cache of the backing image or the
hardware cache. Copying the seed can warm both. `read-first` is the first
client pass, not cold storage. The driver's verified block cache remains
active in every mode. A timing difference alone does not identify a cache
hit or a WinFsp callback count. A single application transfer can span several
requests. The `writable` arm requests immediate publication. The `buffered`
arm uses driver-only buffering and `writeback` measures the default. A
successful buffered write alone does not establish durability.
