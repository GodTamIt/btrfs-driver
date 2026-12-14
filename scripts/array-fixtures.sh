#!/usr/bin/env bash
# Generate disposable Btrfs sets on x86_64 NixOS. See docs/{ARRAY_FIXTURES,FUZZING}.md.
set -euo pipefail
umask 077

if (( EUID == 0 || $# == 0 )); then
    printf 'Run unprivileged: %s NEW_DIRECTORY [snapshot|deleted|raid1|raid0|raid10|raid1c3|raid1c4|raid5|raid6 ...] | NEW_DIRECTORY fuzz[-zstd|-zlib|-write|-namespace] | NEW_DIRECTORY fuse-write\n' "$0" >&2
    exit 1
fi

qemu=$(command -v qemu-system-x86_64) || { printf 'Missing QEMU; see docs/ARRAY_FIXTURES.md\n' >&2; exit 1; }
busybox=$(command -v busybox) || { printf 'Missing BusyBox; see docs/ARRAY_FIXTURES.md\n' >&2; exit 1; }
# Avoid using BusyBox applets or a different glibc's ldd on the host.
export PATH=/run/current-system/sw/bin LC_ALL=C
reader=
if [[ -n ${BTRFS_GUEST_READER:-} ]]; then
    reader=$(realpath "$BTRFS_GUEST_READER")
fi
tools=(btrfs mkfs.btrfs setfacl getfacl)
drivers=(virtio_pci virtio_blk btrfs)
fuse=
if [[ $# == 2 && $2 == fuse-write ]]; then
    fuse=$(realpath "${BTRFS_GUEST_FUSE:?Set BTRFS_GUEST_FUSE to the btrfs-fuse binary}")
    tools+=(fusermount3)
    drivers+=(fuse)
fi
fuzz_args=
if [[ $# == 2 && ( $2 == fuzz || $2 == fuzz-zstd || $2 == fuzz-zlib || $2 == fuzz-write || $2 == fuzz-namespace ) ]]; then
    seed=${BTRFS_FUZZ_SEED:-1}
    steps=${BTRFS_FUZZ_STEPS:-256}
    if [[ -z $reader || ! $seed =~ ^[0-9]{1,20}$ || ! $steps =~ ^[1-9][0-9]{0,3}$ ]] || (( steps > 1024 )); then
        printf 'Set BTRFS_GUEST_READER, BTRFS_FUZZ_SEED (u64) and BTRFS_FUZZ_STEPS (1..1024); see docs/FUZZING.md\n' >&2
        exit 1
    fi
    tools+=(setfattr getfattr)
    fuzz_args=" $seed $steps"
fi
system=/run/current-system
modules=$system/kernel-modules
versions=("$modules"/lib/modules/*)
init=$(realpath "$(dirname "$0")/array-guest.sh")
mkdir -- "$1"
cd -- "$1"
shift
if (( $# == 0 )); then
    set -- snapshot deleted raid1 raid0 raid10 raid1c3 raid1c4 raid5 raid6
fi

work=$(mktemp -d /tmp/btrfs-arrays.XXXX)
trap 'rm -rf -- "$work"' EXIT
root=$work/root
mkdir -p "$root"/{bin,dev,proc,sys,mnt,tmp}
cp "$busybox" "$root/bin/busybox"
ln -s busybox "$root/bin/sh"
install -m755 "$init" "$root/init"
for cmd in "${tools[@]}"; do
    cp "$(command -v "$cmd")" "$root/bin/$cmd"
done
if [[ -n $fuse ]]; then
    install -m755 "$fuse" "$root/bin/btrfs-fuse"
    tools+=(btrfs-fuse)
fi
if [[ -n $reader ]]; then
    install -m755 "$reader" "$root/bin/btrfs-conformance"
    tools+=(btrfs-conformance)
fi
for cmd in "${tools[@]}"; do
    ldd "$root/bin/$cmd" | awk '{for(i=1;i<=NF;i++) if ($i ~ /^\//) print $i}'
done | sort -u | while read -r library; do
    install -D "$library" "$root$library"
done

# Preserve load order when a driver shares dependencies with another driver.
for driver in "${drivers[@]}"; do
    modprobe -d "$modules" -S "${versions[0]##*/}" --show-depends "$driver"
done | awk '$1 == "insmod" && !seen[$2]++ {print $2}' > "$work/modules"
: > "$root/modules"
while read -r module; do
    name=${module##*/}
    name=${name%%.ko*}.ko
    case $module in
        *.xz) xz -dc "$module" ;;
        *.zst) zstd -dc "$module" ;;
        *.ko) cat "$module" ;;
        *) exit 1 ;;
    esac > "$root/$name"
    printf '/%s\n' "$name" >> "$root/modules"
done < "$work/modules"
(cd "$root" && find . -print0 | cpio --null --quiet -o -H newc --owner=0:0) > "$work/initrd"

for profile in "$@"; do
    case $profile in
        fuzz|fuzz-zstd|fuzz-zlib|fuzz-write|fuzz-namespace)
            [[ -n $fuzz_args ]] || { printf 'Run fuzz separately\n' >&2; exit 1; }
            images=("$profile.img") ;;
        fuse-write)
            [[ -n $fuse ]] || { printf 'Run fuse-write separately\n' >&2; exit 1; }
            images=("$profile.img") ;;
        snapshot|deleted) images=("$profile.img") ;;
        raid0|raid1) images=("$profile"-{1,2}.img) ;;
        raid1c3|raid5) images=("$profile"-{1,2,3}.img) ;;
        raid10|raid1c4|raid6) images=("$profile"-{1,2,3,4}.img) ;;
        *) printf 'Unknown profile: %s\n' "$profile" >&2; exit 1 ;;
    esac
    drives=()
    for image in "${images[@]}"; do
        (set -C; : > "$image")
        truncate -s 256M "$image"
        drives+=(-drive "file=$image,format=raw,if=virtio")
    done
    printf 'Generating %s\n' "${images[*]}"
    timeout 180 "$qemu" -machine accel=kvm:tcg -m 768 -smp 2 -nodefaults -no-reboot \
        -display none -serial stdio -nic none -kernel "$system/kernel" -initrd "$work/initrd" \
        -append "console=ttyS0 quiet panic=1 -- $profile ${#images[@]}$fuzz_args" "${drives[@]}" \
        </dev/null | tee "$profile.log"
    grep -q "^VERIFIED $profile" "$profile.log"
done
sha256sum -- *.img > "$work/sums"
mv "$work/sums" SHA256SUMS
