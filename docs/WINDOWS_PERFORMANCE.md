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
& target/release/examples/winfsp-bench.exe target/release/btrfs-winfsp.exe --trials 4 | Tee-Object bench.log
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
mount and byte-for-byte copy of that seed. One trial runs these arms:

| Mode | Adapter path and EA size caches | WinFsp file and directory info timeouts | Regular file cache |
| --- | --- | --- | --- |
| `off` | Off | Zero | Disabled on open |
| `lookups` | On | Zero | Disabled on open |
| `full` | On | `u32::MAX` | Allowed |
| `writable` | Off | Zero | Disabled on open and create |

Even trials reverse the three read-only arms. Compare `lookups` with `off`
to measure the adapter changes, and `full` with `lookups` to measure the host
cache policy. Pair rows by trial and operation. Report the number of verified
pairs and median rates or paired ratios. `writable` runs last and has no
cached write counterpart.

Each arm checks every read pass, handle length and directory listing, then
queries the Windows EA size of one listed file. The read-only arms check
write denial and compare the entire image with the seed
after unmount. The writable arm compares the original and replacement bytes
through a separate handle opened before the first write. After clean unmount
the Rust reader opens the image and verifies both overwritten files and the
read file. These checks do not simulate power loss. If the client retains a
scratch directory on failure, confirm the server has exited and the mount has
detached before deleting it.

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
requests; the writable server commits each mutation before replying even
when the client requests only one final flush.
