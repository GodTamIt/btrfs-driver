# Btrfs for FSKit (macOS)

The `Btrfs` app embeds the `btrfs` extension, an `FSUnaryFileSystem`. It uses
one `FSBlockDeviceResource` from FSKit: a leaf partition or a whole
unpartitioned device. It never reopens a device by path.

**Mounts are read-only by default**, even on writable media. [Enable writes](#writable-mounts)
only on an exclusive, disposable device. The extension does not format or
repair volumes or assemble arrays.

## Build and enable

Use macOS 26.4 or newer, Xcode 26.4 or newer with its macOS SDK, a native
Rust toolchain and an Apple development team that can provision the
[FSKit module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule).
[Requesting read-only mounts](https://developer.apple.com/documentation/fskit/fsvolume/commonoperations/requestedmountoptions)
requires 26.4. The extension also rejects mutating callbacks with `EROFS`.

Sign in under Xcode → Settings → Accounts. Check that `xcode-select -p`
points to full Xcode. From the workspace root in Terminal, substitute your
team ID and a unique reverse-DNS bundle ID:

```sh
just sign-fskit YOURTEAMID org.example.myBtrfs
open target/fskit/Build/Products/Debug/Btrfs.app
```

Xcode provisions and signs both targets locally, appending `.Extension` to
the extension ID. The recipe verifies the nested signatures. Enable **Btrfs**
in System Settings → General → Login Items & Extensions → File System Extensions.
After registration you can quit the app, but keep it in place while enabled.
Rebuild after Rust changes. If registration fails, check the extension's
profile and entitlement separately from the app's.

### Build without `just`

Build the Rust library before the Xcode targets:

```sh
cargo build --release -p btrfs-fskit --target-dir target
cargo test -p btrfs-fskit
xcodebuild -project crates/btrfs-fskit/Btrfs.xcodeproj -scheme Btrfs \
  -configuration Debug -destination 'platform=macOS' -derivedDataPath "$PWD/target/fskit" \
  DEVELOPMENT_TEAM=YOURTEAMID BTRFS_BUNDLE_ID=org.example.myBtrfs \
  -allowProvisioningUpdates build
open target/fskit/Build/Products/Debug/Btrfs.app
```

To check compilation and linking without signing, replace the last two lines
of `xcodebuild` with `CODE_SIGNING_ALLOWED=NO build` and skip `open`. In the
Xcode UI, open `Btrfs.xcodeproj`, set `BTRFS_BUNDLE_ID`, select the team for
both targets and run the **Btrfs** scheme on My Mac.

## Selecting a view

Mount the default subvolume or select a positive decimal ID with `-S=N`,
`subvolid=N` or numeric `subvol=N`. For example, to read root 5 (the top level)
of a [private test image](#manual-mount-for-troubleshooting):

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-S=5' "$disk" "$mp"
```

Selection applies to both read-only and writable mounts. A path, unknown ID,
conflicting selection at another stage or writable request for a read-only
tree fails without falling back to the default. Use the short options declared
by `FSActivateOptionSyntax` if `mount(8)` does not forward a long option.

Two read-only options allow inspection of incomplete or older views. Both
conflict with `-W`:

- `-D` (`degraded`) accepts a surviving member that covers every chunk, such
  as one side of a two-device RAID1. The extension warns about missing members,
  which can hold a newer generation. It still accepts only one resource.
- `-L` (`nologreplay`) opens the committed generation despite a pending tree
  log. **Recent changes, even fsynced data, may be missing.** The extension
  logs a warning and neither replays nor clears the log. A probe can identify
  the volume even when a pending log blocks a normal mount.

## Writable mounts

**Exclude all other readers and writers until unmount and unload finish.**
FSKit supplies the resource. The extension cannot inspect its file descriptor
or independently verify exclusive access. Do not share it with a VM, another
mount or raw device tools. Keep a separate backup and test on private images.

For an identified, unmounted, disposable device and a private mount point:

```sh
mount -t btrfs -o 'nosuid,nodev,noexec,-W' "$disk" "$mp"
```

Use `-W -R` to [replay a supported fsync log](../../docs/TRANSACTIONS.md#tree-log-replay)
before mounting. Replay changes the resource even if the mount later fails.

`rw` alone never enables writes. `-W` rejects explicit read-only requests
(including load-time `--rdonly`), `degraded`, `nologreplay`, `act-as`, `mapped`
and unrecognized options. The resource must already have `isWritable` set.
Both physical and logical block sizes must divide 4096. A failed synchronous
buffer flush or unsupported [transaction layout](../../docs/TRANSACTIONS.md#eligibility-and-limits)
prevents the mount.

**Assume anyone with mount access can edit eligible files and their ownership.**
macOS can restrict operations using the reported numeric UIDs, GIDs and
permission bits, excluding set-ID bits. The driver does not infer Linux user
identities or enforce Linux permissions on writable mounts.

### Buffering and synchronization

`-W` batches ordinary writes. `-B` (`--buffered`) selects this default
explicitly. Use `-W,-Y` instead to publish before each write reply. `-B` and
`-Y` conflict. To limit staged file data per transaction, set `-T=N` to a
positive integer in MiB (default 8).

Reads and attributes see staged bytes and lengths. Data timestamps become
final at publication. A conflicting mutation, synchronous inode or full batch
can force an earlier commit. Buffered mounts also use [block writeback and
direct read-ahead](#caching-and-writeback).

**Check synchronization before unmounting.** A crash can lose unsynchronized
writes. Space, quota and I/O errors can surface at sync or final close. The
extension drains calls and syncs at unmount. FSKit's `unmount` reply cannot
return errors, so a failed final sync is logged and reported on deactivation
and unload. After an I/O error, stop writing and inspect a copy read-only
before retrying. A buffer-cache flush cannot protect against power loss or a
device that fails to persist acknowledged writes.

### Create and edit files

- Supply a numeric UID, GID and nine permission bits for files and directories.
  The extension uses FSKit's mode without a second umask. The parent's Linux
  default ACL can further restrict the mode. New directories inherit that ACL.
  A nonzero initial size creates a sparse file. Initial access, modification,
  change and nonzero birth times commit with the name and inherited ACL.
- Symlinks require a UID and GID, use `0777` and store the raw target without
  resolution. A conflicting mode or missing owner fails. The extension never
  substitutes its own credentials.
- Overwrite, extend or truncate regular files. Set binary `user.*` and selected
  [macOS attributes](#macos-attribute-names) on files and directories.
- Use one [attribute request](https://developer.apple.com/documentation/fskit/fsvolume/operations/setattributes(_:on:replyhandler:))
  for permission and sticky bits, ownership, access, modification, birth and
  change times and size. Explicit modification and change times override a
  simultaneous resize. A mode change updates permission classes in an existing
  Linux access ACL.

[`consumedAttributes`](https://developer.apple.com/documentation/fskit/fsitem/setattributesrequest/consumedattributes)
reports only applied fields. The extension skips flags, backup and added times,
symlink modes, sizes on directories and symlinks and zero birth time (the
Btrfs marker for an absent timestamp). Invalid values such as set-ID bits on
regular files fail before publication.

### Reserve space

[Preallocate](https://developer.apple.com/documentation/fskit/fsvolume/preallocateoperations)
with `F_PREALLOCATE` from physical EOF. The adapter reserves complete sectors,
all or nothing, without changing visible length or exposing disk mappings.
Final close releases unused sectors beyond EOF unless `F_ALLOCATEPERSIST`
was requested. Interruption can leave reservations allocated. Contiguous
placement, a trailing sparse gap, a persistent request after a temporary one
on the same open item and parity data are unsupported.

### Link, rename and remove

Create hard links to regular files, unlink individual names, remove empty
directories or rename across directories. Plain rename can atomically replace
a compatible item matching FSKit's earlier lookup. Removing or replacing an
open directory returns `EBUSY`. An unlinked or replaced regular file remains
accessible until FSKit [closes it with no retained modes](https://developer.apple.com/documentation/fskit/fsvolume/opencloseoperations/closeitem(_:modes:replyhandler:)),
including those for memory mappings.

FSKit rejects `RENAME_SWAP` and `RENAME_EXCL` before the macOS 26.4
[rename callback](https://developer.apple.com/documentation/fskit/fsvolume/operations/renameitem(_:indirectory:named:to:indirectory:overitem:replyhandler:)).
[Flagged renames](https://developer.apple.com/documentation/fskit/fsvolume/handler/supportedrenameflags)
require macOS 27.3 `FSVolume.Handler`, which this extension does not implement.

## Read permissions

**Anyone who can reach the default mount can read the image**, regardless of
Linux ownership, mode or ACLs. Restrict access to the image and mount inside a
private directory. macOS administrators do not become Linux root.

To enforce Linux permissions for one identity, replace the `mount` command in
the [manual test](#manual-mount-for-troubleshooting) with:

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=1000;gid=1000;groups=10:20' "$disk" "$mp"
```

All callers share that UID, primary GID and optional supplementary GIDs.
Quote the argument. `mount(8)` separates options with commas, so `-P` uses
semicolons between fields and colons between supplementary GIDs. `act-as`
checks Linux mode and ACLs for reads, extended attributes, directory enumeration and
search. Denial returns `EACCES`. Use `-P=permissive` for the default.

`FSActivateOptionSyntax` declares `P:`. `mount(8)` passes `-P=value` as `-P`
and its argument in [`taskOptions`](https://developer.apple.com/documentation/fskit/fstaskoptions/taskoptions).
The extension merges load, activation and mount options before serving calls.
Duplicate, malformed or conflicting policies fail. Unmount and unload before
changing policy.

`-P=mapped` returns `ENOTSUP`. The macOS 26.4 callbacks, including
[`checkAccess`](https://developer.apple.com/documentation/fskit/fsvolume/accesscheckoperations/checkaccess(to:requestedaccess:replyhandler:)),
do not identify the requesting user. Neither the extension process nor the
mounting user identifies the caller. [FSContext](https://developer.apple.com/documentation/fskit/fscontext)
requires macOS 27 and is not part of these protocols.

Read-only mounts report synthetic `noowners` IDs (99:99), mode `0444` for
files and `0555` for directories and symlinks. These attributes do not predict
`act-as` access. The C metadata interface retains Unix IDs and mode. Linux ACL
xattrs are neither published nor converted into macOS ACLs.

## Mount test

Run the option parser tests without signing or a device:

```sh
mkdir -p target
swiftc crates/btrfs-fskit/Extension/MountRequest.swift crates/btrfs-fskit/tests/MountOptions.swift \
  -o target/fskit-options
target/fskit-options
```

[Download trusted fixtures](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. From the workspace root on macOS, check the Rust
callbacks without attaching a disk. The second test needs one regular image
from a disposable two-device RAID1 set:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img cargo test -p btrfs-fskit --lib degraded_single_resource -- --ignored
```

For a read-only pending-log check, also set `BTRFS_FSKIT_LOGGED` to a
disposable regular image with a pending tree log and readable committed
generation. Callback tests use memory and private files. They cover overlapping
reads, cancellation, direct and cached boundaries, large reads through EOF,
subvolume selection, staged visibility, attributes, namespace edits, cookies,
final-sync failures and reopen. They do not exercise Swift's `consumedAttributes`.

### Test the signed extension

Use an ordinary account that can mount and unmount its own disk images.
**Never run Cargo as root or supply a disk or existing mount.** [Sign and
enable](#build-and-enable) the extension and verify the active revision.
For read-only attachments of both smoke images, rejected writes and unchanged
hashes, run:

```sh
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
```

Set `BTRFS_COMPAT` to the absolute [matrix directory](../../docs/READ_COMPATIBILITY.md)
to include the default subvolume of `sha256-zstd.img`. To allow writes to
fresh private copies of `populated.img` in a private directory, run separately:

```sh
cargo test --locked -p btrfs-fskit --test write -- --ignored --nocapture
```

The harness checks copies against `SHA256SUMS` and the Rust reader. It matches
the canonical path to the whole device in `hdiutil`, checks virtual media,
capacity and access with `diskutil` and verifies the mount point and flags.
After failure or interruption, inspect `hdiutil info` and `mount` before
removing retained directories. **Never detach by a remembered device number.**

Writable tests use `noowners` so the Linux UID need not match the Mac account.
The [shared checks](../btrfs-conformance/src/write.rs) cover sector-crossing
overwrites, truncation, zero extension, append, open readers, sync, replacement
and removal. The harness checks the detached image and the original hash.

- `write_and_reopen` uses `-W,-Y` and reattaches read-only. It copies inert
  text with `/bin/cp` and checks the quarantine attribute through macOS and
  the detached Rust reader. It does not test Finder.
- `buffered_shared_mapping_copy_and_flush` uses `-W`, `/usr/bin/python3` and
  `/bin/cp`. It checks visibility both ways between a writable mapping and a
  hard link, copies while mapped, calls `msync` and `fsync` and verifies names
  and bytes on read-only remount and detached reopen. It does not identify
  which pages the kernel cached.
- The preallocation test checks temporary and persistent reservations without
  extending file length.
- `mounted_throughput` times two 4 MiB overwrites (one final sync or sync after
  each 128 KiB request) and eight warm rereads. It verifies both writes and
  read-only reattachment. Use only `BENCH` rows followed by `VERIFIED fskit-bench`.
  The test neither purges host caches nor measures raw disk throughput.

### Manual signed workflow

[Signed FSKit mounts](../../.github/workflows/fskit-signed.yml) requires manual
dispatch on protected `main`. Hosted builds neither sign nor mount. Before
connecting a runner:

1. Restrict the `btrfs-fskit` runner group to this repository and **only**
   `GodTamIt/btrfs-driver/.github/workflows/fskit-signed.yml@refs/heads/main`.
   Never register the Mac as a general repository runner or allow pull requests.
   A branch check cannot restrict other workflows. If the group cannot enforce
   this restriction, run locally instead.
2. Protect `main`. Limit the `fskit-signed` environment to `main` and require a
   trusted reviewer. Set `FSKIT_TEAM_ID` and `FSKIT_BUNDLE_ID` there to the
   values in [Build and enable](#build-and-enable).
3. Use a dedicated Mac logged into the provisioned GUI account. Install native
   Rust, select Xcode, provision both targets and enable the extension once.
   Keep the signing identity and profiles on the Mac. Verify unattended signing
   and mounting. Quit the setup app and remove conflicting registrations.

Select **Signed FSKit mounts → Run workflow → main**. To include the
[application workload](../../docs/PERFORMANCE.md#application-workload), check
**Run paired application workloads on signed mounts**. Review the dispatched
commit before approving access. Linux supplies both smoke images and
`sha256-zstd.img` from that commit. The Mac builds the same SHA in a run-specific
path, checks signatures and entitlement and opens the app. At each mount the
test checks `ps` against `BTRFS_FSKIT_EXECUTABLE`. Missing permissions or a
different active build fail the test; callbacks cannot substitute for a mount.

## Manual mount for troubleshooting

From the fixture directory, attach `populated.img` read-only without mounting
it. If macOS offers to initialize the disk, choose **Ignore**.

```sh
disk=$(hdiutil attach -readonly -nomount -imagekey diskimage-class=CRawDiskImage \
  -plist "$PWD/populated.img" | plutil -extract system-entities.0.dev-entry raw -)
diskutil info "$disk"
```

**Confirm `disk` is the newly attached image, never a real disk.** If required,
use `sudo` only for `mount` and `umount`.

```sh
mp=$(mktemp -d "$HOME/btrfs-mount.XXXXXX")
mount -t btrfs -o rdonly,nosuid,nodev,noexec "$disk" "$mp"
mount | grep -F " on $mp "
```

Only after verifying the read-only mount, check that `hello` is 100005 bytes
ending in `hello` and `touch` fails with a read-only error:

```sh
ls -la "$mp"
ls -la "$mp/docs"
stat -f '%z' "$mp/docs/hello"
shasum -a 256 "$mp/docs/hello"
touch "$mp/should-not-exist"
```

Unmount before detaching:

```sh
umount "$mp" && hdiutil detach "$disk" && rmdir "$mp"
```

Watch `com.apple.fskit` in Console for diagnostics. Disable the extension in
Settings before removing the app.

### Check links, timestamps and extended attributes

For cases outside the smoke pair, create a fixture on Linux with `btrfs-progs`
7.3. Use a new disposable directory on a filesystem supporting `user.*`:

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

Copy `links.img` and `SHA256SUMS` to a separate directory on the Mac. From the
workspace root, compare permissive and `act-as` reads on the same image. The
permissive reader can read xattrs. UID 12345 can stat `file` but cannot open
it for reading, read its contents or list xattrs.

```sh
export BTRFS_FSKIT_LINKS=/absolute/path/to/links.img
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" BTRFS_FSKIT_PRIVATE="$BTRFS_FSKIT_LINKS" \
  cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
```

From the new image directory, follow the manual steps with `links.img` instead
of `populated.img`. After verifying the read-only mount, run:

```sh
readlink "$mp/link"                # file
readlink "$mp/dangling"            # absent
stat -f '%m' "$mp/file"            # 1699998766
xattr "$mp/file"                   # user.empty and user.fixture
xattr -px user.fixture "$mp/file"  # 00 01 02 03
xattr -p user.empty "$mp/file"     # success, empty value
xattr -p user.missing "$mp/file"   # no such attribute
```

Unmount, detach and reattach. Mount with
`-o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=12345;gid=12345'`.
`stat "$mp/file"` must succeed and `shasum "$mp/file"` must fail with permission
denied. Unmount and detach, then run `shasum -a 256 -c SHA256SUMS`.
`mkfs.btrfs --rootdir` writes whole seconds and leaves birth time unset, so
this check covers neither fractional timestamps nor a present birth time.

## Boundaries and verification

See [Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
for packaging and lifecycle. Cargo builds the bridge and tests only on macOS.
The synchronous C interface waits for Rust to finish each operation.

- Two read workers share a bounded priority queue and own transfer buffers
  through completion, even after cancellation. Swift serializes resource calls
  but allows two outstanding direct reads. The publication worker takes
  exclusive access for each write and flush.
- Read-only opens borrow a context until close or open failure. Writable opens
  retain the context through the last callback, even on failure. Shutdown
  stops admission and waits for requests and callback ownership to drain.
- [FSKit](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
  requires disjoint direct and cached ranges. First open fixes the ranges
  across remounts of the same resource. Existing dedicated data chunks use
  direct `read` and `write`. Reads crossing boundaries fill successive slices
  of one allocation using each range's transfer class. Short transfers fail
  without a cached retry.
- Ordinary file reads pin one generation and copy verified windows of up to
  128 KiB to FSKit. Buffered mounts read one owned range to avoid forcing a
  commit or mixing write stages. Contiguous reads can reuse the worker's
  allocation through verification. Fragmented or compressed data can require
  assembly or decoding.

### Caching and writeback

**Block buffer cache.** Probes, superblock stripes, metadata, mixed groups and
new chunks use aligned 4096-byte cached transfers. The cache keys by offset,
not length. `-W,-Y` uses synchronous `metadataWrite`. Buffered mounts use
[`delayedMetadataWrite`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/delayedmetadatawrite(from:startingat:length:))
for non-superblock writes and wait for [`metadataFlush()`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/metadataflush())
before publishing roots. Superblocks always use synchronous `metadataWrite`
and a separate barrier per copy. Failed writes drain any accepted prefix.
A failed drain stops device I/O. Neither direct I/O nor buffer-cache flush
promises a separate hardware-cache flush.

**File data cache.** macOS decides whether to cache file pages. `-W` stages
writes in the driver, not in a kernel file-page writeback mode. macOS 26.4
[mount options](https://developer.apple.com/documentation/fskit/fsvolume/mountoptions)
do not negotiate unified file caching. [`DataCacheHandler`](https://developer.apple.com/documentation/fskit/fsvolume/datacachehandler)
and [`writeBack`](https://developer.apple.com/documentation/fskit/fsvolume/kernelcachecoherencytype/writeback)
require macOS 27 and a different open/close lifecycle.

**Kernel-offloaded I/O.** The extension uses
[`ReadWriteOperations`](https://developer.apple.com/documentation/fskit/fsvolume/readwriteoperations).
It does not export raw extents with [`blockmapFile`](https://developer.apple.com/documentation/fskit/fsvolumekerneloffloadediooperations/blockmapfile(_:offset:length:flags:operationid:packer:replyhandler:)).
Reusing physical mappings could bypass checksum verification and decompression
or overwrite live and shared blocks instead of publishing new CoW extents.

**Direct read-ahead.** Read-only and buffered mounts retain up to eight physical
windows of at most 128 KiB each per session. A sequential read can fetch ahead
within the direct range. If that fails, the worker retries only the requested
bytes by direct I/O. Writes invalidate overlapping windows before submission;
barriers discard all windows. Cache hits still undergo decoding and verification.

To compare four 512 KiB passes of 4 KiB requests with and without buffering,
run the ignored `sequential_reads_use_fewer_device_callbacks_after_sync` test
with `--nocapture` and `BTRFS_FSKIT_IMAGE` as above. It counts direct calls to
a file-backed substitute, not native FSKit calls or disk throughput.

### Directory snapshots

An initial cookie starts or rewinds a listing. Names, types and `..` remain
fixed until the directory changes. A resumed scan uses the exact listing
identified by its verifier. The mount retains up to 16 prior listings across
directories. Reclaim or eviction expires old verifiers without invalidating
active packers. An expired verifier returns `invalidDirectoryCookie`.

Cookies index visible entries. Requests for attributes skip the two leading
[dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
and retired children, never substituting a replacement's attributes by name.
Hard links share one live `FSItem`. Retired handles cannot alias new items.
Object IDs do not persist across mounts. [Symlink targets](https://developer.apple.com/documentation/fskit/fsvolume/operations/readsymboliclink(_:replyhandler:))
return as unresolved bytes.

### macOS attribute names

[Extended attributes](https://developer.apple.com/documentation/fskit/fsvolume/xattroperations)
use Btrfs `user.*` storage. Only these names drop `user.` on macOS. The
on-disk spelling is not a second macOS alias:

- `com.apple.FinderInfo` (exactly 32 bytes)
- `com.apple.ResourceFork` (must fit one attribute item)
- `com.apple.quarantine`
- `com.apple.lastuseddate#PS`
- `com.apple.metadata:kMDItemDownloadedDate`
- `com.apple.metadata:kMDItemFinderComment`
- `com.apple.metadata:kMDItemWhereFroms`
- `com.apple.metadata:_kMDItemUserTags`

Other user attributes keep their prefix. The extension does not expose
`com.apple.macl`, `com.apple.provenance` or `com.apple.decmpfs` as native
attributes, synthesize quarantine state, interpret tags or store large forks
in sidecars.

Writable mounts apply FSKit's [set policy](https://developer.apple.com/documentation/fskit/fsvolume/setxattrpolicy)
under the writer lock. Unconditional set creates or replaces. Create-only
returns `EEXIST` for an existing name. Reading, replacing or deleting a missing
name returns `ENOATTR`. An empty value is not deletion. Other namespaces,
including ACL and security attributes, are not writable.

### Times and space accounting

Timestamps retain nanoseconds. Birth time appears only if recorded. The volume
advertises sparse files. `allocSize` counts bytes charged to the inode, not
compressed physical storage, holes or extra replicas. `freeBytes` estimates
logical data space including profile-preserving growth into the unused device
tail. Read-only mounts report free bytes but zero `availableBytes`.
