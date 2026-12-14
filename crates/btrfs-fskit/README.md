# Btrfs for FSKit (macOS)

The `Btrfs` app embeds a read-only `FSUnaryFileSystem` extension named `btrfs`.
The extension probes and loads a single `FSBlockDeviceResource`. It reads
through the resource without reopening the device by path.

Use only disposable, single-device images. Keep the image unchanged while
mounted. The extension does not format or repair volumes or replay the log.

## Build and enable

Use **macOS 26.4 or newer and Xcode 26.4 or newer** with its macOS SDK, a native Rust
toolchain and an Apple development team that can provision the
[FSKit module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule).
26.4 is the minimum for [requesting a read-only mount](https://developer.apple.com/documentation/fskit/fsvolume/commonoperations/requestedmountoptions).
The extension also rejects mutating callbacks with `EROFS`.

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
Enable **Btrfs (read-only)** under System Settings → General → Login Items &
Extensions → File System Extensions. The container app can exit after
registration. If registration fails, check the extension's signing profile
and entitlement separately from those of the app.

## Mount test

[Download the shared images](../../docs/VALIDATION.md#1-get-the-fixture-set)
into `target/fixtures/`. From the workspace root:

```sh
export BTRFS_FIXTURES="$PWD/target/fixtures"
# Callback test only; no signing or disk attachment needed.
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" cargo test -p btrfs-fskit --lib -- --ignored
# Requires the signed, enabled extension above.
cargo test -p btrfs-fskit --test mount -- --ignored --nocapture
```

## Manual mount for troubleshooting

From the fixture directory, attach `populated.img` read-only
without mounting it. The media match is for read-only, unpartitioned media.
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
include this image in the callback test alongside the shared fixture, run
from the workspace root:

```sh
BTRFS_FSKIT_IMAGE="$BTRFS_FIXTURES/populated.img" BTRFS_FSKIT_LINKS=/absolute/path/to/links.img \
  cargo test -p btrfs-fskit --lib -- --ignored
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

Unmount and detach as above, then run `shasum -a 256 -c SHA256SUMS`.
`mkfs.btrfs --rootdir` writes whole seconds and leaves creation time unset;
this check does not exercise fractional timestamps or a present birth time.

## Boundaries and verification

[Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
describes the extension lifecycle and packaging. The C interface is synchronous:
the calling thread waits for Rust to complete each driver operation.
Each device has one worker that performs synchronous [physical reads](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
through Swift. Requests use a bounded queue. The worker returns an owned buffer
for each read, so cancellation never leaves the caller's buffer with the worker.
Close and failed open both wait for the worker to exit before Swift releases
the device context.

Each directory `FSItem` loads one immutable listing on first enumeration.
Concurrent and resumed calls share it and copy names as they pack entries.
Cookies index the visible entries, skipping the two leading [dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
when attributes are requested. Reclaim or item deallocation releases the
cached listing once any active enumerations finish. Object IDs identify
aliases within a mount and are not persistent across mounts.

The extension returns [symbolic link targets](https://developer.apple.com/documentation/fskit/fsvolume/operations/readsymboliclink(_:replyhandler:))
as bytes, without resolving them. It lists and reads only `user.*`
[extended attributes](https://developer.apple.com/documentation/fskit/fsvolume/xattroperations),
including the prefix. An empty value succeeds; a missing attribute returns
`ENOATTR`. Setting or removing attributes returns `EROFS`.

Access, modification and change times retain nanosecond precision. The
extension reports birth time only if recorded. It does not report physical
allocation or advertise free space for writes.

Cargo builds the bridge and its tests only on macOS. The callback test does
not attach a disk image or require signing. A native mount requires a signed,
registered extension.
