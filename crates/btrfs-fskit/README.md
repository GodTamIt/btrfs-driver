# Btrfs for FSKit (macOS)

The `Btrfs` app embeds a `FSUnaryFileSystem` extension named `btrfs`. It uses
one `FSBlockDeviceResource` supplied by FSKit: a leaf partition or a whole
unpartitioned device. It never reopens a device by path.

**Mounts are read-only by default**, even on writable media. [Opt in](#writable-mounts)
only for a disposable, exclusively dedicated device. The extension does not
format or repair volumes, assemble arrays or replay the log.

## Build and enable

Use **macOS 26.4 or newer and Xcode 26.4 or newer** with its macOS SDK, a native Rust
toolchain and an Apple development team that can provision the
[FSKit module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule).
26.4 is the minimum for [requesting a read-only mount](https://developer.apple.com/documentation/fskit/fsvolume/commonoperations/requestedmountoptions).
Read-only mounts also reject mutating callbacks with `EROFS`.

Sign in under Xcode → Settings → Accounts. In a normal Terminal with full
Xcode selected (`xcode-select -p`), replace both example values with your team
ID and a unique reverse-DNS ID. From the workspace root:

```sh
just sign-fskit YOURTEAMID org.example.myBtrfs
open target/fskit/Build/Products/Debug/Btrfs.app
```

This asks Xcode to provision and sign the app and extension locally and checks
the nested signatures. Xcode appends `.Extension` to the second target's ID.
Keep the built app in place while the extension is enabled. Rebuild it whenever
the Rust code changes.

Without `just`, build the Rust static library and then the Xcode targets:

```sh
cargo build --release -p btrfs-fskit --target-dir target
cargo test -p btrfs-fskit
```

```sh
xcodebuild -project crates/btrfs-fskit/Btrfs.xcodeproj -scheme Btrfs \
  -configuration Debug -destination 'platform=macOS' -derivedDataPath "$PWD/target/fskit" \
  DEVELOPMENT_TEAM=YOURTEAMID BTRFS_BUNDLE_ID=org.example.myBtrfs \
  -allowProvisioningUpdates build
open target/fskit/Build/Products/Debug/Btrfs.app
```

To check compilation and linking without a team, replace the last two lines
of the `xcodebuild` command with `CODE_SIGNING_ALLOWED=NO build` and skip `open`.

Alternatively open `Btrfs.xcodeproj`, set the project's `BTRFS_BUNDLE_ID`,
select the team for both targets, and run the **Btrfs** app scheme on My Mac.
Enable **Btrfs** under System Settings → General → Login Items &
Extensions → File System Extensions. The container app can exit after
registration. If registration fails, check the extension's signing profile
and entitlement separately from those of the app.

## Selecting a view

The extension accepts one resource. `-D` (`degraded`) permits read-only
inspection of one surviving member if it alone covers every chunk, for
example one side of a two-device RAID1. The extension warns if any members
are absent. They may contain a newer generation. `-D` conflicts with `-W`.
This is not a multi-resource array mount.

With no selection the extension mounts the filesystem's default subvolume.
To select a tree by its positive decimal ID, use `subvolid=N`, numeric
`subvol=N` or the FSKit short option `-S=N`. The top-level ID is 5. For
example, to read the top-level tree of a private test image:

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-S=5' "$disk" "$mp"
```

The selection applies to read-only and writable mounts. A path, an unknown
tree, a conflicting selection at another stage or a writable request for a
read-only tree fails rather than falling back to the default.

A pending tree log normally prevents a mount. To inspect only the committed
generation, use `nologreplay` (`-L`) on a read-only mount. **Recent changes,
including fsynced data, may be missing.** The extension logs a warning when
it omits a pending log. It neither replays nor clears the log. A probe may
identify such a volume without granting permission to mount it.

`FSActivateOptionSyntax` declares the short forms for `mount(8)`. Use those
forms if the system won't forward a longer option to FSKit.

## Writable mounts

Use `-W` only when **no other reader or writer** can access the resource
until unmount and unload finish. FSKit supplies the device; the extension
cannot inspect the underlying file descriptor or independently test exclusive
access. Do not share the device with a VM, another mount or a raw device tool.
Keep a separate backup. Prefer a private disk image for all tests.

For an already identified, unmounted, disposable device and a private mount
point, use:

```sh
mount -t btrfs -o 'nosuid,nodev,noexec,-W' "$disk" "$mp"
```

`rw` alone never opts in. `-W` conflicts with an explicit read-only request
(including FSKit's load-time `--rdonly`), `nologreplay`, `act-as`, `mapped`
and unrecognized options. The extension never changes the resource's
`isWritable` setting. A read-only resource, incompatible geometry, failed
synchronous buffer flush or
unsupported [transaction layout](../../docs/TRANSACTIONS.md#eligibility-and-limits)
prevents a writable mount. Physical and logical block sizes must divide 4096.

**Treat anyone who can reach a writable mount as able to modify eligible
files and their ownership.** The extension passes numeric UIDs, GIDs and
permission bits to macOS, excluding set-ID bits. macOS can restrict operations
based on these attributes. The driver does not infer a Linux user identity or
enforce Linux access rules on a writable mount.

Overwrite, extend or truncate existing regular files. A single
[attribute request](https://developer.apple.com/documentation/fskit/fsvolume/operations/setattributes(_:on:replyhandler:))
can change mode (permission and sticky bits), UID, GID, access, modification,
birth and change times and file size together. Explicit modification and
change times win over a simultaneous resize. A mode change also updates the
permission classes of an existing Linux access ACL. The extension reports
only applied fields in
[`consumedAttributes`](https://developer.apple.com/documentation/fskit/fsitem/setattributesrequest/consumedattributes).
It skips flags, backup and added times, symlink modes and sizes on directories
and symlinks. A birth time of exactly zero is also skipped: Btrfs uses that
value for an absent timestamp. Invalid values such as set-ID bits on regular
files still fail before publication.

Files and directories support binary `user.*` attributes and selected
[macOS attribute names](#macos-attribute-names). Create files and
directories with an explicit numeric UID, GID and nine permission
bits. The extension uses FSKit's supplied mode without applying another umask.
The shared writer applies the parent's Linux default ACL, which can further
restrict the mode. New directories inherit that template too. Symbolic links
require a UID and GID, use mode `0777` and store the raw target without
resolution. A conflicting mode or missing owner rejects the request. A
nonzero initial file size creates a sparse file. The extension commits
initial access, modification, change and nonzero birth times with the name
and inherited ACL. It leaves unsupported flags unconsumed and never
substitutes its own credentials.

[Preallocation](https://developer.apple.com/documentation/fskit/fsvolume/preallocateoperations)
uses `F_PREALLOCATE` from physical EOF without changing visible file length.
The adapter reserves complete sectors, all or nothing. It releases unused
sectors beyond EOF on final close unless `F_ALLOCATEPERSIST` was requested.
It rejects contiguous placement, a trailing sparse gap, a persistent request
after a temporary one on the same open item, and preallocation on parity data.
An interrupted session can leave unused reservations allocated. This operation
does not expose disk mappings to the kernel.

Create hard links to regular files. Unlink individual names, remove empty
directories or rename across directories. A plain rename can atomically
replace a compatible item only if it matches FSKit's earlier lookup. Open
directories still return `EBUSY` on removal or replacement. An unlinked or
replaced regular file remains accessible until FSKit
[closes it with no retained modes](https://developer.apple.com/documentation/fskit/fsvolume/opencloseoperations/closeitem(_:modes:replyhandler:)).
This includes access retained for memory mappings. FSKit rejects `RENAME_SWAP`
and `RENAME_EXCL` before calling the macOS 26.4
[plain rename callback](https://developer.apple.com/documentation/fskit/fsvolume/operations/renameitem(_:indirectory:named:to:indirectory:overitem:replyhandler:)).
[Flagged renames](https://developer.apple.com/documentation/fskit/fsvolume/handler/supportedrenameflags)
require the macOS 27.3 `FSVolume.Handler` interface, which the extension does
not implement.

`-W` buffers ordinary file writes by default. Use `-W,-Y` to require
publication before each write reply. `-B` (`--buffered`) selects the
default explicitly and conflicts with `-Y`. Buffered writes can return
before publication. Reads and attributes
see staged data and length; data timestamps are finalized at publication.
A conflicting mutation, a synchronous inode or the staging limit can force
earlier publication. `-T=N` sets the file staging budget in MiB (1–64,
default 8). Buffered mounts also enable [kernel buffer-cache writeback and
bounded direct read-ahead](#caching-and-writeback).

**Check the result of synchronization before unmounting.** A crash can lose
unsynchronized writes. Space, quota and I/O errors can surface at sync or
final file close instead of at write. The extension also drains active calls
and synchronizes at unmount. The FSKit `unmount` reply has no error parameter;
a failed final sync is logged and reported on deactivation and unload. On an
I/O error, stop writing and inspect a copy read-only before retrying. The
FSKit buffer-cache flush is not a guarantee against power loss or a device
that fails to persist acknowledged writes.

## Read permissions

**The default is permissive.** Anyone who can reach the mount can read the
image regardless of Linux ownership, mode or POSIX ACLs. Use a mount point
inside a private directory and restrict access to the image itself. The
extension never maps macOS administrators to Linux root.

To enforce Linux permissions for one declared identity, replace the `mount`
command in the [manual test](#manual-mount-for-troubleshooting) with:

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=1000;gid=1000;groups=10:20' "$disk" "$mp"
```

Every caller shares that Linux UID, primary GID and optional supplementary
GIDs. Quote the argument: `mount(8)` separates options with commas, so `-P`
uses semicolons between fields and colons between supplementary GIDs. To
select the default explicitly, use `-P=permissive` instead. Linux mode and
access ACL checks in `act-as` apply to reads, extended attributes, directory
enumeration and search. Denied requests return `EACCES`.

`FSActivateOptionSyntax` declares `P:` as a short option with a required
argument. `mount(8)` passes `-P=value` as `-P` and its argument in
[`taskOptions`](https://developer.apple.com/documentation/fskit/fstaskoptions/taskoptions).
The extension combines options from load, activation and mount and fixes the
policy before accepting requests. Duplicate, malformed or conflicting policies fail.
Unmount and unload the resource before changing the policy.

`-P=mapped` fails with `ENOTSUP`. The macOS 26.4 FSKit callbacks, including
[`checkAccess`](https://developer.apple.com/documentation/fskit/fsvolume/accesscheckoperations/checkaccess(to:requestedaccess:replyhandler:)),
do not identify the requesting user. The extension process and the user
mounting the volume are not substitutes. [FSContext](https://developer.apple.com/documentation/fskit/fscontext)
requires macOS 27 and is not part of the protocols used here.

On read-only mounts, FSKit receives synthetic attributes: mode `0444` for
files and `0555` for directories and symbolic links, with the macOS `noowners`
IDs (99:99). These attributes do not predict access in `act-as` mode. The C
metadata interface retains the original Unix UID, GID and mode. The extension
neither publishes Linux ACL xattrs nor translates them into macOS ACLs.

## Mount test

Run the option parser tests without signing or a device:

```sh
mkdir -p target
swiftc crates/btrfs-fskit/Extension/MountRequest.swift crates/btrfs-fskit/tests/MountOptions.swift \
  -o target/fskit-options
target/fskit-options
```

[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. From the workspace root:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
# Callback tests on private copies: data, attributes, namespace, cookies and reopen.
# No disk attachment.
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
# Supply one regular image from a disposable two-device RAID1 array.
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img cargo test -p btrfs-fskit --lib degraded_single_resource -- --ignored
# Requires the signed, enabled extension above. Read-only attachments only.
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
# Separate opt-in: allow writes to a fresh private copy of populated.img.
cargo test --locked -p btrfs-fskit --test write -- --ignored --nocapture
```

For the optional pending-log callback check, also set `BTRFS_FSKIT_LOGGED`
to a disposable regular image with a pending tree log and a readable committed
generation. The check opens this image read-only, never as a mounted device.

Use a trusted fixture set and an ordinary account with permission to mount and
unmount its own disk images. Never run Cargo as root or supply a disk or an
existing mount. The harness checks the copy against `SHA256SUMS` and the Rust
reader. It matches the canonical image path to the whole device in `hdiutil`,
checks virtual media, capacity and access with `diskutil`, then verifies the
mount point and flags before testing files.

The read-only suite checks both smoke images, rejected writes and unchanged
image hashes. Set `BTRFS_COMPAT` to the absolute path of the [compatibility
matrix](../../docs/READ_COMPATIBILITY.md) to check the default subvolume of
`sha256-zstd.img` too.

The synchronous test uses `-W,-Y` and `noowners` inside a private directory so the
Linux fixture owner's UID need not match the Mac account.
It runs the [same checks as FUSE and WinFsp](../btrfs-conformance/src/write.rs):
overwrite across a sector boundary, truncate, zero extension, append, visibility
through an open reader, synchronization, rename over another file and removal.
It unmounts and detaches, reattaches read-only to check the result, then
reopens the detached image with the Rust reader and checks the original hash.
It also copies an inert text file with a quarantine attribute using `/bin/cp`
and checks the attribute through macOS and the detached Rust reader. This is
not a Finder test. If a run fails or is interrupted, inspect `hdiutil info`
and `mount` before removing any retained directory. Never detach by a
remembered device number.

`buffered_shared_mapping_copy_and_flush` uses `-W` on another private
copy. It requires `/usr/bin/python3` and `/bin/cp`. It checks writes through
a shared writable mapping and a hard link in both directions, copies the
file while mapped, calls `msync` and `fsync`, then verifies the names and
contents on a read-only remount and through the detached Rust reader.
This tests visibility and persistence, not which pages the kernel cached.

`mounted_throughput` in the same test binary measures a 4 MiB overwrite
with a final sync, another with sync after each 128 KiB request, and eight
warm rereads. It checks data after both writes and after read-only reattachment.
Use only `BENCH` rows followed by `VERIFIED fskit-bench`. The harness does not
purge host caches or measure raw disk throughput. No signed measurement is
available from the ordinary hosted build.

### Manual signed workflow

[Signed FSKit mounts](../../.github/workflows/fskit-signed.yml) runs only by
manual dispatch on protected `main`. The ordinary hosted workflow does not
use a signing account or run these mounts. Before connecting a runner:

1. Restrict the `btrfs-fskit` runner group to this repository and **only**
   `GodTamIt/btrfs-driver/.github/workflows/fskit-signed.yml@refs/heads/main`.
   Do not register the Mac as a general repository runner or let pull requests
   use it. A workflow's own branch check cannot constrain a different workflow.
   If the group cannot enforce this restriction, run the tests locally instead.
2. Protect `main`. Restrict the `fskit-signed` environment to `main` and require
   a trusted reviewer. Set its `FSKIT_TEAM_ID` and `FSKIT_BUNDLE_ID` variables
   to the values used in [Build and enable](#build-and-enable).
3. Use a dedicated Mac logged into the provisioned GUI account. Install the
   native Rust toolchain, select Xcode, provision both targets and enable the
   extension once. Leave the signing identity and profiles on the Mac. Ensure
   the runner can sign and mount without a prompt. Quit the setup app and
   remove conflicting registrations before testing another build.

Select **Signed FSKit mounts → Run workflow → main**. Review the dispatched
commit before approving access. The Linux job supplies both smoke images and
`sha256-zstd.img` from that commit. The Mac checks out the same SHA, builds
into a run-specific path, verifies the signatures and entitlement, and opens
the app. During each mount the test checks `ps` for the executable named by
`BTRFS_FSKIT_EXECUTABLE` and rejects other builds of the extension. A missing
permission or an inactive build fails the test rather than falling back to
callback coverage.

## Manual mount for troubleshooting

From the fixture directory, attach `populated.img` read-only
without mounting it.
If macOS offers to initialize the disk, choose **Ignore**. Confirm `disk` is
the newly attached image, never a real disk:

```sh
disk=$(hdiutil attach -readonly -nomount -imagekey diskimage-class=CRawDiskImage \
  -plist "$PWD/populated.img" | plutil -extract system-entities.0.dev-entry raw -)
diskutil info "$disk"
mp=$(mktemp -d "$HOME/btrfs-mount.XXXXXX")
mount -t btrfs -o rdonly,nosuid,nodev,noexec "$disk" "$mp"
mount | grep -F " on $mp "
```

If mounting the attached block device needs administrator privileges, use
`sudo` for `mount` and `umount`. **Only after verifying the read-only mount**
run the checks. `hello` must be 100005 bytes, ending in `hello`. `touch`
must fail with a read-only error.

```sh
ls -la "$mp"
ls -la "$mp/docs"
stat -f '%z' "$mp/docs/hello"
shasum -a 256 "$mp/docs/hello"
touch "$mp/should-not-exist"
```

Unmount before detaching. Disable the extension in Settings before removing
the app. For mount diagnostics, watch the `com.apple.fskit` subsystem in Console.

```sh
umount "$mp" && hdiutil detach "$disk" && rmdir "$mp"
```

### Check links, timestamps and extended attributes

The shared mount fixtures do not exercise these features. On Linux with
`btrfs-progs` 7.3, use a new disposable directory on a filesystem that supports
`user.*` attributes:

```sh
mkdir root
python3 - <<'PY'
import os
from pathlib import Path
p = Path('root/file')
p.write_bytes(b'hello')
assert p.stat().st_uid != 12345
p.parent.chmod(0o755)
p.chmod(0o600)
os.symlink('file', 'root/link')
os.symlink('absent', 'root/dangling')
os.setxattr(p, 'user.fixture', bytes(range(4)))
os.setxattr(p, 'user.empty', b'')
os.utime(p, (1699995000, 1699998766))
PY
truncate -s 256M links.img
SOURCE_DATE_EPOCH=1700000000 mkfs.btrfs -q -s 4096 --rootdir root links.img
btrfs check --readonly --check-data-csum links.img
sha256sum links.img > SHA256SUMS
```

Copy `links.img` and `SHA256SUMS` to a separate directory on the Mac. To
check the same image in both modes, run from the workspace root. The
permissive reader can read the xattrs. The `act-as` reader (UID 12345) can
stat `file` but cannot open it for reading, read its contents or list xattrs.

```sh
export BTRFS_FSKIT_LINKS=/absolute/path/to/links.img
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" BTRFS_FSKIT_PRIVATE="$BTRFS_FSKIT_LINKS" \
  cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
```

From the new image directory, follow the manual mount steps with `links.img`
in place of `populated.img`. After verifying the read-only mount, run:

```sh
readlink "$mp/link"                # file
readlink "$mp/dangling"            # absent
stat -f '%m' "$mp/file"            # 1699998766
xattr "$mp/file"                   # user.empty and user.fixture
xattr -px user.fixture "$mp/file"  # 00 01 02 03
xattr -p user.empty "$mp/file"     # success, empty value
xattr -p user.missing "$mp/file"   # no such attribute
```

Unmount, detach and reattach the image. Repeat the mount with
`-o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=12345;gid=12345'`.
`stat "$mp/file"` must succeed and `shasum "$mp/file"` must fail with
permission denied. Unmount and detach as above, then run
`shasum -a 256 -c SHA256SUMS`.
`mkfs.btrfs --rootdir` writes whole seconds and leaves creation time unset;
this check does not exercise fractional timestamps or a present birth time.

## Boundaries and verification

[Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
describes the extension lifecycle and packaging. The C interface is synchronous:
the calling thread waits for Rust to complete each driver operation.
Two read workers share a bounded priority queue and own their transfer
buffers through completion, including after cancellation. Swift serializes
calls into the resource but allows two direct reads to be in flight. The
publication worker takes exclusive access for each write and flush.
Read-only opens borrow a context through close or failed open. The writable
open takes a retained context and releases it after the final callback, even
on failure. Shutdown stops admission and waits for outstanding requests and
callback ownership to drain.

[FSKit](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
requires disjoint direct and cached ranges. The bridge freezes this partition
at first open and reuses it across remounts of the same resource. Dedicated
data chunks present at first open use direct `read` and `write`. A device
read crossing range boundaries fills successive slices of one allocation,
using the assigned transfer class for each slice. A short transfer fails
without a cached retry. Ordinary file reads pin one generation and copy
verified windows of up to 128 KiB into FSKit's output buffer. Buffered mounts
read a single owned range instead, so a read doesn't force publication or
combine bytes from different stages of a write. A contiguous range can
use the worker's allocation through verification; fragmented or compressed
data can require assembly or decoding.

### Caching and writeback

The extension distinguishes three FSKit interfaces:

- **Block buffer cache.** Probes, superblock stripes, metadata, mixed groups
  and chunks added during the mount use aligned 4096-byte cached transfers.
  The buffer cache keys by offset, not length. `-W,-Y` uses synchronous
  `metadataWrite`. With `-W`, non-superblock writes on this path use
  [`delayedMetadataWrite`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/delayedmetadatawrite(from:startingat:length:)).
  The driver waits for [`metadataFlush()`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/metadataflush())
  before publishing roots. Superblocks still use synchronous `metadataWrite`
  and a separate barrier per copy. A failed write drains any accepted prefix;
  a failed drain stops further device I/O. Neither successful direct I/O nor
  a buffer-cache flush promises a separate hardware-cache flush.
- **File data cache.** macOS can cache file pages at its discretion. The
  macOS 26.4 [mount options](https://developer.apple.com/documentation/fskit/fsvolume/mountoptions)
  don't negotiate unified file-cache policy. Apple's
  [`DataCacheHandler`](https://developer.apple.com/documentation/fskit/fsvolume/datacachehandler)
  and [`writeBack`](https://developer.apple.com/documentation/fskit/fsvolume/kernelcachecoherencytype/writeback)
  coherency mode require macOS 27 and a different open/close lifecycle. This
  extension doesn't request them. `-W` stages file writes in the driver;
  it doesn't switch on kernel file-page writeback.
- **Kernel-offloaded I/O.** The extension uses
  [`ReadWriteOperations`](https://developer.apple.com/documentation/fskit/fsvolume/readwriteoperations),
  not raw extent offload. With [`blockmapFile`](https://developer.apple.com/documentation/fskit/fsvolumekerneloffloadediooperations/blockmapfile(_:offset:length:flags:operationid:packer:replyhandler:)),
  the kernel can retain physical mappings and reuse them later. Such reads
  would bypass checksum verification and decompression. Such writes could
  overwrite live or shared blocks instead of publishing new CoW extents.

Read-only and default writable mounts keep up to eight physical read
windows of at most 128 KiB each for direct data ranges. Windows belong to
one session, not to a resource that can later be remounted. A read immediately following a window can fetch ahead
within the same direct range. If the longer transfer fails, the worker
tries only the requested bytes, still by direct I/O. Writes invalidate
overlapping windows before submission. Barriers discard all windows. The
cache is below file decoding and verification, so even a hit still takes
the driver's normal checksum path. No kernel block mapping is exported.

`sequential_reads_use_fewer_device_callbacks_after_sync` compares four
512 KiB passes in 4 KiB requests with and without buffering. Run the ignored
callback test with `--nocapture` and `BTRFS_FSKIT_IMAGE` as above. It counts
direct calls to a file-backed substitute, not native FSKit I/O or disk
throughput.

### Directory snapshots

An initial directory cookie starts or rewinds a listing. The mount reuses
its immutable names, types and `..` until the directory changes. A resumed
call uses the exact listing identified by its verifier. The mount retains
up to 16 previous listings across directories. Reclaim or eviction expires
old verifiers without invalidating active packers. An expired verifier returns
`invalidDirectoryCookie` rather than indexing a different listing.

Cookies index the visible entries, skipping the two leading [dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
when attributes are requested. Enumeration with attributes skips retired
children; it never reads attributes from a replacement by name. Hard links
share one live `FSItem`. Retired handles cannot alias a new item within the
mount. Object IDs are not persistent across mounts.

The extension returns [symbolic link targets](https://developer.apple.com/documentation/fskit/fsvolume/operations/readsymboliclink(_:replyhandler:))
as bytes, without resolving them.

### macOS attribute names

The extension stores [extended attributes](https://developer.apple.com/documentation/fskit/fsvolume/xattroperations)
in the Btrfs `user.*` namespace. The following names appear without `user.`
on macOS and with it on disk. The backing spelling is not a second macOS alias:

- `com.apple.FinderInfo` (exactly 32 bytes)
- `com.apple.ResourceFork` (only values that fit one attribute item)
- `com.apple.quarantine`
- `com.apple.lastuseddate#PS`
- `com.apple.metadata:kMDItemDownloadedDate`
- `com.apple.metadata:kMDItemFinderComment`
- `com.apple.metadata:kMDItemWhereFroms`
- `com.apple.metadata:_kMDItemUserTags`

All other user names retain their prefix. The extension does not expose
`com.apple.macl`, `com.apple.provenance` or `com.apple.decmpfs` as native
attributes, synthesize quarantine state, interpret tags or store large forks
in sidecar files.

Writable mounts honor FSKit's
[set policy](https://developer.apple.com/documentation/fskit/fsvolume/setxattrpolicy)
under the writer lock. An unconditional set creates or replaces. Create-only
fails with `EEXIST` for an existing name. Reading, replacing or deleting a
missing name returns `ENOATTR`. An empty value is distinct from deletion.
Other namespaces, including ACL and security attributes, cannot be written.

Timestamps retain nanosecond precision. The extension reports birth time
only if recorded. The volume advertises sparse files. `allocSize` reports
bytes charged to the inode, excluding holes and extra physical replicas,
not compressed physical storage. `freeBytes` estimates logical data space
including profile-preserving growth into the unused device tail. Read-only
mounts report free bytes but zero `availableBytes`.

Cargo builds the bridge and its tests only on macOS. The callback tests use
memory and private files, not FSKit or physical media. They cover overlapping
reads, cancellation, direct and cached boundaries, large reads through EOF,
subvolume selection, staged visibility, final-sync failures and the Apple
attribute mappings. They do not exercise Swift's handling of
`consumedAttributes`. Native mount tests require a signed, registered
extension.
