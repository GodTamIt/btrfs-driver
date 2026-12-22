#!/usr/bin/env bash
# Generate disposable Btrfs sets on x86_64 Linux. See docs/{ARRAY_FIXTURES,FUZZING,PERFORMANCE}.md.
set -euo pipefail
umask 077

if (( EUID == 0 || $# == 0 )); then
    printf 'Run unprivileged: %s NEW_DIRECTORY [snapshot|deleted|legacy|quota|squota|zoned|log-overwrite|log-append|log-new|log-files|fuse-replay|log-rename|raid1|raid0|raid10|raid1c3|raid1c4|raid5|raid6 ...] | NEW_DIRECTORY fuzz[-zstd|-zlib|-write|-mixed|-explicit|-namespace] | NEW_DIRECTORY fuse-write [fuse-quota|fuse-squota|fuse-nocache|fuse-mixed|fuse-subvolume|fuse-raid0|fuse-raid1|fuse-raid10|fuse-raid1c3|fuse-raid1c4|fuse-raid5|fuse-raid6 ...] | NEW_DIRECTORY fuse-zoned | NEW_DIRECTORY member-NAME ... | NEW_DIRECTORY fuse-v2 | NEW_DIRECTORY send | NEW_DIRECTORY bench[-sync|-buffered|-writeback]\n' "$0" >&2
    exit 1
fi

qemu=$(command -v qemu-system-x86_64) || { printf 'Missing QEMU; see docs/ARRAY_FIXTURES.md\n' >&2; exit 1; }
busybox=$(command -v busybox) || { printf 'Missing BusyBox; see docs/ARRAY_FIXTURES.md\n' >&2; exit 1; }
export LC_ALL=C
# Resolve the toolchain before switching to the host module utilities.
strip_debug=$(command -v strip || true)
# The experimental format tools belong only to the dedicated v2 guest.
experimental=
if [[ ${2:-} == fuse-v2 ]]; then
    [[ $# == 2 ]] || { printf 'Run fuse-v2 separately\n' >&2; exit 1; }
    experimental=$(dirname "$(command -v mkfs.btrfs)")
fi
drivers=(virtio_pci virtio_blk btrfs)
if [[ -n ${BTRFS_GUEST_LINUX:-} ]]; then
    kernel=$BTRFS_GUEST_LINUX/bzImage
    modules=${BTRFS_GUEST_LINUX}-modules
    # Linux 6.18 requests this hash at mount time, outside btrfs.ko's dependencies.
    drivers+=(crc32c)
else
    # Avoid using BusyBox applets or a different glibc's ldd on the host.
    export PATH=/run/current-system/sw/bin
    kernel=/run/current-system/kernel
    modules=/run/current-system/kernel-modules
fi
if [[ -n $experimental ]]; then export PATH="$experimental:$PATH"; fi
reader=
if [[ -n ${BTRFS_GUEST_READER:-} ]]; then
    reader=$(realpath "$BTRFS_GUEST_READER")
fi
tools=(btrfs mkfs.btrfs setfacl getfacl)
if [[ " $* " == *' log-files '* ]]; then tools+=(setfattr getfattr); fi
fuse=
bench=
if [[ ${2:-} == fuse-* || " $* " == *' fuse-replay '* || ( $# == 2 && ( $2 == bench || $2 == bench-sync || $2 == bench-buffered || $2 == bench-writeback ) ) ]]; then
    fuse=$(realpath "${BTRFS_GUEST_FUSE:?Set BTRFS_GUEST_FUSE to the btrfs-fuse binary}")
    tools+=(fusermount3)
    drivers+=(fuse)
    if [[ $2 == bench || $2 == bench-sync || $2 == bench-buffered || $2 == bench-writeback ]]; then
        bench=$(realpath "${BTRFS_GUEST_BENCH:?Set BTRFS_GUEST_BENCH to the mount-bench binary}")
    fi
fi
if [[ $# == 2 && $2 == send ]]; then
    [[ -n $reader ]] || { printf 'Set BTRFS_GUEST_READER to the conformance binary\n' >&2; exit 1; }
    tools+=(setfattr getfattr)
fi
fuzz_args=
if [[ $# == 2 && ( $2 == fuzz || $2 == fuzz-zstd || $2 == fuzz-zlib || $2 == fuzz-write || $2 == fuzz-mixed || $2 == fuzz-explicit || $2 == fuzz-namespace ) ]]; then
    seed=${BTRFS_FUZZ_SEED:-1}
    steps=${BTRFS_FUZZ_STEPS:-256}
    if [[ -z $reader || ! $seed =~ ^[0-9]{1,20}$ || ! $steps =~ ^[1-9][0-9]{0,3}$ ]] || (( steps > 1024 )); then
        printf 'Set BTRFS_GUEST_READER, BTRFS_FUZZ_SEED (u64) and BTRFS_FUZZ_STEPS (1..1024); see docs/FUZZING.md\n' >&2
        exit 1
    fi
    tools+=(setfattr getfattr)
    fuzz_args=" $seed $steps"
fi
if [[ " $* " == *' fuse-zoned '* ]]; then
    drivers+=(nvme)
    tools+=(blkzone)
fi
members=
if [[ ${2:-} == member-* ]]; then
    members=$(realpath "${BTRFS_GUEST_MEMBERS:?Set BTRFS_GUEST_MEMBERS to the exported sets}")
    # A Rust binary brings the unwinder that scrub loads by name.
    [[ -n $reader ]] || { printf 'Set BTRFS_GUEST_READER to the conformance binary\n' >&2; exit 1; }
fi
versions=("$modules"/lib/modules/*)
init=$(realpath "$(dirname "$0")/array-guest.sh")
mkdir -- "$1"
cd -- "$1"
shift
if (( $# == 0 )); then
    set -- snapshot deleted legacy quota squota raid1 raid0 raid10 raid1c3 raid1c4 raid5 raid6
fi

if [[ -n $bench ]]; then
    work=$(mktemp -d /tmp/btrfs-bench.XXXX)
else
    work=$(mktemp -d /tmp/btrfs-arrays.XXXX)
fi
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
    if [[ ${BTRFS_GUEST_GROW_PARITY:-0} == 1 ]]; then
        : > "$root/grow-parity"
    fi
    install -m755 "$fuse" "$root/bin/btrfs-fuse"
    tools+=(btrfs-fuse)
fi
if [[ -n $bench ]]; then
    install -m755 "$bench" "$root/bin/mount-bench"
    tools+=(mount-bench)
fi
if [[ -n $reader ]]; then
    install -m755 "$reader" "$root/bin/btrfs-conformance"
    tools+=(btrfs-conformance)
fi
if [[ -n $reader && -n $fuse ]]; then
    # Two debug builds can exhaust the guest's initramfs while unpacking
    # and truncate later kernel modules. Strip only the private copies.
    [[ -n $strip_debug ]] || { printf 'Missing strip; run in nix develop path:./nix\n' >&2; exit 1; }
    "$strip_debug" --strip-debug "$root/bin/btrfs-conformance" "$root/bin/btrfs-fuse"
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
    accel=${BTRFS_GUEST_ACCEL:-kvm:tcg}
    cache=
    case $profile in
        fuzz|fuzz-zstd|fuzz-zlib|fuzz-write|fuzz-mixed|fuzz-explicit|fuzz-namespace)
            [[ -n $fuzz_args ]] || { printf 'Run fuzz separately\n' >&2; exit 1; }
            images=("$profile.img") ;;
        fuse-replay)
            [[ -f log-files.img ]] || { printf 'Generate log-files before fuse-replay\n' >&2; exit 1; }
            images=("$profile.img") ;;
        fuse-write|fuse-mixed|fuse-nocache|fuse-subvolume|fuse-quota|fuse-squota|fuse-v2|fuse-zoned)
            [[ -n $fuse ]] || { printf 'Run fuse-write separately\n' >&2; exit 1; }
            if [[ $profile == fuse-write ]]; then cache=,discard=unmap; fi
            images=("$profile.img") ;;
        send)
            [[ -n $reader && $# == 1 ]] || { printf 'Run send separately\n' >&2; exit 1; }
            images=(source.img receiver.img imported.img) ;;
        bench|bench-sync|bench-buffered|bench-writeback)
            [[ -n $bench ]] || { printf 'Run bench separately\n' >&2; exit 1; }
            images=(kernel.img fuse.img)
            accel=kvm
            cache=,cache=none ;;
        snapshot|deleted|legacy|quota|squota|zoned|log-overwrite|log-append|log-new|log-files|log-rename)
            images=("$profile.img") ;;
        member-*)
            [[ -n $members ]] || { printf 'Run member sets separately\n' >&2; exit 1; }
            exported=("$members/${profile#member-}"/*.img)
            images=("${exported[@]/#*\//$profile-}") ;;
        raid0|raid1|fuse-raid1) images=("$profile"-{1,2}.img) ;;
        raid1c3|raid5|fuse-raid0|fuse-raid1c3|fuse-raid5) images=("$profile"-{1,2,3}.img) ;;
        raid10|raid1c4|raid6|fuse-raid10|fuse-raid1c4|fuse-raid6) images=("$profile"-{1,2,3,4}.img) ;;
        *) printf 'Unknown profile: %s\n' "$profile" >&2; exit 1 ;;
    esac
    if [[ $profile == fuse-* && -z $fuse ]]; then
        printf 'Run writable mounts separately from read profiles\n' >&2
        exit 1
    fi
    drives=()
    for image in "${images[@]}"; do
        (set -C; : > "$image")
        if [[ $profile == fuse-replay ]]; then
            cp log-files.img "$image"
        elif [[ $profile == member-* ]]; then
            cp "$members/${profile#member-}/${image#"$profile-"}" "$image"
        elif [[ $profile == zoned ]]; then
            truncate -s 4G "$image"
        elif [[ $profile == bench* ]]; then
            truncate -s 2G "$image"
        else
            truncate -s 256M "$image"
        fi
        if [[ $profile == fuse-zoned ]]; then
            truncate -s 1G "$image"
            drives+=(-drive "file=$image,format=raw,if=none,id=zoned" -device nvme,serial=zoned,id=nvme
                -device nvme-ns,drive=zoned,bus=nvme,zoned=on,zoned.zone_size=4M,logical_block_size=4096,physical_block_size=4096)
        else
            drives+=(-drive "file=$image,format=raw,if=virtio$cache")
        fi
    done
    printf 'Generating %s\n' "${images[*]}"
    timeout 180 "$qemu" -machine "accel=$accel" -m 768 -smp 2 -nodefaults -no-reboot \
        -display none -serial stdio -nic none -kernel "$kernel" -initrd "$work/initrd" \
        -append "console=ttyS0 quiet panic=1 -- $profile ${#images[@]}$fuzz_args" "${drives[@]}" \
        </dev/null 2>&1 | tee "$profile.log"
    if [[ $profile == log-* ]]; then
        grep -q "^FSYNC $profile" "$profile.log"
        btrfs inspect-internal dump-super "$profile.img" > "$profile.super"
        grep -E '^log_root[[:space:]]+[1-9][0-9]*$' "$profile.super"
        btrfs inspect-internal dump-tree --noscan --csum-items "$profile.img" > "$profile.tree"
        grep -F 'log tree key (TREE_LOG ROOT_ITEM 5)' "$profile.tree"
    else
        grep -q "^VERIFIED $profile" "$profile.log"
    fi
done
sha256sum -- *.img > "$work/sums"
mv "$work/sums" SHA256SUMS
