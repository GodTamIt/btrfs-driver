# Btrfs for FSKit (macOS)

The `Btrfs` app embeds an ExtensionKit file system extension named `btrfs`.
The extension accepts an `FSBlockDeviceResource`, not a path. Both probe and
load open the actual volume through `btrfs-driver`; the mount never reopens a
`/dev` node or asks for a file descriptor. Use only disposable, unchanging,
single-device images supported by the shared reader. No format, repair, log
replay or write path is provided.

## Build and enable

Use **macOS 26.4 or newer and Xcode 26.4** with its macOS SDK, a native Rust
toolchain and an Apple development team that can provision the
[FSKit module entitlement](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.fskit.fsmodule).
26.4 is the minimum for [requesting a read-only mount](https://developer.apple.com/documentation/fskit/fsvolume/commonoperations/requestedmountoptions).
The extension also rejects mutating callbacks with `EROFS`.

From the workspace root, build the static library for your Mac's architecture.
Rebuild it whenever the Rust code changes. Use the default `target` directory:

```sh
cargo build --release -p btrfs-fskit --target-dir target
cargo test -p btrfs-fskit
```

Sign in under Xcode → Settings → Accounts. In a normal Terminal with full
Xcode selected (`xcode-select -p`), replace both example values below with
your team ID and a unique reverse-DNS ID. Xcode appends `.Extension` for the
second target. Keep the built app in place while the extension is enabled.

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
Extensions → File System Extensions. The app is just the container; it needn't
stay running. If registration fails, check the extension's signing profile
and entitlement, not just the app's. An unsigned build is not a mount test.

## Disposable image smoke test

On Linux with `btrfs-progs`, create a fresh raw image in a new directory.
Copy `test.img` and the printed file digest to the Mac. For an empty image
omit `--rootdir tree` and skip the populated-image checks below.

```sh
mkdir -p tree/docs
dd if=/dev/urandom of=tree/docs/hello bs=100000 count=1
printf hello >> tree/docs/hello
sha256sum tree/docs/hello
truncate -s 256M test.img
mkfs.btrfs -L FSREAD --rootdir tree test.img
```

On the Mac, optionally exercise the Rust callback boundary without attaching
the **populated** image (from the workspace root):

```sh
BTRFS_FSKIT_IMAGE=/absolute/path/to/test.img cargo test -p btrfs-fskit -- --ignored
```

From the directory containing `test.img`, attach the raw image read-only
without mounting it. The media match is for read-only, unpartitioned media.
If macOS offers to initialize the disk, choose **Ignore**. Confirm `disk` is
the newly attached image, never a real disk:

```sh
disk=$(hdiutil attach -readonly -nomount -imagekey diskimage-class=CRawDiskImage \
  -plist "$PWD/test.img" | plutil -extract system-entities.0.dev-entry raw -)
diskutil info "$disk"
mp=$(mktemp -d "$HOME/btrfs-mount.XXXXXX")
mount -t btrfs -o rdonly,nosuid,nodev,noexec "$disk" "$mp"
mount | grep -F " on $mp "
```

If mounting the attached block device needs administrator privileges, use
`sudo` for `mount` and `umount`. **Only after verifying the read-only mount**
run the checks. `hello` must be 100005 bytes with the Linux digest. `touch`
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

## Boundaries and verification

[Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
describes the extension lifecycle and packaging. The Swift reader retains its
resource through the last callback, serializes [physical reads](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
and copies byte names before releasing the Rust view. Directory cookies are
indices in that immutable view; [dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
are included only without attribute requests. The adapter reports modification
time, not unavailable timestamps or physical allocation; no free space is
advertised for writes.

On other hosts Cargo excludes the bridge, dependency and tests. The Swift
sources and project require a Mac for SDK type checking, linking, signing,
registration and the actual mount. Linux checks of the Rust/C boundary alone
do not verify these steps.
