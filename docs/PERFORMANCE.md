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

These are median MiB/s over three verified pairs per policy, from release
build `f60a81c` on Linux `7.3.6-xanmod1`. Each kernel column is the control
for the FUSE column immediately to its right.

| Operation | Kernel | Default | Kernel | `--buffered` | Kernel | `--sync` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| First read | 692 | 1,196 | 699 | 997 | 683 | 1,021 |
| Repeat read | 13,994 | 12,934 | 13,121 | 1,258 | 13,279 | 1,245 |
| Batch overwrite | 177 | 306 | 180 | 403 | 179 | 30 |
| Synced overwrite | 67 | 33 | 68 | 40 | 71 | 32 |

- The default serves repeated reads from the kernel page cache.
- With a sync after every block, all three FUSE policies reach about half the
  rate of the kernel driver. It writes a small log for each sync, while every
  sync here is a complete commit. That also writes the tree nodes above each
  changed leaf, so syncs take longer as the filesystem gains files.

These are the other operations from the same runs with the default policy.

| Operation | Unit | Kernel | Default |
| --- | --- | ---: | ---: |
| `stream-read` | MiB/s | 711 | 1,070 |
| `parallel-read` | MiB/s | 942 | 1,538 |
| `stream-write` | MiB/s | 837 | 226 |
| `random-read` | pages/s | 7,375 | 5,884 |
| `random-write` | pages/s | 16,344 | 34,193 |
| `create` | files/s | 11,212 | 10,488 |
| `create-sync` | files/s | 654 | 278 |
| `rename` | files/s | 60,895 | 10,054 |
| `unlink` | files/s | 58,122 | 36,582 |
| `list-cold` | files/s | 115,566 | 58,485 |
| `list-warm` | files/s | 2,029,804 | 1,142,281 |
| `stat-warm` | calls/s | 1,995,661 | 1,733,935 |
| `read-files-cold` | files/s | 6,566 | 15,347 |
| `read-files-warm` | files/s | 345,427 | 31,166 |

The default holds each dirty page both in the kernel's cache and in the server,
and this guest has little memory. With `--buffered`, `stream-write` reaches
481 MiB/s.

With writeback, the kernel can reuse names and attributes for a second. Renames
and opening warm files always go to the server.

Under either buffering policy, check `fsync` for delayed errors.

After each run, the guest checks that the log is empty, runs
`btrfs check --readonly --check-data-csum` and compares the three files on a
read-only Linux remount. Require `VERIFIED` in each log.
