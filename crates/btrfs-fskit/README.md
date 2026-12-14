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

## Boundaries and verification

[Apple's FSKit sample](https://developer.apple.com/documentation/fskit/building-a-passthrough-file-system)
describes the extension lifecycle and packaging. The C interface is synchronous:
open and file reads block the calling thread while Rust polls the driver futures.
Each device has one worker that performs synchronous [physical reads](https://developer.apple.com/documentation/fskit/fsblockdeviceresource)
through Swift. Requests use a bounded queue. The worker returns an owned buffer
for each read, so cancellation never leaves the caller's buffer with the worker.
Close and failed open both wait for the worker to exit before Swift releases
the device context.

Swift copies byte names before releasing the Rust view. Directory cookies are
indices in that immutable view; [dot entries](https://developer.apple.com/documentation/fskit/fsvolume/operations/enumeratedirectory(_:startingat:verifier:attributes:packer:replyhandler:))
are included only without attribute requests. The adapter reports modification
time, not unavailable timestamps or physical allocation; no free space is
advertised for writes.

Cargo builds the bridge and its tests only on macOS. The callback test does
not attach a disk image or require signing. A native mount requires a signed,
registered extension.
