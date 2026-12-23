# Mount performance

This page explains how to benchmark mounted filesystems on each platform and
how to read the results. Choose a benchmark by the question you want to
answer:

| Question | Benchmark |
| --- | --- |
| How long do copies, page updates and document saves take? | The same [application workload](#application-workload) on WinFsp or FSKit. |
| How much time does Windows spend waiting for storage? | The [WinFsp benchmark](WINDOWS_PERFORMANCE.md), which records individual flushes. |
| How many transfers reach the FSKit resource? | The [FSKit callback tests](#count-fskit-transfers), without a signed extension. |
| How does FUSE compare with the Linux kernel on the same machine? | The [paired KVM test](#compare-fuse-with-the-linux-kernel). |

## Application workload

The application workload runs the same file operations through each mount,
once per write policy. Start from a trusted
[fixture set](VALIDATION.md#1-get-the-fixture-set).

### Run on Windows

Install [WinFsp](../crates/btrfs-winfsp/README.md#build-and-run-on-windows-x64)
and use local NTFS storage for `TEMP`:

```powershell
$env:BTRFS_FIXTURES = (Resolve-Path target/fixtures).Path
$env:BTRFS_BENCH_TRIALS = '6'
cargo test --locked --release -p btrfs-winfsp --test workload -- --ignored --nocapture
```

### Run on macOS

[Install and enable the signed extension](../crates/btrfs-fskit/README.md)
first, because the unsigned build and callback tests don't measure a mounted
filesystem.

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
export BTRFS_BENCH_TRIALS=6
cargo test --locked --release -p btrfs-fskit --test workload -- --ignored --nocapture
```

### What each trial does

Each trial first runs the work in an ordinary directory, which shows what the
host's own filesystem (NTFS or APFS) achieves on the same storage. Compare the
mounts with this `mode=native` arm.

The trial then uses two fresh copies of `populated.img`. One mounts with the
adapter's default write policy, and the other publishes each change before
replying. The order reverses on even trials. `BTRFS_BENCH_TRIALS` accepts
1–20 and defaults to 2.

The [client](../crates/btrfs-conformance/src/workload.rs) uses ordinary file
handles. It syncs the image copy before mounting and leaves host caches
enabled.

| Operation | Work per mount |
| --- | --- |
| Stream and copy | Write 4 MiB in 128 KiB blocks, sync, read back and copy to another file. Sync the copy. |
| Page I/O | Read 256 scattered 4 KiB pages and update 32 pages, syncing every eight writes. |
| Small files | Create 32 files, scan their directory and read each file. |
| Save, move and delete | Replace eight files with synced drafts, move eight and delete eight. |

### Read the results

Use results only if the run ends with `VERIFIED winfsp-workload` or
`VERIFIED fskit-workload`. The client checks names, metadata and bytes
through the mount, and again through the Rust reader after unmount.

- **`mode`** is `native`, `default` or `sync`.
- **`seconds`** includes open, transfers, explicit syncs and close.
- **`sync_seconds`** is part of that total.
- **`bytes`** counts a copy once.
- Setup, mount, unmount and verification are outside the timer.

Use `ops/s` for names and small files, not MiB/s. Compare policies within
each trial before you compare machines. Keep in mind that a clean unmount test
doesn't establish power-loss durability.

## Count FSKit transfers

Without a signed extension, use the [callback tests](../crates/btrfs-fskit/README.md#mount-test)
to measure how many transfers reach the resource. These counts don't measure
Finder latency or physical disk throughput.

For example, the [Apple silicon check](https://github.com/GodTamIt/btrfs-driver/actions/runs/49857420968/job/153635450208)
writes 512 KiB, syncs, then reads the same bytes four times in 4 KiB pages:

| Session | Direct data writes | Direct reads |
| --- | ---: | ---: |
| Synchronous | 1 | 512 |
| Buffered | 1 | 5 |

The test verifies each page and uses a file in place of
`FSBlockDeviceResource`.

## Compare FUSE with the Linux kernel

The paired test runs the Linux kernel and then FUSE on two disks inside the
same KVM guest. You need an unprivileged account on x86_64
NixOS with the [guest prerequisites](ARRAY_FIXTURES.md), KVM, FUSE,
`fusermount3` and scratch storage that supports direct I/O.

```sh
scratch=$(mktemp -d /tmp/btrfs-bench.XXXX)
for policy in bench bench-buffered bench-sync; do
    nix develop path:./nix -c just bench-mount "$scratch/$policy" "$policy" || break
done
grep -hE '^(BENCH|VERIFIED)' "$scratch"/*/*.log
```

Use `bench-writeback` to require kernel writeback rather than allow the
default to fall back to driver buffering.

### Guest setup

Each guest has two vCPUs, 768 MiB RAM and two 2 GiB sparse virtio disks.
Linux formats both with SINGLE data and DUP metadata, and adds 20,000 files that
the timed work never touches.

1. The kernel runs first, with `nodiscard,noatime`.
2. Then the release FUSE build runs on the second disk.

The guest drops page and inode caches before mounting each disk. QEMU uses
`cache=none`, but this doesn't flush the storage device's cache.

### What the client measures

The [client](../crates/btrfs-conformance/examples/mount-bench/linux.rs) times
128 KiB transfers and requested `fsync` calls. Opens, seeks, closes and
comparisons are excluded.

- **`read-first`** reads 24 MiB.
- **`read-repeat`** rereads it eight times.
- **Overwrites** each replace 4 MiB, with one final sync (`batch`) or one sync
  per block (`sync`).

It then times whole operations, including opens and closes, on 2,000 files of
4 KiB and one of 128 MiB:

- **`create`**, **`rename`** and **`unlink`** cover all 2,000 files and end with
  one `syncfs`. **`create-sync`** syncs each of 64 files instead.
- **`list`**, **`stat`** and **`read-files`** run with cold or warm kernel
  caches.
- **`stream`**, **`parallel-read`** (four threads) and **`random`** use the
  large file, in blocks of 128 KiB or scattered pages of 4 KiB.

A single application write can span multiple FUSE requests.

### Results

These are median MiB/s over four verified pairs per policy, from release
build `0ddd6cb` on Linux `7.3.6-xanmod1`. Policy order varied between rounds,
and other test VMs ran on the same host. Each kernel column is the control
for the FUSE column immediately to its right.

| Operation | Kernel | Default | Kernel | `--buffered` | Kernel | `--sync` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First read | 688 | 1,258 | 692 | 1,051 | 609 | 1,020 |
| Repeat read | 13,849 | 12,163 | 14,337 | 1,235 | 14,402 | 1,243 |
| Batch overwrite | 291 | 242 | 275 | 268 | 253 | 53 |
| Synced overwrite | 82 | 57 | 82 | 54 | 81 | 55 |

- The default serves repeated reads from the kernel page cache.
- Driver-only buffering was faster for batched overwrites (249–291 MiB/s
  versus 225–243 MiB/s).
- With a sync after every block, all three FUSE policies delivered
  50–62 MiB/s.

These are from one verified pair with the default policy, on the same host and
kernel. Use them for the shape of the gap, not for exact ratios.

| Operation | Unit | Kernel | Default |
| --- | --- | ---: | ---: |
| `stream-read` | MiB/s | 714 | 1,157 |
| `parallel-read` | MiB/s | 962 | 1,402 |
| `stream-write` | MiB/s | 786 | 233 |
| `random-read` | pages/s | 7,364 | 5,920 |
| `random-write` | pages/s | 17,195 | 5,062 |
| `create` | files/s | 12,572 | 4,103 |
| `create-sync` | files/s | 733 | 333 |
| `rename` | files/s | 60,079 | 3,828 |
| `unlink` | files/s | 61,453 | 37,162 |
| `list-cold` | files/s | 103,877 | 56,900 |
| `list-warm` | files/s | 2,191,277 | 1,138,983 |
| `stat-warm` | calls/s | 1,854,559 | 1,770,624 |
| `read-files-cold` | files/s | 6,707 | 15,593 |
| `read-files-warm` | files/s | 374,177 | 30,394 |

With writeback, the kernel can reuse names and attributes for a second. Renames
and opening warm files always go to the server.

Under either buffering policy, check `fsync` for delayed errors.

After each run, the guest checks that the log is empty, runs
`btrfs check --readonly --check-data-csum` and compares the three files on a
read-only Linux remount. Require `VERIFIED` in each log.
