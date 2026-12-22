# Btrfs for FSKit (macOS)

This page explains how to build and enable the macOS FSKit extension, mount
Btrfs volumes read-only or writable, and test it. The last section describes
how the extension works inside, for when you need the exact behavior.

The `Btrfs` app embeds the `btrfs` extension, an `FSUnaryFileSystem`. It uses
one `FSBlockDeviceResource` from FSKit, either a leaf partition or a whole
unpartitioned device. It never reopens that device by path. [Emulated zoned
images](#inspect-an-emulated-zoned-image) use a separate read-only file URL.
The extension doesn't format or repair volumes or assemble arrays.

> [!WARNING]
> **Mounts are read-only by default**, even on writable media. [Enable writes](#writable-mounts)
> only on an exclusive, disposable device.

> [!NOTE]
> Signed native mounts remain unverified. CI builds the Xcode targets unsigned
> and checks the Rust callbacks, but hosted Macs don't mount images. See
> [CI coverage](../../docs/VALIDATION.md#ci-coverage).

## Build and enable

You need:

- macOS 26.4 or newer. [Requesting read-only mounts](https://developer.apple.com/documentation/fskit/fsvolume/commonoperations/requestedmountoptions)
  requires 26.4, and the extension also rejects mutating callbacks with
  `EROFS`.
- Xcode 26.4 or newer with its macOS SDK. Check that `xcode-select -p` points
  to full Xcode.
- A native Rust toolchain.
- An Apple development team that can provision the
  [FSKit module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule).
  Sign in under Xcode → Settings → Accounts.

From the workspace root in Terminal, run the following, substituting your team
ID and a unique reverse-DNS bundle ID:

```sh
just sign-fskit YOURTEAMID org.example.myBtrfs
open target/fskit/Build/Products/Debug/Btrfs.app
```

Xcode provisions and signs both targets locally and appends `.Extension` to
the extension ID. The recipe then verifies the nested signatures.

Next, enable **Btrfs** in System Settings → General → Login Items & Extensions
→ File System Extensions. After registration you can quit the app, but keep it
in place while the extension is enabled, and disable the extension in Settings
before removing the app. Rebuild after Rust changes.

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
of `xcodebuild` with `CODE_SIGNING_ALLOWED=NO build` and skip `open`.

If you prefer the Xcode UI, open `Btrfs.xcodeproj`, set `BTRFS_BUNDLE_ID`,
select the team for both targets and run the **Btrfs** scheme on My Mac.

## Mount read-only

This walkthrough mounts `populated.img` from the
[trusted fixtures](../../docs/VALIDATION.md#1-get-the-fixture-set). From the
fixture directory, attach the image read-only without mounting it. If macOS
offers to initialize the disk, choose **Ignore**.

```sh
disk=$(hdiutil attach -readonly -nomount -imagekey diskimage-class=CRawDiskImage \
  -plist "$PWD/populated.img" | plutil -extract system-entities.0.dev-entry raw -)
diskutil info "$disk"
```

**Confirm that `disk` is the newly attached image, never a real disk.** Then
mount it in a private directory. If required, use `sudo` only for `mount` and
`umount`.

```sh
mp=$(mktemp -d "$HOME/btrfs-mount.XXXXXX")
mount -t btrfs -o rdonly,nosuid,nodev,noexec "$disk" "$mp"
mount | grep -F " on $mp "
```

Only after you've verified that the mount is read-only, check the contents.
`hello` should be 100005 bytes ending in `hello`, and `touch` should fail with
a read-only error:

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

### Select a subvolume

By default you get the default subvolume. To mount another one, select a
positive decimal ID with `-S=N`, `subvolid=N` or numeric `subvol=N`. For
example, to read root 5 (the top level) of a [private test image](#mount-read-only):

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-S=5' "$disk" "$mp"
```

Selection applies to both read-only and writable mounts. The mount fails,
without falling back to the default, if you give:

- a path,
- an unknown ID,
- a conflicting selection at another stage, or
- a writable request for a read-only tree.

### Inspect incomplete or older views

Two read-only options let you inspect a volume that won't mount normally. Both
conflict with `-W`.

- **`-D` (`degraded`)** accepts a surviving member that covers every chunk,
  such as one side of a two-device RAID1. The extension still accepts only one
  resource, and it warns about the missing members, because they can hold a
  newer generation.
- **`-L` (`nologreplay`)** opens the committed generation despite a pending
  tree log. **Recent changes, even fsynced data, may be missing.** The
  extension logs a warning and neither replays nor clears the log. A probe can
  identify the volume even when a pending log blocks a normal mount.

### Inspect an emulated zoned image

Use `-Z` (`emulated-zoned`) only with an FSKit client supplying a read-only
[`FSPathURLResource`](https://developer.apple.com/documentation/fskit/fspathurlresource)
for a [regular emulated image](../../docs/BRINGUP.md#emulated-zoned-images).
The extension accepts only this format on file URLs. It keeps security-scoped
access open for the reader's lifetime. Probing can scan hundreds of MiB of
reserved zones. Don't attach the image with `hdiutil`: a block resource can't
prove that it represents a regular image. `-W` and `-D` conflict with `-Z`.

## Mount options

Pass these with `mount -t btrfs -o`. If `mount(8)` doesn't forward a long
option, use the short option declared by `FSActivateOptionSyntax` instead.

| Option | Effect | Notes |
| --- | --- | --- |
| `rdonly` | Requests a read-only mount. | Mounts are read-only by default. `-W` rejects explicit read-only requests, including load-time `--rdonly`. |
| `rw` | Never enables writes on its own. | Use `-W`. |
| `-S=N`, `subvolid=N`, `subvol=N` | Mounts subvolume `N`, a positive decimal ID. | Read-only and writable. See [Select a subvolume](#select-a-subvolume). |
| `-D` (`degraded`) | Accepts a surviving member that covers every chunk. | Read-only; conflicts with `-W`. |
| `-L` (`nologreplay`) | Opens the committed generation despite a pending tree log. | Read-only; conflicts with `-W`. Recent changes may be missing. |
| `-Z` (`emulated-zoned`) | Opens one emulated zoned image. | Read-only file URL only. |
| `-P=permissive` | Adds no Linux permission checks. | The default. |
| `-P=act-as:uid=…;gid=…;groups=…` | Checks Linux mode and ACLs for one identity. | Read-only or `-W`, without `-R`. See [Control access](#control-access). |
| `-P=mapped` | Returns `ENOTSUP`. | `-W` rejects `mapped`. |
| `-W` | Enables writes, batching ordinary writes. | Exclusive, disposable devices only. See [Writable mounts](#writable-mounts). |
| `-B` (`--buffered`) | Selects the batched default of `-W` explicitly. | Conflicts with `-Y`. |
| `-Y` | Publishes before each write reply (`-W,-Y`). | Conflicts with `-B`. |
| `-T=N` | Limits staged file data per transaction to `N` MiB, a positive integer. | Default 8. |
| `-R` | Replays a supported fsync log before mounting (`-W -R`). | Changes the resource even if the mount later fails. |
| `noowners` | Used by the writable tests so the Linux UID need not match the Mac account. | |

`-W` also rejects unrecognized options.

## Writable mounts

> [!WARNING]
> **Exclude all other readers and writers until unmount and unload finish.**
> FSKit supplies the resource, so the extension can't inspect its file
> descriptor or independently verify exclusive access. Don't share the device
> with a VM, another mount or raw device tools. Keep a separate backup and test
> on private images.

For an identified, unmounted, disposable device and a private mount point:

```sh
mount -t btrfs -o 'nosuid,nodev,noexec,-W' "$disk" "$mp"
```

To [replay a supported fsync log](../../docs/TRANSACTIONS.md#tree-log-replay)
before mounting, use `-W -R`. Replay changes the resource even if the mount
later fails.

The mount succeeds only if all of these hold:

- You pass `-W`. `rw` alone never enables writes.
- You don't also pass an explicit read-only request (including load-time
  `--rdonly`), `degraded`, `nologreplay`, `emulated-zoned`, `mapped` or an
  unrecognized option. `-W` rejects all of them.
- The resource already has `isWritable` set.
- Both the physical and logical block sizes divide 4096.
- The synchronous buffer flush succeeds, and the volume has a supported
  [transaction layout](../../docs/TRANSACTIONS.md#eligibility-and-limits).

**On a permissive mount, assume anyone with mount access can edit eligible
files and their ownership.** macOS can further restrict operations using the
reported numeric UIDs, GIDs and permission bits, excluding set-ID bits. Use
[`act-as`](#control-access) to add Linux checks for one fixed identity.

### Buffering and synchronization

By default, `-W` [batches file data, names and attributes](../../docs/TRANSACTIONS.md#publication-and-buffering),
and `-B` (`--buffered`) selects this default explicitly. If you want each
change published before its reply, use `-W,-Y` instead. `-B` and `-Y` conflict. To limit the staged file data per
transaction, set `-T=N` to a positive integer in MiB (default 8).

Reads and attributes see staged bytes and lengths, while data timestamps
become final at publication. A conflicting mutation, a synchronous inode or a
full batch can force an earlier commit. Buffered mounts also use [block
writeback and direct read-ahead](#caching-and-writeback).

**Check synchronization before unmounting.**

- A crash can lose unsynchronized changes. The extension publishes pending ones
  every five seconds, and a tenth of a second after the final close of a file
  that was open for writing. Files closed in between share the publication.
- macOS doesn't document whether `fsync` reaches an FSKit volume. Don't rely on
  `fsync` alone while the file stays open, or use `-Y`.
- Space, quota and I/O errors can surface at sync. A failed publication after a
  close makes later changes fail.
- The extension drains calls and syncs at unmount. FSKit's `unmount` reply
  can't return errors, so a failed final sync is logged and reported on
  deactivation and unload.
- After an I/O error, stop writing and inspect a copy read-only before
  retrying.
- A buffer-cache flush can't protect against power loss or a device that fails
  to persist acknowledged writes.

### Create and edit files

- **Files and directories:** supply nine permission bits. Supply a numeric UID
  and GID unless you use `act-as`. The extension uses FSKit's mode without a second umask, though the
  parent's Linux default ACL can further restrict it, and new directories
  inherit that ACL. A nonzero initial size creates a sparse file. Initial
  access, modification, change and nonzero birth times commit together with
  the name and the inherited ACL.
- **Symlinks:** these use `0777` and store the raw target without resolution.
  The same ownership rules apply.
- **Special files:** listings and attributes distinguish FIFOs, sockets and
  character and block devices. The extension never opens a host device or
  provides a data stream for these inodes. It can create inert FIFOs and
  sockets with creation-time timestamps. FSKit's `FSItem.Attributes` has no
  device-number field, so device numbers remain in the C metadata and you
  can't create device nodes.
- **Contents and extended attributes:** overwrite, extend or truncate regular
  files. Set binary `user.*` and selected [macOS attributes](#macos-attribute-names)
  on files and directories.
- **Attributes:** use one [attribute request](https://developer.apple.com/documentation/fskit/fsvolume/operations/setattributes(_:on:replyhandler:))
  for permission and sticky bits, ownership, access, modification, birth and
  change times and size. Explicit modification and change times override a
  simultaneous resize. A mode change updates the permission classes in an
  existing Linux access ACL.

[`consumedAttributes`](https://developer.apple.com/documentation/fskit/fsitem/setattributesrequest/consumedattributes)
reports only the fields that were applied. The extension skips:

- backup and added times,
- symlink modes,
- sizes on directories and symlinks, and
- a zero birth time (the Btrfs marker for an absent timestamp).

Invalid values, such as set-ID bits on regular files, fail before publication.

### File flags and volume name

On permissive writable mounts, `chflags` can change `UF_NODUMP` and the
[immutable and append-only bits](../../docs/TRANSACTIONS.md#immutable-and-append-only-files).
Each protection has two names for one stored bit: `UF_IMMUTABLE` and
`SF_IMMUTABLE`, or `UF_APPEND` and `SF_APPEND`. Setting either alias reports
both. Clearing either from the reported pair clears both. For example,
`chflags uchg file` sets immutable and `chflags nouchg file` clears it.
**Anyone allowed to change flags on this mount can remove protection.**
`act-as` permits only the owner's `UF_NODUMP` edits on unprotected items.

The extension preserves unrelated Btrfs bits. Submit flags separately from
other attributes; combined requests fail without publishing a partial edit.
FSKit supplies explicit offsets, not an append intent, so even writes at EOF
on append-only files fail.

A permissive writable mount accepts [volume renames](https://developer.apple.com/documentation/fskit/fsvolume/renameoperations)
as UTF-8 labels up to 255 bytes without NULs. An empty label clears the label
and displays `Btrfs`. The mount point and subvolume names don't change.

### Reserve space

[Preallocate](https://developer.apple.com/documentation/fskit/fsvolume/preallocateoperations)
with `F_PREALLOCATE` from physical EOF. The adapter reserves complete sectors,
all or nothing, including on parity data profiles, without changing the
visible length or exposing disk mappings.

Final close releases unused sectors beyond EOF unless you requested
`F_ALLOCATEPERSIST`. An interruption can leave reservations allocated.

These aren't supported:

- contiguous placement,
- a trailing sparse gap, and
- a persistent request after a temporary one on the same open item.

### Link, rename and remove

You can create hard links to regular files, unlink individual names, remove
empty directories and rename across directories. A plain rename can
atomically replace a compatible item that matches FSKit's earlier lookup.

- Removing or replacing an open directory returns `EBUSY`.
- An unlinked or replaced regular file remains accessible until FSKit
  [closes it with no retained modes](https://developer.apple.com/documentation/fskit/fsvolume/opencloseoperations/closeitem(_:modes:replyhandler:)),
  including those for memory mappings.

With both the macOS 27 SDK and runtime, the extension uses
[`FSVolume.Handler`](https://developer.apple.com/documentation/fskit/fsvolume/handler)
and returns item attributes with operation results. Earlier builds and
runtimes use `FSVolume.Operations`. With both SDK and runtime at 27.3 or
later, [flagged renames](https://developer.apple.com/documentation/fskit/fsvolume/handler/supportedrenameflags)
can exchange two existing names (`RENAME_SWAP`) or require an absent
destination (`RENAME_EXCL`) in one transaction. Earlier versions can't
request these flags.

## Control access

**Anyone who can reach the default mount can read the image**, regardless of
Linux ownership, mode or ACLs. So restrict access to the image and mount it
inside a private directory. macOS administrators don't become Linux root.

To enforce Linux permissions for one identity, replace the `mount` command in
the [read-only walkthrough](#mount-read-only) with:

```sh
mount -t btrfs -o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=1000;gid=1000;groups=10:20' "$disk" "$mp"
```

- All callers share that UID, primary GID and optional supplementary GIDs.
- Quote the argument. `mount(8)` separates options with commas, so `-P` uses
  semicolons between fields and colons between supplementary GIDs.
- `act-as` checks Linux mode and ACLs for reads, extended attributes,
  directory enumeration and search. Denial returns `EACCES`.
- To go back to the default, use `-P=permissive`.

For a writable mount, replace `rdonly` with `-W`. New items belong to the
fixed UID and primary GID, not the Mac account. UID 0 has no special powers.
The adapter checks writes, truncation, reservations and user attributes;
directory changes require write and search. Sticky directories restrict
removal and replacement to the directory or item owner. Hard links, explicit
timestamps, permissions, compression properties and `UF_NODUMP` require
ownership. Owners can select their own groups, not transfer ownership. The
policy denies volume renaming and log replay.

### How the policy is applied

`FSActivateOptionSyntax` declares `P:`, so `mount(8)` passes `-P=value` as
`-P` and its argument in [`taskOptions`](https://developer.apple.com/documentation/fskit/fstaskoptions/taskoptions).
The extension merges load, activation and mount options before serving calls.
Duplicate, malformed or conflicting policies fail, so unmount and unload
before changing the policy.

`-P=mapped` returns `ENOTSUP`, because the macOS 26.4 callbacks, including
[`checkAccess`](https://developer.apple.com/documentation/fskit/fsvolume/accesscheckoperations/checkaccess(to:requestedaccess:replyhandler:)),
don't identify the requesting user. Neither the extension process nor the
mounting user identifies the caller. Even with macOS 27
[FSContext](https://developer.apple.com/documentation/fskit/fscontext), the
extension uses one policy for all callbacks, including data transfers without
a context. On writable mounts it checks the current ACL and mode before each
operation, including resumed listings. Permission changes wait for these
operations to finish. This policy applies only through the adapter; it grants
no raw transaction access.

### What read-only mounts report

Read-only mounts report synthetic `noowners` IDs (99:99), with mode `0444` for
files and `0555` for directories and symlinks. These attributes don't predict
`act-as` access. The C metadata interface retains the Unix IDs and mode. Linux
ACL xattrs are neither published nor converted into macOS ACLs.

## Mount test

You can test at three levels: the Swift option parser, the Rust callbacks
without a disk, and the signed extension against real mounts of disk images.

### Test the option parser

Run the option parser tests without signing or a device:

```sh
mkdir -p target
swiftc crates/btrfs-fskit/Extension/MountRequest.swift crates/btrfs-fskit/tests/MountOptions.swift \
  -o target/fskit-options
target/fskit-options
```

### Test the Rust callbacks

[Download trusted fixtures](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. Then, from the workspace root on macOS, check the
Rust callbacks without attaching a disk. The second test needs one regular
image from a disposable two-device RAID1 set:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
BTRFS_FSKIT_RAID1=/path/to/raid1-1.img cargo test -p btrfs-fskit --lib degraded_single_resource -- --ignored
```

For a zoned check, also set `BTRFS_FSKIT_ZONED` to the absolute path of a
regular emulated zoned image. For a read-only pending-log check, set
`BTRFS_FSKIT_LOGGED` to a disposable regular image with a pending tree log
and a readable committed generation.

The callback tests use memory and private files. They cover overlapping reads,
cancellation, direct and cached boundaries, large reads through EOF, subvolume
selection, staged visibility, attributes, namespace edits, cookies, final-sync
failures and reopen. They don't exercise Swift's `consumedAttributes`.

### Test the signed extension

Use an ordinary account that can mount and unmount its own disk images.
**Never run Cargo as root or supply a disk or existing mount.**

[Sign and enable](#build-and-enable) the extension and verify the active
revision. Then, to test read-only attachments of both smoke images, rejected
writes and unchanged hashes, run:

```sh
cargo test --locked -p btrfs-fskit --test mount -- --ignored --nocapture
```

To include the default subvolume of `sha256-zstd.img`, set `BTRFS_COMPAT` to
the absolute [matrix directory](../../docs/READ_COMPATIBILITY.md).

To allow writes to fresh private copies of `populated.img` in a private
directory, run the write tests separately:

```sh
cargo test --locked -p btrfs-fskit --test write -- --ignored --nocapture
```

The harness checks every copy against `SHA256SUMS` and the Rust reader. It
matches the canonical path to the whole device in `hdiutil`, checks virtual
media, capacity and access with `diskutil` and verifies the mount point and
flags.

> [!WARNING]
> After a failure or interruption, inspect `hdiutil info` and `mount` before
> removing retained directories. **Never detach by a remembered device
> number.**

The writable tests use `noowners`, so the Linux UID need not match the Mac
account. The [shared checks](../btrfs-conformance/src/write.rs) cover
sector-crossing overwrites, truncation, zero extension, append, open readers,
sync, replacement and removal. The harness then checks the detached image and
the original hash.

- **`write_and_reopen`** uses `-W,-Y` and reattaches read-only. It copies
  inert text with `/bin/cp` and checks the quarantine attribute through macOS
  and the detached Rust reader. It doesn't test Finder.
- **`buffered_shared_mapping_copy_and_flush`** uses `-W`, `/usr/bin/python3`
  and `/bin/cp`. It checks visibility both ways between a writable mapping and
  a hard link, copies while mapped, and calls `msync` and `fsync`. Then it
  verifies names and bytes on a read-only remount and a detached reopen. It
  doesn't identify which pages the kernel cached.
- **The preallocation test** checks temporary and persistent reservations
  without extending the file length.
- **`mounted_throughput`** times two 4 MiB overwrites (one final sync or sync
  after each 128 KiB request) and eight warm rereads. It
  verifies both writes and the read-only reattachment. Use only `BENCH` rows
  followed by `VERIFIED fskit-bench`. The test neither purges host caches nor
  measures raw disk throughput.

### Manual signed workflow

[Signed FSKit mounts](../../.github/workflows/fskit-signed.yml) requires manual
dispatch on protected `main`, because hosted builds neither sign nor mount.
Before you connect a runner:

1. Restrict the `btrfs-fskit` runner group to this repository and **only**
   `GodTamIt/btrfs-driver/.github/workflows/fskit-signed.yml@refs/heads/main`.
   Never register the Mac as a general repository runner or allow pull requests.
   A branch check can't restrict other workflows, so if the group can't enforce
   this restriction, run locally instead.
2. Protect `main`. Limit the `fskit-signed` environment to `main` and require a
   trusted reviewer. Set `FSKIT_TEAM_ID` and `FSKIT_BUNDLE_ID` there to the
   values in [Build and enable](#build-and-enable).
3. Use a dedicated Mac logged into the provisioned GUI account. Install native
   Rust, select Xcode, provision both targets and enable the extension once.
   Keep the signing identity and profiles on the Mac. Verify unattended signing
   and mounting. Quit the setup app and remove conflicting registrations.

To run it, select **Signed FSKit mounts → Run workflow → main**. To include the
[application workload](../../docs/PERFORMANCE.md#application-workload), check
**Run paired application workloads on signed mounts**. Review the dispatched
commit before approving access.

Linux supplies both smoke images and `sha256-zstd.img` from that commit. The
Mac builds the same SHA in a run-specific path, checks the signatures and
entitlement and opens the app. At each mount, the test checks `ps` against
`BTRFS_FSKIT_EXECUTABLE`. Missing permissions or a different active build fail
the test, because callbacks can't substitute for a mount.

## Troubleshooting

- **Diagnostics:** watch `com.apple.fskit` in Console.
- **Registration fails:** check the extension's profile and entitlement
  separately from the app's.
- **`mount(8)` drops a long option:** use the short option declared by
  `FSActivateOptionSyntax`. See [Mount options](#mount-options).
- **A pending tree log blocks a normal mount:** a probe can still identify the
  volume. Mount read-only with [`-L`](#inspect-incomplete-or-older-views), or
  replay a supported log with `-W -R` on an [exclusive device](#writable-mounts).

### Check links, timestamps and extended attributes

For cases outside the smoke pair, create a fixture on Linux with `btrfs-progs`
7.3. Use a new disposable directory on a filesystem that supports `user.*`:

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
permissive reader can read xattrs, while UID 12345 can stat `file` but can't
open it for reading, read its contents or list xattrs.

```sh
export BTRFS_FSKIT_LINKS=/absolute/path/to/links.img
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" BTRFS_FSKIT_PRIVATE="$BTRFS_FSKIT_LINKS" \
  cargo test -p btrfs-fskit --lib -- --ignored --skip degraded_single_resource
```

From the new image directory, follow the [read-only walkthrough](#mount-read-only)
with `links.img` instead of `populated.img`. After verifying the read-only
mount, run:

```sh
readlink "$mp/link"                # file
readlink "$mp/dangling"            # absent
stat -f '%m' "$mp/file"            # 1699998766
xattr "$mp/file"                   # user.empty and user.fixture
xattr -px user.fixture "$mp/file"  # 00 01 02 03
xattr -p user.empty "$mp/file"     # success, empty value
xattr -p user.missing "$mp/file"   # no such attribute
```

Then check the `act-as` policy:

1. Unmount, detach and reattach.
2. Mount with `-o 'rdonly,nosuid,nodev,noexec,-P=act-as:uid=12345;gid=12345'`.
3. `stat "$mp/file"` must succeed, and `shasum "$mp/file"` must fail with
   permission denied.
4. Unmount and detach, then run `shasum -a 256 -c SHA256SUMS`.

`mkfs.btrfs --rootdir` writes whole seconds and leaves the birth time unset, so
this check covers neither fractional timestamps nor a present birth time.

## Boundaries and verification

This section describes how the extension works inside. See
[Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
for packaging and lifecycle. Cargo builds the bridge and tests only on macOS,
and the synchronous C interface waits for Rust to finish each operation.

- **Workers:** two read workers share a bounded priority queue and own their
  transfer buffers through completion, even after cancellation. Swift
  serializes resource calls but allows two outstanding direct reads. The
  publication worker takes exclusive access for each write and flush.
- **Context lifetime:** read-only opens borrow a context until close or open
  failure. Writable opens retain the context through the last callback, even
  on failure. Shutdown stops admission and waits for requests and callback
  ownership to drain.
- **Direct and cached ranges:** [FSKit](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
  requires disjoint direct and cached ranges, and the first open fixes them
  across remounts of the same resource. Existing dedicated data chunks use
  direct `read` and `write`. Reads that cross a boundary fill successive slices
  of one allocation using each range's transfer class. Short transfers fail
  without a cached retry.
- **File reads:** ordinary file reads pin one generation and copy verified
  windows of up to 128 KiB to FSKit. Buffered mounts read one owned range so
  they don't force a commit or mix write stages. Contiguous reads can reuse the
  worker's allocation through verification, but fragmented or compressed data
  can require assembly or decoding.

### Caching and writeback

**Block buffer cache.** Probes, superblock stripes, metadata, mixed groups and
new chunks use aligned 4096-byte cached transfers. The cache keys by offset,
not length.

- `-W,-Y` uses synchronous `metadataWrite`.
- Buffered mounts use [`delayedMetadataWrite`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/delayedmetadatawrite(from:startingat:length:))
  for non-superblock writes and wait for [`metadataFlush()`](https://developer.apple.com/documentation/fskit/fsblockdeviceresource/metadataflush())
  before publishing roots.
- Superblocks always use synchronous `metadataWrite` and a separate barrier
  per copy.
- Failed writes drain any accepted prefix, and a failed drain stops device I/O.

Neither direct I/O nor a buffer-cache flush promises a separate hardware-cache
flush.

**File data cache.** macOS decides whether to cache file pages. `-W` stages
writes in the driver, not in a kernel file-page writeback mode. macOS 26.4
[mount options](https://developer.apple.com/documentation/fskit/fsvolume/mountoptions)
don't negotiate unified file caching. [`DataCacheHandler`](https://developer.apple.com/documentation/fskit/fsvolume/datacachehandler)
and [`writeBack`](https://developer.apple.com/documentation/fskit/fsvolume/kernelcachecoherencytype/writeback)
require macOS 27 and a different open/close lifecycle.

**Kernel-offloaded I/O.** The extension uses
[`ReadWriteOperations`](https://developer.apple.com/documentation/fskit/fsvolume/readwriteoperations)
or [`ReadWriteHandler`](https://developer.apple.com/documentation/fskit/fsvolume/readwritehandler)
and doesn't export raw extents with [`blockmapFile`](https://developer.apple.com/documentation/fskit/fsvolumekerneloffloadediooperations/blockmapfile(_:offset:length:flags:operationid:packer:replyhandler:)).
Reusing physical mappings could bypass checksum verification and
decompression, or overwrite live and shared blocks instead of publishing new
CoW extents.

**Direct read-ahead.** Read-only and buffered mounts retain up to eight
physical windows of at most 128 KiB each per session.

- A sequential read can fetch ahead within the direct range. If that fails,
  the worker retries only the requested bytes by direct I/O.
- Writes invalidate overlapping windows before submission, and barriers
  discard all windows.
- Cache hits still undergo decoding and verification.

To compare four 512 KiB passes of 4 KiB requests with and without buffering,
run the ignored `sequential_reads_use_fewer_device_callbacks_after_sync` test
with `--nocapture` and `BTRFS_FSKIT_IMAGE` set as for the
[callback tests](#test-the-rust-callbacks). It counts direct calls to a
file-backed substitute, not native FSKit calls or disk throughput.

### Directory snapshots

An initial cookie starts or rewinds a listing. Names, types and `..` stay
fixed until the directory changes, and a resumed scan uses the exact listing
identified by its verifier.

The mount retains up to 16 prior listings across directories. Reclaim or
eviction expires old verifiers without invalidating active packers, and an
expired verifier returns `invalidDirectoryCookie`.

Cookies index visible entries. Requests for attributes skip the two leading
[dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
and retired children, and never substitute a replacement's attributes by
name.

- Hard links share one live `FSItem`.
- Retired handles can't alias new items.
- Object IDs don't persist across mounts.
- [Symlink targets](https://developer.apple.com/documentation/fskit/fsvolume/operations/readsymboliclink(_:replyhandler:))
  return as unresolved bytes.

### macOS attribute names

[Extended attributes](https://developer.apple.com/documentation/fskit/fsvolume/xattroperations)
use Btrfs `user.*` storage. Only these names drop `user.` on macOS, and the
on-disk spelling isn't a second macOS alias:

- `com.apple.FinderInfo` (exactly 32 bytes)
- `com.apple.ResourceFork` (must fit one attribute item)
- `com.apple.quarantine`
- `com.apple.lastuseddate#PS`
- `com.apple.metadata:kMDItemDownloadedDate`
- `com.apple.metadata:kMDItemFinderComment`
- `com.apple.metadata:kMDItemWhereFroms`
- `com.apple.metadata:_kMDItemUserTags`

`btrfs.compression` is a separate property, not a `user.*` alias. Set it to
`zlib`, `zstd`, `lzo` or `none` without a trailing NUL. The filesystem must
support the codec. It affects future writes and inheritance, not existing
extents. Deleting it removes the explicit choice. Listing properties pins one
generation and can publish buffered writes.

Other user attributes keep their prefix. The extension doesn't expose
`com.apple.macl`, `com.apple.provenance` or `com.apple.decmpfs` as native
attributes, synthesize quarantine state, interpret tags or store large forks
in sidecars.

Writable mounts apply FSKit's [set policy](https://developer.apple.com/documentation/fskit/fsvolume/setxattrpolicy)
under the writer lock:

- An unconditional set creates or replaces.
- Create-only returns `EEXIST` for an existing name.
- Reading, replacing or deleting a missing name returns `ENOATTR`.
- An empty value isn't deletion.
- Other namespaces, including ACL and security attributes, aren't writable.

### Times and space accounting

- Timestamps retain nanoseconds. Birth time appears only if recorded.
- The volume advertises sparse files.
- `allocSize` counts bytes charged to the inode, not compressed physical
  storage, holes or extra replicas.
- `freeBytes` estimates logical data space, including profile-preserving
  growth into the unused device tail.
- Read-only mounts report free bytes but zero `availableBytes`.
