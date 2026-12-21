#!/usr/bin/env bash
# Run from the workspace root: nix develop path:./nix -c scripts/ci-guest.sh NEW_DIRECTORY
set -euo pipefail
umask 077

if (( EUID == 0 || $# != 1 )); then
    printf 'Run unprivileged: nix develop path:./nix -c %s NEW_DIRECTORY\n' "$0" >&2
    exit 1
fi
mkdir -- "$1"
output=$(realpath -- "$1")
work=$(mktemp -d /tmp/btrfs-guests.XXXX)
trap 'rm -rf -- "$work"' EXIT

# Use the development shell's linker and ldd for the reader and guest tools.
cargo build --locked -p btrfs-conformance -p btrfs-fuse
export BTRFS_GUEST_READER="${CARGO_TARGET_DIR:-target}/debug/btrfs-conformance"
export BTRFS_GUEST_LINUX="$work/linux"
nix build --inputs-from path:./nix --out-link "$BTRFS_GUEST_LINUX" 'nixpkgs#linux^out,modules'

fixtures() {
    local -a format_tools=()
    if [[ ${2:-} == fuse-v2 ]]; then format_tools+=(path:./nix#experimental-progs); fi
    # Put host tools and attr before the static BusyBox applets.
    nix shell --inputs-from path:./nix "${format_tools[@]}" nixpkgs#qemu_kvm nixpkgs#kmod nixpkgs#cpio \
        nixpkgs#coreutils nixpkgs#findutils nixpkgs#gnugrep nixpkgs#gawk nixpkgs#util-linux nixpkgs#xz nixpkgs#zstd \
        nixpkgs#attr nixpkgs#fuse3 nixpkgs#pkgsStatic.busybox -c scripts/array-fixtures.sh "$@"
}

export BTRFS_ARRAYS="$output/arrays"
fixtures "$BTRFS_ARRAYS"
cargo test --locked -p btrfs-driver --test arrays --test write_rejection --test snapshot_proofs -- --ignored 2>&1 | tee "$output/arrays.log"

BTRFS_GUEST_FUSE="${CARGO_TARGET_DIR:-target}/debug/btrfs-fuse" fixtures "$output/block-write" \
    fuse-write fuse-mixed fuse-nocache fuse-subvolume fuse-quota fuse-squota fuse-raid0 fuse-raid1 fuse-raid10 fuse-raid1c3 fuse-raid1c4 fuse-raid5 fuse-raid6

BTRFS_GUEST_FUSE="${CARGO_TARGET_DIR:-target}/debug/btrfs-fuse" fixtures "$output/logs" \
    log-overwrite log-append log-new log-files log-rename fuse-replay
BTRFS_LOGS="$output/logs" cargo test --locked -p btrfs-driver --test replay -- --ignored

BTRFS_GUEST_FUSE="${CARGO_TARGET_DIR:-target}/debug/btrfs-fuse" fixtures "$output/v2" fuse-v2
BTRFS_GUEST_FUSE="${CARGO_TARGET_DIR:-target}/debug/btrfs-fuse" fixtures "$output/native-zoned" fuse-zoned
fixtures "$output/replication" send

mkdir "$output/members"
BTRFS_MEMBERS="$output/members" cargo test --locked -p btrfs-driver --test members -- --ignored
mapfile -t sets < <(ls "$output/members")
BTRFS_GUEST_MEMBERS="$output/members" fixtures "$output/member-guests" "${sets[@]/#/member-}"

fixtures "$output/zoned" zoned
BTRFS_ZONED_IMAGE="$output/zoned/zoned.img" cargo test --locked -p btrfs-driver --test zoned -- --ignored

export BTRFS_FUZZ_STEPS=64
BTRFS_FUZZ_SEED=0 fixtures "$output/zstd-0" fuzz-zstd
BTRFS_FUZZ_SEED=1 fixtures "$output/namespace-1" fuzz-namespace
BTRFS_FUZZ_SEED=2 fixtures "$output/zlib-2" fuzz-zlib
BTRFS_FUZZ_SEED=3 fixtures "$output/write-3" fuzz-write
BTRFS_FUZZ_SEED=4 fixtures "$output/reads-4" fuzz
BTRFS_FUZZ_SEED=5 fixtures "$output/mixed-5" fuzz-mixed
BTRFS_FUZZ_SEED=6 fixtures "$output/explicit-6" fuzz-explicit
