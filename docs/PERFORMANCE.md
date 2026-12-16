# Mount performance

Choose a benchmark by the question you want to answer:

- How long do copies, page updates and document saves take? Run the same
  [application workload](#application-workload) on WinFsp or FSKit.
- How much time does Windows spend waiting for storage? The [WinFsp
  benchmark](WINDOWS_PERFORMANCE.md) records individual flushes.
- How does FUSE compare with the Linux kernel on the same machine? Use the
  [paired KVM test](#linux-mounts).

## Application workload

Use a trusted [fixture set](VALIDATION.md#1-get-the-fixture-set). Each trial
uses two fresh copies of `populated.img`, one with the adapter's default
write policy and one that publishes each write before replying. The order
reverses on even trials. `BTRFS_BENCH_TRIALS` accepts 1–20 and defaults to 2.

On Windows, install [WinFsp](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64)
and use local NTFS storage for `TEMP`:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
$env:BTRFS_BENCH_TRIALS = '6'
cargo test --locked --release -p btrfs-winfsp --test workload -- --ignored --nocapture
```

On macOS, [install and enable the signed extension](../crates/btrfs-fskit/README.md)
first. The unsigned build and callback tests do not measure a mounted filesystem.

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
export BTRFS_BENCH_TRIALS=6
cargo test --locked --release -p btrfs-fskit --test workload -- --ignored --nocapture
```

The [client](../crates/btrfs-conformance/src/workload.rs) uses ordinary file handles.
It syncs the image copy before mounting and leaves host caches enabled.

| Operation | Work per mount |
| --- | --- |
| Stream and copy | Write 4 MiB in 128 KiB blocks, sync, read back and copy to another file. Sync the copy. |
| Page I/O | Read 256 scattered 4 KiB pages and update 32 pages, syncing every eight writes. |
| Small files | Create 32 files, scan their directory and read each file. |
| Save, move and delete | Replace eight files with synced drafts, move eight and delete eight. |

`seconds` includes open, transfers, explicit syncs and close. `sync_seconds`
is part of that total. `bytes` counts a copy once. Setup, mount, unmount and
verification are outside the timer. Use `ops/s` for names and small files,
not MiB/s. Compare policies within each trial before comparing machines.

Use results only if the run ends with `VERIFIED winfsp-workload` or
`VERIFIED fskit-workload`. The client checks names, metadata and bytes through
the mount and again through the Rust reader after unmount. A clean unmount
test does not establish power-loss durability.

## FSKit callbacks

Without a signed extension, use the [callback tests](../crates/btrfs-fskit/README.md#mount-test)
to measure how many transfers reach the resource. For example, the
[Apple silicon check](https://github.com/GodTamIt/btrfs-driver/actions/runs/49857420968/job/153635450208)
writes 512 KiB, syncs, then reads the same bytes four times in 4 KiB pages.
Both policies issue one direct data write. The synchronous session makes
512 direct reads; the buffered session makes five. The test verifies each
page and uses a file in place of `FSBlockDeviceResource`. These counts do
not measure Finder latency or physical disk throughput.

## Linux mounts

Use an unprivileged account on x86_64 NixOS with [guest prerequisites](ARRAY_FIXTURES.md),
KVM, FUSE, `fusermount3` and scratch storage that supports direct I/O.

```sh
scratch=$(mktemp -d /tmp/btrfs-bench.XXXX)
for policy in bench bench-buffered bench-sync; do
    nix develop path:./nix -c just bench-mount "$scratch/$policy" "$policy" || break
done
grep -hE '^(BENCH|VERIFIED)' "$scratch"/*/*.log
```

Each guest has two vCPUs, 768 MiB RAM and two 256 MiB sparse virtio disks.
Linux formats both with SINGLE data and DUP metadata. The kernel runs first
with `nodiscard,noatime`, then release FUSE on the second disk. The guest
drops page and inode caches before mounting each disk. QEMU uses `cache=none`;
this does not flush the storage device's cache.

The [client](../crates/btrfs-conformance/examples/mount-bench.rs) times
128 KiB transfers and requested `fsync` calls, excluding opens, seeks, closes
and comparisons. `read-first` reads 24 MiB. `read-repeat` rereads it eight
times. Each overwrite replaces 4 MiB with one final sync (`batch`) or one
sync per block (`sync`). A single application write can span multiple FUSE
requests. Use `bench-writeback` to require kernel writeback rather than
allow the default to fall back to driver buffering.

### Results

Median MiB/s over four verified pairs per policy, release build `0ddd6cb`
on Linux `7.3.6-xanmod1`. Policy order varied between rounds. Other test
VMs ran on the same host. Each kernel column is the control for the FUSE
column immediately to its right. After each run the guest checks the log
is empty, runs `btrfs check --readonly --check-data-csum` and compares the
three files on a read-only Linux remount. Require `VERIFIED` in each log.

| Operation | Kernel | Default | Kernel | `--buffered` | Kernel | `--sync` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First read | 688 | 1,258 | 692 | 1,051 | 609 | 1,020 |
| Repeat read | 13,849 | 12,163 | 14,337 | 1,235 | 14,402 | 1,243 |
| Batch overwrite | 291 | 242 | 275 | 268 | 253 | 53 |
| Synced overwrite | 82 | 57 | 82 | 54 | 81 | 55 |

The default serves repeated reads from the kernel page cache. Driver-only
buffering was faster for batched overwrites (249–291 MiB/s versus 225–243
MiB/s). With a sync after every block, all three FUSE policies delivered
50–62 MiB/s. Check `fsync` for delayed errors under either buffering policy.
