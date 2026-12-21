set positional-arguments

# List development recipes.
default:
    @just --list

# Build every crate.
build *args:
    cargo build --workspace "$@"

# Run the tests, including Rustdoc examples.
test *args:
    cargo test --workspace "$@"

# Generate two images and SHA256SUMS in a new directory (Linux only).
[linux]
fixtures dir="target/fixtures":
    cargo run --locked -p btrfs-conformance -- generate "$1"

# Verify a fixture set without mounting it.
check-images dir="target/fixtures":
    cargo run --locked -p btrfs-conformance -- check "$1"

# Generate and independently verify the 16 compatibility images (Linux only).
[linux]
compat-images dir="target/compat":
    cargo run --locked -p btrfs-conformance -- generate-compat "$1"

# Check all checksum and compression combinations through the Rust API.
check-compat dir="target/compat":
    cargo run --locked -p btrfs-conformance -- check-compat "$1"

# Replay a Linux Btrfs differential workload in a private QEMU guest (x86_64 NixOS).
[linux]
fuzz dir profile="fuzz-write" seed="1" steps="256":
    cargo build --locked -p btrfs-conformance
    BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" BTRFS_FUZZ_SEED="$3" BTRFS_FUZZ_STEPS="$4" \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1" "$2"

# Exercise a writable FUSE mount on an isolated virtual block device (x86_64 NixOS).
[linux]
test-block-write dir:
    cargo build --locked -p btrfs-fuse -p btrfs-conformance
    BTRFS_GUEST_FUSE="$PWD/target/debug/btrfs-fuse" BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1" fuse-write fuse-mixed fuse-nocache fuse-subvolume fuse-quota fuse-squota

# Cross-check writes on complete virtual arrays against a Linux Btrfs remount.
[linux]
test-array-write dir:
    cargo build --locked --release -p btrfs-fuse
    BTRFS_GUEST_FUSE="$PWD/target/release/btrfs-fuse" BTRFS_GUEST_GROW_PARITY=1 \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1" fuse-raid0 fuse-raid1 fuse-raid10 fuse-raid1c3 fuse-raid1c4 fuse-raid5 fuse-raid6

# Check rebuilt and shrunken arrays with Linux Btrfs in a private guest.
[linux]
test-members dir:
    mkdir -- "$1" "$1/sets"
    cargo build --locked -p btrfs-conformance
    BTRFS_MEMBERS="$(realpath "$1/sets")" cargo test --locked -p btrfs-driver --test members -- --ignored
    BTRFS_GUEST_MEMBERS="$1/sets" BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1/guest" $(ls "$1/sets" | sed 's/^/member-/')

# Exchange full and incremental send streams with Linux on separate guest disks.
[linux]
test-send dir:
    cargo build --locked -p btrfs-conformance
    BTRFS_GUEST_READER="$PWD/target/debug/btrfs-conformance" \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1" send

# Compare release FUSE and kernel Btrfs in a private KVM guest (x86_64 NixOS).
[linux]
bench-mount dir profile="bench":
    cargo build --locked --release -p btrfs-fuse
    cargo build --locked --release -p btrfs-conformance --example mount-bench
    BTRFS_GUEST_FUSE="$PWD/target/release/btrfs-fuse" BTRFS_GUEST_BENCH="$PWD/target/release/examples/mount-bench" \
        nix shell --inputs-from path:./nix nixpkgs#qemu_kvm nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$1" "$2"

# Mount verified private copies. Outside Linux, set BTRFS_FIXTURES first.
test-mount:
    cargo test --locked --workspace --test mount -- --ignored --nocapture

# Build and verify a signed host and FSKit extension using the local Xcode account.
[macos]
sign-fskit team bundle_id:
    cargo build --locked --release -p btrfs-fskit --target-dir target
    xcodebuild -project crates/btrfs-fskit/Btrfs.xcodeproj -scheme Btrfs \
        -configuration Debug -destination 'platform=macOS' -derivedDataPath "$PWD/target/fskit" \
        "DEVELOPMENT_TEAM=$1" "BTRFS_BUNDLE_ID=$2" -allowProvisioningUpdates build
    codesign --verify --strict --deep target/fskit/Build/Products/Debug/Btrfs.app

# Build the workspace API reference.
doc:
    cargo doc --workspace --no-deps

# Format Rust and development tools.
fmt:
    cargo fmt --all
    just --fmt
    nixfmt nix/flake.nix

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check
    just --fmt --check
    nixfmt --check nix/flake.nix

# Lint every target.
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Run all unprivileged checks.
check: fmt-check lint test doc
