# WinFsp performance

Windows writeback helps most when an application reuses file data or writes
many blocks between flushes. It makes little difference to the time needed
to create 32 small files or replace eight documents. On the measured VM,
waiting for storage accounts for 97% of the server time for individually
synced overwrites.

## Application workload

[Windows Server 2025, WinFsp 2.1.25156, release build `6a3ea87`](https://github.com/GodTamIt/btrfs-driver/actions/runs/49837215408).
Each column gives the median **elapsed milliseconds** for the whole operation
over two runs in opposite order. The [shared client](PERFORMANCE.md#application-workload)
checks the files through the mount and after detaching the image. These short,
cached runs describe one hosted VM, not a physical drive.

| Operation | Default | `--sync` |
| --- | ---: | ---: |
| Write 4 MiB and sync | 90 | 650 |
| Read back 4 MiB | 1.8 | 10.1 |
| Copy 4 MiB and sync the destination | 95 | 641 |
| Read 256 scattered pages | 1.5 | 41.4 |
| Update 32 pages with four syncs | 295 | 716 |
| Create 32 small files | 1,213 | 1,233 |
| Scan 32 directory entries | 0.8 | 0.9 |
| Read 32 small files | 7.6 | 18.9 |
| Save eight documents by replacing the originals | 476 | 487 |
| Rename eight files | 198 | 183 |
| Delete eight files | 170 | 182 |

## Default Windows writeback

The [WinFsp client](../crates/btrfs-winfsp/examples/winfsp-bench) isolates
reads, overwrites and metadata calls. These are median **rates** over six
trials in the same run. `--buffered` batches writes in the driver without
using the Windows file cache. `--sync` publishes each write before replying.
The default uses the Cache Manager for eligible handles.

| Operation | Unit | Default | `--buffered` | `--sync` |
| --- | --- | ---: | ---: | ---: |
| First read | MiB/s | 356 | 413 | 420 |
| Repeated reads | MiB/s | 3,960 | 421 | 428 |
| Reads after reopen | MiB/s | 4,075 | 428 | 428 |
| Handle metadata | calls/s | 24,683 | 12,912 | 12,496 |
| Open and close | pairs/s | 5,105 | 3,186 | 3,157 |
| Directory enumeration | scans/s | 1,325 | 1,127 | 1,154 |
| Overwrite 4 MiB, one final sync | MiB/s | 46.34 | 46.78 | 4.06 |
| Overwrite 4 MiB, sync every 128 KiB | MiB/s | 3.95 | 3.92 | 4.14 |

In every default trial, the batched overwrite published a single 4 MiB
generation. For the 192 individually synced writes, median server times
were 0.28 ms for planning, 29.35 ms for publication and 0.30 ms for handoff.
The 97% figure divides total barrier time by the sum of all three phases
across those writes. It excludes client, cache and dispatch time.

## Run on Windows

Install the [build prerequisites](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64),
use a trusted [fixture set](VALIDATION.md#1-get-the-fixture-set) and put
`TEMP` on local NTFS with at least 512 MiB free. From Developer PowerShell:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
cargo build --locked --release -p btrfs-winfsp --bin btrfs-winfsp --example winfsp-bench
if ($LASTEXITCODE) { throw 'Build failed' }
& target/release/examples/winfsp-bench.exe target/release/btrfs-winfsp.exe --trials 8 2>&1 | Tee-Object bench.log
if ($LASTEXITCODE) { throw 'Benchmark failed' }
cargo test --locked --release -p btrfs-winfsp --test workload -- --ignored --nocapture
```

Alternatively, dispatch [WinFsp benchmark](../.github/workflows/winfsp-bench.yml)
and download `winfsp-bench`. Require both `VERIFIED winfsp-bench` and
`VERIFIED winfsp-workload`. Check `VERIFIED winfsp-direct-workload` for
noncached backing images. After a failure, confirm the server has exited
and the directory mount has detached before removing any retained copies.

## Interpret the log

Each trial starts seven servers in turn, each with a new, synchronized copy of
the same 256 MiB image. Read-only modes are `off` (no caching), `lookups`
(adapter path and EA sizes) and `full` (also host caching). Writable modes
are `writable` (`--sync`), `buffered`, `writeback` (default) and `direct`
(default plus `--direct-image`). Each arm
checks reads, handle lengths, names and EA size. Read-only arms must leave
the image unchanged. Writable arms verify overwrites through another handle
and reopen the image with the Rust reader after unmount.

Use a multiple of eight trials to balance read-only order, writable rotation
and overwrite order. Pair `BENCH` records by trial and operation. `arm_order`
identifies the server's position and `target_order` identifies which overwrite
ran first. Application syncs and server barriers are different counts.

`BTRFS_TRACE_PUBLICATION=1` enables one `BTRFS_TIMING` line per successful
publication. `staged_bytes` excludes holes and reservations. `writes` and
`written_bytes` include metadata, replicas and superblocks. `barriers_us`
lists flush times **included in** `publication_us`. The server reports its
entire lifetime; proximity to a `BENCH` line does not associate a publication
with that operation.
