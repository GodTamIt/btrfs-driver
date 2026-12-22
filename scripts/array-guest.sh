#!/bin/sh
# PID 1 in the private initramfs made by array-fixtures.sh.
set -eu
[ "$$" = 1 ] && [ -f /modules ] || exit 1
umask 022
export PATH=/bin LC_ALL=C
/bin/busybox --install -s /bin
trap 'poweroff -f' EXIT
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
while read -r module; do
    insmod "$module"
done < /modules

profile=$1
count=$2
seed=
writer=
case $profile in
    fuzz|fuzz-zstd|fuzz-zlib) seed=$3; steps=$4 ;;
    fuzz-write|fuzz-mixed|fuzz-explicit|fuzz-namespace) seed=$3; steps=$4; writer=1 ;;
esac
set -- /dev/vd[a-d]
if [ "$profile" = fuse-zoned ]; then
    until [ -b /dev/nvme0n1 ]; do sleep 0.1; done
    ln -s nvme0n1 /dev/vda
    set -- /dev/vda
fi
[ "$#" = "$count" ] && [ -b /dev/vda ] || exit 1

start_fuse() {
    first=$1
    shift
    btrfs-fuse --write "$first" /mnt "$@" &
    await_mount "$!"
}

await_mount() {
    server=$1
    until grep -q ' /mnt fuse' /proc/mounts; do kill -0 "$server"; sleep 0.1; done
}

case $profile in
    log-overwrite|log-append|log-new|log-files|log-rename)
        [ "$count" = 1 ] || exit 1
        # BusyBox poweroff -f alone would sync and commit the log.
        trap 'poweroff -nf' EXIT
        mkfs.btrfs -K -L "$profile" -d single -m dup /dev/vda
        mount -t btrfs -o nodiscard,noatime,commit=600 /dev/vda /mnt
        yes '0123456789abcde' | head -c 12288 > /mnt/file
        btrfs filesystem sync /mnt
        case $profile in
            log-overwrite) printf 'REPLAYED' | dd of=/mnt/file bs=4096 seek=1 conv=notrunc,fsync ;;
            log-append) printf 'appended\n' | dd of=/mnt/file oflag=append conv=notrunc,fsync ;;
            log-new) printf 'created\n' | dd of=/mnt/new conv=fsync ;;
            log-files)
                setfattr -n user.note -v hello /mnt/file
                printf 'short\n' | dd of=/mnt/file conv=fsync
                dd if=/dev/null of=/mnt/empty conv=fsync
                dd if=/dev/zero of=/mnt/large bs=4096 count=16 conv=fsync ;;
            log-rename)
                mv /mnt/file /mnt/renamed
                printf 'NEW' | dd of=/mnt/renamed conv=notrunc,fsync ;;
        esac
        printf 'FSYNC %s\n' "$profile"
        exit 0 ;;
esac

if [ "$profile" = fuse-v2 ]; then
    # Stock kernels may reject the experimental format. Exercise the raw
    # FUSE path on both mounts and use the experimental checkers as oracles.
    mkfs.btrfs -K -O extent-tree-v2 --num-global-roots 17 -m dup -d single /dev/vda
    start_fuse /dev/vda --buffered
    dd if=/dev/zero of=/expected bs=131072 count=88
    dd if=/expected of=/mnt/file bs=131072 conv=fsync
    ln /mnt/file /mnt/alias
    printf 'across groups' | dd of=/mnt/alias bs=1 seek=8388603 conv=notrunc,fsync
    printf 'across groups' | dd of=/expected bs=1 seek=8388603 conv=notrunc
    cmp /expected /mnt/file
    umount /mnt
    wait "$server"
    blockdev --setro /dev/vda
    for mode in original lowmem; do
        btrfs check --readonly --check-data-csum --mode "$mode" /dev/vda
    done
    btrfs-fuse /dev/vda /mnt &
    await_mount "$!"
    cmp /expected /mnt/alias
    cmp /expected /mnt/file
    umount /mnt
    wait "$server"
    echo "VERIFIED $profile"
    exit 0
fi

if [ "$profile" = fuse-replay ]; then
    [ "$count" = 1 ] || exit 1
    printf 'short\n' > /expected
    dd if=/dev/zero of=/zeros bs=65536 count=1
    check_replay() {
        cmp /expected /mnt/file
        [ "$(getfattr --only-values -n user.note /mnt/file)" = hello ]
        [ -f /mnt/empty ]
        [ ! -s /mnt/empty ]
        cmp /zeros /mnt/large
    }
    if btrfs-fuse --write /dev/vda /mnt; then exit 1; fi
    start_fuse /dev/vda --replay-log
    check_replay
    printf 'appended' >> /mnt/file
    printf 'appended' >> /expected
    umount /mnt
    wait "$server"
    blockdev --setro /dev/vda
    btrfs check --readonly --check-data-csum /dev/vda
    btrfs inspect-internal dump-super /dev/vda | grep -E '^log_root[[:space:]]+0$'
    mount -t btrfs -o ro /dev/vda /mnt
    check_replay
    umount /mnt
    echo "VERIFIED $profile"
    exit 0
fi

if [ "$profile" = zoned ]; then
    [ "$count" = 1 ] || exit 1
    mkfs.btrfs -K -O zoned /dev/vda
    mount -t btrfs -o nodiscard,nodev,noatime /dev/vda /mnt
    mkdir /mnt/docs
    yes 'verified emulated zoned file' | head -c 1048576 > /mnt/docs/data
    ln /mnt/docs/data /mnt/docs/alias
    btrfs subvolume snapshot -r /mnt /mnt/frozen
    printf 'changed' | dd of=/mnt/docs/data conv=notrunc bs=1 seek=65534
    sha256sum /mnt/docs/data /mnt/frozen/docs/data
    umount /mnt
    blockdev --setro /dev/vda
    btrfs check --readonly --check-data-csum /dev/vda
    echo "VERIFIED $profile"
    exit 0
fi

if [ "$profile" = send ]; then
    [ "$count" = 3 ] && [ -b /dev/vdc ] || exit 1
    mkfs.btrfs -K /dev/vda
    mkfs.btrfs -K /dev/vdb
    mount -t btrfs -o nodiscard,nodev,noatime,compress-force=zstd /dev/vda /mnt
    btrfs subvolume create /mnt/source
    mkdir /mnt/source/dir
    btrfs property set /mnt/source/dir compression zlib
    yes 'sparse compressed payload' | head -c 262144 > /data
    dd if=/data of=/mnt/source/dir/file bs=65536 seek=8
    truncate -s 1048577 /mnt/source/dir/file
    ln /mnt/source/dir/file /mnt/source/alias
    ln -s dir/file /mnt/source/link
    mkfifo /mnt/source/fifo
    mknod /mnt/source/char c 511 4097
    setfattr -n user.binary -v 0xff007f /mnt/source/alias
    setfacl -m u:121:r-- /mnt/source/alias
    setfacl -m d:u:121:rwx /mnt/source/dir
    chown 123:124 /mnt/source/alias
    getfacl -cnE /mnt/source/alias > /acl
    getfacl -cnE /mnt/source/dir > /default
    cp /mnt/source/alias /expected
    cp /data /mnt/source/common
    cp /data /mnt/source/unchanged
    cp /data /mnt/source/ancestor
    fallocate -l 16384 /mnt/source/reserved
    truncate -s 65536 /mnt/source/reserved
    mkdir -p /mnt/source/old/child
    printf 'old' > /mnt/source/old/child/content
    btrfs subvolume create /mnt/source/nested
    printf ignored > /mnt/source/nested/file
    btrfs subvolume snapshot -r /mnt/source /mnt/backup
    frozen=$(btrfs inspect-internal rootid /mnt/backup)
    btrfs subvolume show /mnt/backup > /source-info
    btrfs send --proto 1 -f /tmp/linux.stream /mnt/backup
    btrfs-conformance guest-reflinks
    rm /mnt/source/ancestor
    printf 'delta' | dd of=/mnt/source/alias bs=1 seek=532479 conv=notrunc,fsync
    mv /mnt/source/dir/file /mnt/source/dir/new
    printf 'plain' > /mnt/source/dir/plain
    btrfs property set /mnt/source/dir/plain compression ''
    rm /mnt/source/link /mnt/source/fifo
    ln -s dir/new /mnt/source/link
    setfattr -x user.binary /mnt/source/alias
    setfattr -n user.next -v 'delta' /mnt/source/alias
    cp /mnt/source/alias /changed
    printf 'partial' | dd of=/mnt/source/common bs=1 seek=70000 conv=notrunc,fsync
    cp /mnt/source/common /partial
    rm -r /mnt/source/old
    printf 'replaced' > /mnt/source/old
    yes 'compressed delta' | head -c 225000 > /encoded
    cp /encoded /mnt/source/encoded
    btrfs subvolume snapshot -r /mnt/source /mnt/delta
    delta=$(btrfs inspect-internal rootid /mnt/delta)
    btrfs send --proto 2 --compressed-data -p /mnt/backup -f /tmp/delta.stream /mnt/delta
    btrfs receive --dump -f /tmp/delta.stream > /delta-dump
    grep '^encoded_write .*delta/encoded' /delta-dump
    grep '^clone .*delta/reused .*ancestor' /delta-dump
    umount /mnt
    blockdev --setro /dev/vda
    btrfs-conformance send-stream /dev/vda "$frozen" backup > /tmp/stream
    btrfs receive --dump -f /tmp/stream
    btrfs-conformance send-stream-v2 /dev/vda "$delta" delta "$frozen" > /tmp/rust-delta
    btrfs receive --dump -f /tmp/rust-delta > /rust-dump
    grep '^encoded_write .*delta/encoded' /rust-dump
    grep '^fallocate .*delta/reserved .*mode=1 offset=0 len=16384' /rust-dump
    [ "$(stat -c %s /tmp/rust-delta)" -lt "$(stat -c %s /tmp/stream)" ]
    mount -t btrfs -o nodiscard,nodev,noatime /dev/vdb /mnt
    btrfs receive -f /tmp/stream /mnt
    btrfs receive -f /tmp/rust-delta /mnt
    umount /mnt
    truncate -s 256M /tmp/work.img
    mkfs.btrfs -K /tmp/work.img
    btrfs-conformance guest-receive
    dd if=/tmp/work.img of=/dev/vdc bs=1M conv=fsync
    rm /tmp/work.img
    for disk in /dev/vdb /dev/vdc; do
        blockdev --setro "$disk"
        btrfs check --readonly --check-data-csum "$disk"
        mount -t btrfs -o ro,nodev,noatime "$disk" /mnt
        btrfs subvolume show /mnt/backup > /received-info
        [ "$(awk '$1 == "UUID:" { print $2 }' /source-info)" = "$(awk '$1 == "Received" && $2 == "UUID:" {print $3}' /received-info)" ]
        btrfs property get /mnt/backup ro | grep -q '^ro=true$'
        cmp /expected /mnt/backup/alias
        cmp /expected /mnt/backup/link
        [ "$(readlink /mnt/backup/link)" = dir/file ]
        [ "$(stat -c %i /mnt/backup/alias)" = "$(stat -c %i /mnt/backup/dir/file)" ]
        [ "$(stat -c %u:%g:%h /mnt/backup/alias)" = 123:124:2 ]
        [ "$(stat -c %b /mnt/backup/alias)" -lt 1024 ]
        [ -p /mnt/backup/fifo ] && [ -c /mnt/backup/char ] || exit 1
        [ "$(stat -c %t:%T /mnt/backup/char)" = 1ff:1001 ]
        [ ! -e /mnt/backup/nested ]
        getfacl -cnE /mnt/backup/alias > /received-acl
        getfacl -cnE /mnt/backup/dir > /received-default
        cmp /acl /received-acl
        cmp /default /received-default
        btrfs property get /mnt/backup/dir compression | grep -q '^compression=zlib$'
        btrfs property get /mnt/delta/dir/new compression | grep -q '^compression=zlib$'
        [ -z "$(btrfs property get /mnt/delta/dir/plain compression)" ]
        printf '\377\000\177' > /binary
        getfattr --only-values -n user.binary /mnt/backup/dir/file > /received-binary
        cmp /binary /received-binary
        cmp /data /mnt/backup/common
        cmp /data /mnt/delta/unchanged
        cmp /data /mnt/backup/ancestor
        cmp /data /mnt/delta/reused
        [ ! -e /mnt/delta/ancestor ]
        if [ "$disk" = /dev/vdb ]; then
            [ "$(stat -c %s:%b /mnt/delta/reserved)" = 65536:32 ]
        fi
        cmp /partial /mnt/delta/common
        cmp /encoded /mnt/delta/encoded
        [ "$(cat /mnt/delta/old)" = replaced ]
        cmp /changed /mnt/delta/alias
        cmp /changed /mnt/delta/link
        [ "$(stat -c %i /mnt/delta/alias)" = "$(stat -c %i /mnt/delta/dir/new)" ]
        [ ! -e /mnt/delta/fifo ] && [ ! -e /mnt/delta/dir/file ] || exit 1
        [ "$(getfattr --only-values -n user.next /mnt/delta/alias)" = delta ]
        if getfattr -n user.binary /mnt/delta/alias; then exit 1; fi
        btrfs property get /mnt/delta ro | grep -q '^ro=true$'
        umount /mnt
    done
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi

if [ "$profile" = bench ] || [ "$profile" = bench-sync ] || [ "$profile" = bench-buffered ] || [ "$profile" = bench-writeback ]; then
    [ "$count" = 2 ] && [ -b /dev/vdb ] && [ -c /dev/fuse ] || exit 1
    printf 'BENCH kernel=%s\n' "$(uname -r)"
    for device in "$@"; do
        mkfs.btrfs -K -d single -m dup "$device"
        mount -t btrfs -o nodiscard,noatime "$device" /mnt
        (cd /mnt && mount-bench prepare)
        umount /mnt
        sync
        printf '3\n' > /proc/sys/vm/drop_caches
        if [ "$device" = /dev/vda ]; then
            backend=kernel
            mount -t btrfs -o nodiscard,noatime "$device" /mnt
        else
            backend=fuse
            case $profile in
                bench-sync) start_fuse "$device" --sync ;;
                bench-writeback) start_fuse "$device" --writeback ;;
                bench-buffered) start_fuse "$device" --buffered ;;
                bench) start_fuse "$device" ;;
            esac
        fi
        (cd /mnt && mount-bench "$backend")
        umount /mnt
        if [ "$backend" = fuse ]; then wait "$server"; fi
        blockdev --setro "$device"
        printf '3\n' > /proc/sys/vm/drop_caches
        btrfs inspect-internal dump-super "$device" > /super
        grep '^log_root[[:space:]]*0$' /super
        btrfs check --readonly --check-data-csum "$device"
        mount -t btrfs -o ro,noatime "$device" /mnt
        (cd /mnt && mount-bench verify)
        umount /mnt
    done
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi
case $profile in
    fuse-raid*)
        raid=${profile#fuse-}
        mkfs.btrfs -K -m "$raid" -d "$raid" "$@"
        btrfs device scan "$@"
        mount -t btrfs -o nodiscard /dev/vda /mnt
        awk 'BEGIN {for (i=0; i<65536; i++) printf "%015d\n", i}' > /expected
        cp /expected /mnt/file
        btrfs filesystem df -b /mnt > /df
        units=$(awk -F'[=,]' '/^Data,/ { total += $3 } END { print int(total / 1048576) }' /df)
        [ "$units" -gt 0 ]
        umount /mnt
        case $count in
            2) start_fuse /dev/vdb --member /dev/vda ;;
            3) start_fuse /dev/vdc --member /dev/vda --member /dev/vdb ;;
            4) start_fuse /dev/vdd --member /dev/vdc --member /dev/vda --member /dev/vdb ;;
            *) exit 1 ;;
        esac
        cmp /expected /mnt/file
        dd if=/expected of=/mnt/new bs=262144 conv=fsync
        printf 'across stripe' | dd of=/mnt/file bs=1 seek=65531 conv=notrunc,fsync
        printf 'across stripe' | dd of=/expected bs=1 seek=65531 conv=notrunc
        cmp /expected /mnt/file
        mv /mnt/file /mnt/edited
        case $raid in
            raid5|raid6)
                if [ -f /grow-parity ]; then
                    dd if=/dev/zero of=/mnt/grown bs=1048576 count="$units" conv=fsync
                fi ;;
            *) fallocate -l "$((units * 1048576))" /mnt/grown ;;
        esac
        if [ -f /mnt/grown ]; then
            dd if=/expected of=/mnt/grown bs=1048576 seek="$units" conv=notrunc,fsync
            printf 'GROWN %s beyond %s MiB\n' "$raid" "$units"
        fi
        umount /mnt
        wait "$server"
        for device in "$@"; do
            blockdev --setro "$device"
            btrfs inspect-internal dump-super -a "$device" > /super
            grep '^log_root[[:space:]]*0$' /super
            awk '$1 == "generation" { print $2 }' /super >> /generations
        done
        [ "$(sort -u /generations | wc -l)" = 1 ]
        if [ "$raid" != raid0 ]; then
            # For RAID10, take opposite copies from the two mirrored pairs.
            case $raid in
                raid1|raid1c3|raid1c4) btrfs-fuse --degraded /dev/vda /mnt & ;;
                raid10) btrfs-fuse --degraded /dev/vda /mnt --member /dev/vdd & ;;
                raid5|raid6) btrfs-fuse --degraded /dev/vda /mnt --member /dev/vdb & ;;
            esac
            await_mount "$!"
            cmp /expected /mnt/edited
            if [ -f /mnt/grown ]; then
                dd if=/mnt/grown of=/tail bs=1048576 skip="$units"
                cmp /expected /tail
            fi
            if touch /mnt/forbidden; then exit 1; fi
            umount /mnt
            wait "$server"
            printf 'DEGRADED %s\n' "$raid"
        fi
        btrfs device scan "$@"
        btrfs check --readonly --check-data-csum /dev/vda
        mount -t btrfs -o ro,noatime /dev/vda /mnt
        cmp /expected /mnt/edited
        if [ -f /grow-parity ] || { [ "$raid" != raid5 ] && [ "$raid" != raid6 ]; }; then
            dd if=/mnt/grown of=/tail bs=1048576 skip="$units"
            cmp /expected /tail
        fi
        awk 'BEGIN {for (i=0; i<65536; i++) printf "%015d\n", i}' > /original
        cmp /original /mnt/new
        # glibc loads the unwinder by name when scrub cancels its progress thread.
        unwinder=$(find /nix/store -name libgcc_s.so.1 | head -n 1)
        LD_PRELOAD="$unwinder" btrfs scrub start -B -r /mnt
        umount /mnt
        printf 'VERIFIED %s\n' "$profile"
        exit 0 ;;
esac
case $profile in
    # A native zoned namespace with 4 MiB zones, the smallest that Btrfs takes.
    # Its superblock log wraps after 1,024 commits.
    fuse-zoned)
        [ "$count" = 1 ] && [ "$(cat /sys/block/nvme0n1/queue/zoned)" = host-managed ] || exit 1
        mkfs.btrfs -K /dev/vda
        mount -t btrfs -o noatime /dev/vda /mnt
        yes 'native zoned file' | head -c 3000000 > /expected
        cp /expected /mnt/data
        btrfs subvolume snapshot -r /mnt /mnt/saved
        printf 'changed' | dd of=/mnt/data conv=notrunc bs=1 seek=65534
        cp /mnt/data /changed
        check_reader() {
            umount /mnt
            btrfs-fuse /dev/vda /mnt &
            await_mount "$!"
            cmp /changed /mnt/data
            cmp /expected /mnt/saved/data
            [ "$(cat /mnt/counter)" = "$1" ]
            umount /mnt
            wait "$server"
            printf 'READ after commit %s\n' "$1"
            mount -t btrfs -o noatime /dev/vda /mnt
        }
        commit=0
        # Stop with one zone in use, both full, and after the first is reused.
        for stop in 5 1030 2100; do
            while [ "$commit" -lt "$stop" ]; do
                commit=$((commit + 1))
                echo "$commit" > /mnt/counter
                btrfs filesystem sync /mnt
            done
            check_reader "$commit"
        done
        umount /mnt
        blkzone report /dev/vda > /before
        if btrfs-fuse --write /dev/nvme0n1 /mnt 2> /refused; then exit 1; fi
        cat /refused
        grep 'unsupported' /refused
        blkzone report /dev/vda | cmp /before -
        btrfs check --readonly --check-data-csum /dev/vda
        printf 'VERIFIED %s\n' "$profile"
        exit 0 ;;
    # Sets whose membership the driver changed. Linux must accept every copy
    # of the new device map, not just the data it locates.
    member-*)
        options=nodiscard
        case $profile in
            member-survivor-*) options=nodiscard,degraded ;;
        esac
        check_set() {
            # btrfs-progs reads an absent RAID5/6 lane as zeros, even on an
            # array that was never written degraded. The kernel rebuilds it.
            case $profile in
                member-survivor-raid[56]) ;;
                *) btrfs check --readonly --check-data-csum /dev/vda ;;
            esac
        }
        for device in "$@"; do
            btrfs inspect-internal dump-super -fa "$device" > /super
            if [ "$options" = nodiscard ]; then
                grep "^num_devices[[:space:]]*$count$" /super
            fi
            awk '$1 == "generation" { print $2 }' /super >> /generations
        done
        [ "$(sort -u /generations | wc -l)" = 1 ]
        btrfs device scan "$@"
        check_set
        mount -t btrfs -o "$options" /dev/vda /mnt
        awk 'BEGIN {for (i=0; i<197376; i++) printf "%015d\n", i}' > /expected
        head -c 3158016 /mnt/live | cmp /expected -
        head -c 3158016 /mnt/frozen/live | cmp /expected -
        if [ -f /mnt/alone ]; then cmp /expected /mnt/alone; fi
        unwinder=$(find /nix/store -name libgcc_s.so.1 | head -n 1)
        LD_PRELOAD="$unwinder" btrfs scrub start -B -r /mnt
        cp /expected /mnt/after
        sync
        btrfs device stats -c /mnt
        umount /mnt
        check_set
        printf 'VERIFIED %s\n' "$profile"
        exit 0 ;;
esac
if [ "$profile" = fuse-subvolume ]; then
    [ "$count" = 1 ] && [ -c /dev/fuse ] || exit 1
    mkfs.btrfs -K -s 4096 -n 4096 -O ^skinny-metadata -d single -m dup /dev/vda
    mount -t btrfs -o nodiscard /dev/vda /mnt
    mkdir /mnt/deep
    for i in $(seq 1 320); do
        printf '%01800d' "$i" > "/mnt/deep/$i"
    done
    btrfs subvolume create /mnt/source
    yes 'snapshot bytes' | head -c 131072 > /original
    cp /original /mnt/source/data
    mkdir /mnt/source/files
    for i in $(seq 1 330); do
        printf '%01200d' "$i" > "/mnt/source/files/$i"
    done
    cp /original /mnt/source/other
    fallocate -l 65536 /mnt/source/reservation
    sync
    printf 'first' | dd of=/mnt/source/reservation seek=8190 bs=1 conv=notrunc,fsync
    cp /mnt/source/reservation /reserved
    btrfs subvolume snapshot -r /mnt/source /mnt/protected
    btrfs subvolume snapshot /mnt/source /mnt/branch
    # Force a COW of the leaf holding the source's file extent item.
    dd if=/original of=/mnt/source/data bs=131072 conv=notrunc,fsync
    branch=$(btrfs inspect-internal rootid /mnt/branch)
    protected=$(btrfs inspect-internal rootid /mnt/protected)
    btrfs subvolume set-default "$branch" /mnt
    umount /mnt
    btrfs inspect-internal dump-tree -t extent /dev/vda > /before
    grep -m1 'shared block backref parent' /before
    grep -m1 'shared data backref parent' /before
    if btrfs-fuse --write /dev/vda /mnt "$protected"; then exit 1; fi
    start_fuse /dev/vda
    cmp /original /mnt/data
    printf 'private' > /mnt/files/309
    cmp /reserved /mnt/reservation
    printf 'branch' | dd of=/mnt/reservation seek=32767 bs=1 conv=notrunc,fsync
    printf 'edited' | dd of=/mnt/data bs=1 seek=4094 conv=notrunc,fsync
    printf branch > /mnt/name
    umount /mnt
    wait "$server"
    start_fuse /dev/vda 5
    printf 'changed' > /mnt/deep/170
    printf top > /mnt/name
    cmp /original /mnt/source/data
    cmp /original /mnt/protected/data
    [ "$(cat /mnt/branch/name)" = branch ]
    umount /mnt
    wait "$server"
    btrfs-conformance guest-snapshots
    btrfs inspect-internal dump-tree /dev/vda > /orphan
    grep 'ORPHAN_ITEM' /orphan
    btrfs check --readonly --check-data-csum /dev/vda
    btrfs inspect-internal dump-tree -t 5 /dev/vda > /tree
    grep '^node .* level 2 ' /tree
    mount -t btrfs -o nodiscard,noatime,subvolid=5,nodev /dev/vda /mnt
    btrfs filesystem sync /mnt
    btrfs qgroup show --raw -re /mnt > /qgroups
    grep '^1/42 .*4194304' /qgroups
    btrfs quota rescan -w /mnt
    btrfs filesystem sync /mnt
    btrfs qgroup show --raw -re /mnt > /rescanned
    cmp /qgroups /rescanned
    stat -c '%n %F %t:%T' /mnt/fifo /mnt/socket /mnt/character /mnt/block
    [ -p /mnt/fifo ] && [ -S /mnt/socket ] || exit 1
    [ -c /mnt/character ] && [ -b /mnt/block ] || exit 1
    [ "$(stat -c %t:%T /mnt/character)" = 1ff:1001 ]
    [ "$(stat -c %t:%T /mnt/block)" = 1ff:1002 ]
    cmp /original /mnt/protected/other
    [ "$(cat /mnt/branch/files/309)" = private ]
    [ "$(cat /mnt/protected/files/309)" = "$(printf '%01200d' 309)" ]
    cmp /mnt/source/files/309 /mnt/protected/files/309
    cmp /reserved /mnt/source/reservation
    cmp /reserved /mnt/protected/reservation
    printf 'branch' | dd of=/reserved seek=32767 bs=1 conv=notrunc
    cmp /reserved /mnt/branch/reservation
    cmp /original /mnt/branch/other
    cmp /original /mnt/source/other
    [ "$(cat /mnt/deep/170)" = changed ]
    [ "$(cat /mnt/deep/320)" = "$(printf '%01800d' 320)" ]
    [ ! -e /mnt/rust ]
    btrfs subvolume show /mnt/frozen
    btrfs property get /mnt/frozen ro | grep -q '^ro=true$'
    cmp /original /mnt/frozen/data
    dd if=/original of=/piece bs=4096 skip=4 count=16
    cmp /piece /mnt/frozen/piece
    [ "$(cat /mnt/name)" = top ]
    cmp /original /mnt/source/data
    cmp /original /mnt/protected/data
    printf 'edited' | dd of=/original bs=1 seek=4094 conv=notrunc
    cmp /original /mnt/branch/data
    cmp /original /mnt/default/data
    btrfs subvolume snapshot /mnt/frozen /mnt/thawed
    btrfs subvolume delete /mnt/frozen
    btrfs subvolume sync /mnt
    # Linux can mark ancestor totals inconsistent when it drops a child.
    btrfs quota rescan -w /mnt
    umount /mnt
    mount -t btrfs -o nodiscard,noatime /dev/vda /mnt
    cmp /original /mnt/data
    [ ! -e /mnt/temporary ]
    printf 'Linux' >> /mnt/data
    cmp /piece /mnt/piece
    printf 'private' | dd of=/mnt/piece bs=1 seek=4096 conv=notrunc,fsync
    umount /mnt
    blockdev --setro /dev/vda
    btrfs inspect-internal dump-tree /dev/vda > /after
    if grep -E 'ORPHAN_ITEM|flags .*INCONSISTENT' /after; then exit 1; fi
    btrfs check --readonly --check-data-csum /dev/vda
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi
if [ "$profile" = fuse-write ] || [ "$profile" = fuse-mixed ] || [ "$profile" = fuse-nocache ]; then
    [ "$count" = 1 ] && [ -c /dev/fuse ] || exit 1
    mkdir /busy
    options=nodiscard
    if [ "$profile" = fuse-mixed ]; then
        mkfs.btrfs -K -M -s 4096 -n 4096 -d single -m single /dev/vda
    elif [ "$profile" = fuse-nocache ]; then
        mkfs.btrfs -K -O ^no-holes,^free-space-tree,^block-group-tree -d single -m dup /dev/vda
        options=nodiscard,nospace_cache
    else
        mkfs.btrfs -K -d single -m dup /dev/vda
    fi
    mount -t btrfs -o "$options" /dev/vda /busy
    printf 'original' > /busy/file
    ln /busy/file /busy/alias
    if [ "$profile" = fuse-mixed ]; then
        btrfs-conformance guest-reflinks
        mkdir /busy/aliases
        for i in $(seq 1 32); do ln /busy/file "/busy/aliases/$(printf '%0180d' "$i")"; done
    fi
    fallocate -l 16384 /busy/reserved
    if [ "$profile" = fuse-nocache ]; then
        truncate -s 1234567 /busy/gap
        touch /busy/hidden
        fallocate -o 1048576 -l 8192 /busy/hidden
    fi
    if [ "$profile" = fuse-write ]; then
        touch /busy/journal
        chattr +C /busy/journal
        dd if=/dev/urandom of=/journal bs=131072 count=1
        dd if=/journal of=/busy/journal bs=131072 conv=fsync
        mkdir /busy/additions
        printf 'locked' > /busy/immutable
        printf 'start' > /busy/append
        chattr +i /busy/immutable
        chattr +a /busy/append /busy/additions
        mkdir /busy/fragmented
        for i in $(seq 1 128); do
            dd if=/dev/zero of="/busy/fragmented/$i" bs=4096 count=1 conv=fsync 2>/dev/null
        done
        sync
        for i in $(seq 1 2 127); do rm "/busy/fragmented/$i"; done
    fi
    awk 'BEGIN {for (i=0; i<8192; i++) printf "%015d\n", i}' > /slices
    dd if=/slices of=/busy/sliced bs=131072 conv=fsync
    printf 'Linux' | dd of=/busy/sliced bs=1 seek=40960 conv=notrunc,fsync
    printf 'Linux' | dd of=/slices bs=1 seek=40960 conv=notrunc
    mkdir /busy/inherit
    chattr +dASD /busy/inherit
    btrfs property set /busy/inherit compression zlib
    touch /busy/compressed
    chattr +c /busy/compressed
    for codec in zstd lzo; do
        touch "/busy/$codec"
        btrfs property set "/busy/$codec" compression "$codec"
        dd if=/dev/zero of="/busy/$codec" bs=131072 count=1 conv=fsync
    done
    if btrfs-fuse --write /dev/vda /mnt; then exit 1; fi
    umount /busy
    if [ "$profile" = fuse-write ]; then
        btrfs inspect-internal dump-tree -t free-space /dev/vda > /space
        grep 'FREE_SPACE_BITMAP' /space
    fi
    if [ "$profile" = fuse-mixed ]; then
        btrfs inspect-internal dump-tree -t extent /dev/vda > /backrefs
        grep -m1 ' EXTENT_DATA_REF ' /backrefs
    fi
    btrfs inspect-internal dump-tree -t chunk /dev/vda > /oldchunks
    # These profiles set +S and fuse-write appends to an append-only inode.
    if [ "$profile" = fuse-write ]; then
        discarded() { awk '{print $14}' /sys/block/vda/stat; }
        before=$(discarded)
        start_fuse /dev/vda --buffered --trim --discard
        [ "$(discarded)" -gt "$before" ]
        dd if=/dev/zero of=/mnt/trim-me bs=65536 count=1 conv=fsync
        before=$(discarded)
        rm /mnt/trim-me
        # Discard follows the commit that frees the blocks.
        sync /mnt
        [ "$(discarded)" -gt "$before" ]
    else
        start_fuse /dev/vda --buffered
    fi
    if [ "$profile" = fuse-write ]; then
        lsattr -d /mnt/journal | grep -q 'C'
        cmp /journal /mnt/journal
        if (printf 'forbidden' >> /mnt/journal); then exit 1; fi
        btrfs filesystem label /mnt 'mounted-label'
        [ "$(btrfs filesystem label /mnt)" = mounted-label ]
        if (printf 'forbidden' > /mnt/append); then exit 1; fi
        if (printf 'forbidden' >> /mnt/immutable); then exit 1; fi
        printf 'end' >> /mnt/append
        printf 'added' > /mnt/additions/file
        if rm /mnt/additions/file; then exit 1; fi
        if mv /mnt/immutable /mnt/other; then exit 1; fi
        printf 'bitmap' > /mnt/fragmented/2
        rm /mnt/fragmented/4
    fi
    if [ "$profile" = fuse-nocache ]; then
        printf 'gap' | dd of=/mnt/gap bs=1 seek=65535 conv=notrunc,fsync
        printf 'edge' | dd of=/mnt/hidden bs=1 seek=1048574 conv=notrunc,fsync
    fi
    cmp /slices /mnt/sliced
    printf 'Rust' | dd of=/mnt/sliced bs=1 seek=53248 conv=notrunc,fsync
    printf 'Rust' | dd of=/slices bs=1 seek=53248 conv=notrunc
    [ "$(cat /mnt/file)" = original ]
    printf 'updated' > /mnt/file
    printf ' data' >> /mnt/alias
    [ "$(cat /mnt/file)" = 'updated data' ]
    if [ "$profile" = fuse-mixed ]; then
        [ "$(cat "/mnt/aliases/$(printf '%0180d' 32)")" = 'updated data' ]
        rm /mnt/reflinks/0
        printf 'private' > /mnt/reflinks/199
        rm "/mnt/aliases/$(printf '%0180d' 30)"
        ln /mnt/file "/mnt/aliases/$(printf '%0180d' 33)"
    fi
    truncate -s 8193 /mnt/file
    printf X | dd of=/mnt/alias bs=1 seek=8192 conv=notrunc,fsync
    fallocate -l 32768 /mnt/reserved
    printf 'partial' | dd of=/mnt/reserved bs=1 seek=8190 conv=notrunc,fsync
    mkdir /mnt/work
    printf 'head' > /mnt/work/draft
    printf 'tail' | dd of=/mnt/work/draft bs=1 seek=16777216 conv=notrunc,fsync
    ln /mnt/work/draft /mnt/copy
    mv /mnt/work/draft /mnt/saved
    chown 120:121 /mnt/saved
    setfacl -m u:122:rw- /mnt/saved
    chmod 640 /mnt/saved
    rmdir /mnt/work
    lsattr -d /mnt/inherit | grep -q 'SD.*dAc'
    chattr +dAS /mnt/reserved
    mkdir /mnt/flags
    chattr +Dc /mnt/flags
    printf 'child' > /mnt/flags/child
    setfacl -m d:u::rwx,d:g::---,d:o::---,d:m::rwx,d:u:123:rw- /mnt/inherit
    (
        umask 077
        mkdir /mnt/inherit/sub
        printf inherited > /mnt/inherit/sub/file
        setfacl -k /mnt/inherit
        setfattr -n btrfs.compression -v none /mnt/inherit
        printf masked > /mnt/inherit/regular
    )
    ln -s saved /mnt/symlink
    yes 'compressible' | head -c 262144 > /pattern
    for file in compressed zstd lzo; do
        dd if=/pattern of="/mnt/$file" bs=131072 conv=fsync
    done
    yes 'grow beyond the initial data group' | head -c 10485760 > /grown
    dd if=/grown of=/mnt/grown bs=1048576 conv=fsync
    umount /mnt
    wait "$server"
    btrfs inspect-internal dump-tree -t chunk /dev/vda > /newchunks
    [ "$(grep -c ' CHUNK_ITEM ' /newchunks)" -gt "$(grep -c ' CHUNK_ITEM ' /oldchunks)" ]
    btrfs check --readonly --check-data-csum /dev/vda
    mount -t btrfs -o "$options,noatime" /dev/vda /mnt
    cmp /grown /mnt/grown
    if [ "$profile" = fuse-mixed ]; then
        cmp /mnt/reflinks/source /mnt/reflinks/198
        [ "$(cat /mnt/reflinks/199)" = private ]
        [ ! -e /mnt/reflinks/0 ]
        rm /mnt/reflinks/198
        printf 'Linux' > /mnt/reflinks/1
    fi
    printf 'Linux' >> /mnt/grown
    printf 'Linux' >> /grown
    umount /mnt
    blockdev --setro /dev/vda
    btrfs check --readonly --check-data-csum /dev/vda
    btrfs inspect-internal dump-tree -t fs /dev/vda > /tree
    grep 'extent compression 1 (zlib)' /tree
    grep 'extent compression 3 (zstd)' /tree
    grep 'extent compression 2 (lzo)' /tree
    mount -t btrfs -o ro,noatime /dev/vda /mnt
    cmp /slices /mnt/sliced
    cmp /grown /mnt/grown
    if [ "$profile" = fuse-nocache ]; then
        truncate -s 1234567 /gap
        printf 'gap' | dd of=/gap bs=1 seek=65535 conv=notrunc
        cmp /gap /mnt/gap
        [ "$(stat -c %b /mnt/gap)" = 16 ]
        truncate -s 1056768 /hidden
        printf 'edge' | dd of=/hidden bs=1 seek=1048574 conv=notrunc
        cmp /hidden /mnt/hidden
    fi
    if [ "$profile" = fuse-write ]; then
        [ "$(cat /mnt/fragmented/2)" = bitmap ]
        [ ! -e /mnt/fragmented/4 ]
        [ "$(stat -c %s /mnt/fragmented/128)" = 4096 ]
    fi
    cmp /pattern /mnt/compressed
    cmp /pattern /mnt/zstd
    cmp /pattern /mnt/lzo
    truncate -s 32768 /expected
    printf 'partial' | dd of=/expected bs=1 seek=8190 conv=notrunc
    cmp /expected /mnt/reserved
    [ "$(stat -c %b /mnt/reserved)" = 64 ]
    printf 'updated data' > /expected
    truncate -s 8192 /expected
    printf X >> /expected
    cmp /expected /mnt/file
    cmp /expected /mnt/alias
    if [ "$profile" = fuse-mixed ]; then
        cmp /expected "/mnt/aliases/$(printf '%0180d' 33)"
        [ "$(stat -c %h /mnt/file)" = 34 ]
    fi
    printf 'head' > /expected
    truncate -s 16777216 /expected
    printf 'tail' >> /expected
    cmp /expected /mnt/saved
    cmp /expected /mnt/copy
    cmp /expected /mnt/symlink
    [ "$(stat -c %h /mnt/saved)" = 2 ]
    [ "$(stat -c %u:%g:%a /mnt/saved)" = 120:121:640 ]
    getfacl -cnE /mnt/saved > /access
    grep '^user:122:rw-$' /access
    grep '^mask::r--$' /access
    if [ "$profile" = fuse-write ]; then
        [ "$(btrfs filesystem label /mnt)" = mounted-label ]
        [ "$(cat /mnt/immutable)" = locked ]
        [ "$(cat /mnt/append)" = startend ]
        [ "$(cat /mnt/additions/file)" = added ]
        cmp /journal /mnt/journal
        lsattr -d /mnt/journal | grep -q 'C'
        lsattr -d /mnt/immutable | grep -q '^[-]*i'
        lsattr -d /mnt/append | grep -q '^[-]*a'
    fi
    lsattr -d /mnt/reserved | grep -q 'S.*dA'
    lsattr -d /mnt/flags | grep -q 'D.*c'
    btrfs property get /mnt/flags/child compression | grep -q '^compression=zlib$'
    lsattr -d /mnt/inherit | grep -q 'SD.*dA'
    btrfs property get /mnt/inherit compression | grep -q '^compression=none$'
    btrfs property get /mnt/inherit/sub compression | grep -q '^compression=zlib$'
    btrfs property get /mnt/inherit/sub/file compression | grep -q '^compression=zlib$'
    [ -z "$(btrfs property get /mnt/inherit/regular compression)" ]
    [ "$(stat -c %a /mnt/inherit/sub/file)" = 660 ]
    [ "$(stat -c %a /mnt/inherit/regular)" = 600 ]
    getfacl -cnE /mnt/inherit/sub > /access
    grep '^default:user:123:rw-$' /access
    getfacl -cnE /mnt/inherit/sub/file > /access
    grep '^user:123:rw-$' /access
    [ "$(stat -c %b /mnt/saved)" = 16 ]
    [ ! -e /mnt/work ]
    umount /mnt
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi
quota_mode=${profile#fuse-}
if [ "$quota_mode" = quota ] || [ "$quota_mode" = squota ]; then
    mkfs.btrfs -K -L "$profile" -d single -m dup /dev/vda
    mount -t btrfs -o nodiscard,noatime /dev/vda /mnt
    if [ "$quota_mode" = squota ]; then
        if [ "$profile" = fuse-squota ]; then
            dd if=/dev/zero of=/mnt/before bs=65536 count=1 conv=fsync
            btrfs filesystem sync /mnt
        fi
        btrfs quota enable --simple /mnt
    else
        btrfs quota enable /mnt
        btrfs quota rescan -W /mnt
    fi
    btrfs subvolume create /mnt/source
    dd if=/dev/zero of=/mnt/source/shared bs=131072 count=2 conv=fsync
    btrfs subvolume snapshot /mnt/source /mnt/branch
    dd if=/dev/zero of=/mnt/branch/private bs=4096 count=2 conv=fsync
    btrfs subvolume create /mnt/limited
    btrfs qgroup limit 1M /mnt/limited
    btrfs qgroup limit -e 512K /mnt/limited
    if [ "$profile" != "$quota_mode" ]; then
        touch /mnt/branch/compressed
        chattr +c /mnt/branch/compressed
    fi
    if [ "$quota_mode" != squota ]; then
        btrfs qgroup create 1/7 /mnt
        btrfs qgroup assign --no-rescan 0/256 1/7 /mnt
        btrfs qgroup assign --no-rescan 0/257 1/7 /mnt
        btrfs qgroup limit 4M 1/7 /mnt
        btrfs quota rescan -w /mnt
    fi
    btrfs filesystem sync /mnt
    btrfs qgroup show --raw -pcre /mnt
    umount /mnt
    btrfs check --readonly --check-data-csum /dev/vda
    btrfs inspect-internal dump-tree -t quota /dev/vda
    if [ "$profile" != "$quota_mode" ]; then
        start_fuse /dev/vda 258
        touch /mnt/reserved
        if fallocate -l 524288 /mnt/reserved; then exit 1; fi
        [ "$(stat -c %s /mnt/reserved)" = 0 ]
        fallocate -l 131072 /mnt/reserved
        umount /mnt
        wait "$server"
        start_fuse /dev/vda 257
        printf 'diverged' | dd of=/mnt/shared bs=1 seek=4096 conv=notrunc,fsync
        dd if=/dev/zero of=/mnt/compressed bs=131072 count=1 conv=fsync
        umount /mnt
        wait "$server"
        if [ "$quota_mode" = squota ]; then
            start_fuse /dev/vda 256
            rm /mnt/shared
            umount /mnt
            wait "$server"
        fi
        btrfs check --readonly --check-data-csum /dev/vda
        mount -t btrfs -o nodiscard,noatime /dev/vda /mnt
        btrfs qgroup show --raw -re /mnt > /before
        cat /before
        [ "$(stat -c %s /mnt/limited/reserved)" = 131072 ]
        [ "$(dd if=/mnt/branch/shared bs=1 skip=4096 count=8 2>/dev/null)" = diverged ]
        if [ "$quota_mode" = squota ]; then
            # The deleted source file still owns the shared allocation. Its
            # charge disappears only after Linux removes the last reference.
            [ "$(awk '$1 == "0/256" { print $2 }' /before)" = 278528 ]
            btrfs subvolume delete /mnt/source
            btrfs subvolume sync /mnt
            btrfs filesystem sync /mnt
            btrfs qgroup show --raw -re /mnt > /holders
            [ "$(awk '$1 == "0/256" { print $2 }' /holders)" = 262144 ]
            umount /mnt
            start_fuse /dev/vda 257
            printf 'changed' > /mnt/private
            umount /mnt
            wait "$server"
            mount -t btrfs -o nodiscard,noatime /dev/vda /mnt
            rm /mnt/branch/shared
        else
            btrfs quota rescan -w /mnt
        fi
        btrfs filesystem sync /mnt
        btrfs qgroup show --raw -re /mnt > /after
        if [ "$quota_mode" = squota ]; then
            [ "$(awk '$1 == "0/256" { print $2 }' /after)" = 0 ]
        else
            cmp /before /after
        fi
        umount /mnt
        btrfs check --readonly --check-data-csum /dev/vda
        if [ "$quota_mode" = squota ]; then
            btrfs-conformance guest-simple-quotas
            btrfs check --readonly --check-data-csum /dev/vda
            mount -t btrfs -o nodiscard,noatime /dev/vda /mnt
            btrfs qgroup show --raw -re /mnt > /enabled
            cat /enabled
            [ "$(awk '$1 == "0/5" { print $2 }' /enabled)" = 32768 ]
            [ "$(awk '$1 == "0/258" { print $2 }' /enabled)" = 0 ]
            rm /mnt/charged
            btrfs filesystem sync /mnt
            btrfs qgroup show --raw -re /mnt > /released
            [ "$(awk '$1 == "0/5" { print $2 }' /released)" = 16384 ]
            umount /mnt
            btrfs check --readonly --check-data-csum /dev/vda
        fi
    fi
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi
if [ "$profile" = legacy ]; then
    mkfs.btrfs -K -L "$profile" -n 4096 -O ^skinny-metadata -d single -m dup "$@"
elif [ "$profile" = fuzz-explicit ]; then
    mkfs.btrfs -K -L "$profile" -O ^no-holes,^block-group-tree -d single -m dup "$@"
elif [ "$profile" = fuzz-mixed ]; then
    mkfs.btrfs -K -L "$profile" -M -n 4096 -s 4096 -m dup -d dup "$@"
elif [ "$count" = 1 ]; then
    mkfs.btrfs -K -L "$profile" -d single -m dup "$@"
else
    mkfs.btrfs -K -L "$profile" -d "$profile" -m "$profile" "$@"
    btrfs device scan "$@"
fi
if [ -n "$seed" ]; then
    printf 'FUZZ profile=%s seed=%s steps=%s\n' "$profile" "$seed" "$steps"
    options=nodiscard
    if [ "$profile" = fuzz-zstd ] || [ "$profile" = fuzz-zlib ]; then
        options=nodiscard,compress-force=${profile#fuzz-}
    elif [ -n "$writer" ]; then
        truncate -s 256M /tmp/work.img
        if [ "$profile" = fuzz-mixed ]; then
            mkfs.btrfs -K -M -n 4096 -s 4096 -m dup -d dup /tmp/work.img
        elif [ "$profile" = fuzz-explicit ]; then
            mkfs.btrfs -K -O ^no-holes,^block-group-tree -d single -m dup /tmp/work.img
        else
            mkfs.btrfs -K -d single -m dup /tmp/work.img
        fi
    fi
    mount -t btrfs -o "$options" /dev/vda /mnt
    status=0
    btrfs-conformance fuzz-populate "$seed" "$steps" || status=$?
    sync
    umount /mnt
    if [ -n "$writer" ]; then
        # Keep the driver's image, not the independently populated oracle,
        # on the private virtual disk for remount and failure reproduction.
        dd if=/tmp/work.img of=/dev/vda bs=1M conv=fsync
        rm /tmp/work.img
    fi
    [ "$status" = 0 ] || exit "$status"
    blockdev --setro /dev/vda
    [ "$(blockdev --getro /dev/vda)" = 1 ]
    btrfs inspect-internal dump-super /dev/vda > /super
    grep '^log_root[[:space:]]*0$' /super
    btrfs check --readonly --check-data-csum /dev/vda
    mount -t btrfs -o ro,noatime /dev/vda /mnt
    btrfs-conformance compare-mount /dev/vda /mnt "$seed" || status=$?
    umount /mnt
    [ "$status" = 0 ] || exit "$status"
    printf 'VERIFIED %s\n' "$profile"
    exit 0
fi
mount -t btrfs -o nodiscard /dev/vda /mnt
awk 'BEGIN {for (i=0; i<65536; i++) printf "%015d\n", i}' > /payload.bin
printf 'f879b2e770d4e56cb2bdb4ebcc16a7d95ad955923b7845bfc6ce1f8eb525dab8  /payload.bin\n' | sha256sum -c -
if [ "$count" = 1 ]; then
    btrfs subvolume create /mnt/source
    btrfs subvolume create /mnt/source/nested
    printf 'child\n' > /mnt/source/nested/child.txt
    printf 'old\n' > /mnt/source/version.txt
    printf 'acl\n' > /mnt/source/acl.txt
    setfacl -m u:12345:rw-,m::r-- /mnt/source/acl.txt
    getfacl -cnEp /mnt/source/acl.txt > /acl
    grep '^user:12345:rw-$' /acl
    grep '^mask::r--$' /acl
    cp /payload.bin /mnt/source/
    mkdir /mnt/source/files
    for n in $(seq 0 511); do
        printf 'file %s\n' "$n" > "/mnt/source/files/$n"
    done
    btrfs subvolume snapshot -r /mnt/source /mnt/ro
    btrfs subvolume snapshot /mnt/source /mnt/rw
    if [ "$profile" = legacy ]; then
        # Overflow the inline reference area on 4 KiB metadata blocks.
        for n in $(seq 1 150); do
            btrfs subvolume snapshot -r /mnt/source "/mnt/copy$n" >/dev/null
        done
    fi
    printf 'new\n' > /mnt/source/version.txt
    printf 'branch\n' > /mnt/rw/branch.txt
    btrfs subvolume list -qu /mnt
    btrfs subvolume list -r /mnt > /readonly
    grep '^ID 258 .* path ro$' /readonly
    for path in /mnt/ro/nested /mnt/rw/nested; do
        stat -c '%n inode %i' "$path"
        [ "$(stat -c %i "$path")" = 2 ]
        [ ! -e "$path/child.txt" ]
    done
    if [ "$profile" = deleted ] || [ "$profile" = legacy ]; then
        btrfs subvolume delete -c /mnt/source/nested /mnt/source
        btrfs subvolume sync /mnt 256 257
    fi
else
    printf 'hello\n' > /mnt/hello.txt
    cp /payload.bin /mnt/
fi
sync
umount /mnt
devid=0
for member in "$@"; do
    devid=$((devid + 1))
    btrfs inspect-internal dump-super "$member" > /super
    grep "^dev_item\.devid[[:space:]]*$devid$" /super
    grep '^log_root[[:space:]]*0$' /super
done
btrfs check --readonly --check-data-csum /dev/vda
if [ "$count" = 1 ]; then
    if [ "$profile" = snapshot ]; then
        mkdir /tmp/source
        btrfs restore -r 256 /dev/vda /tmp/source
        printf 'new\n' | cmp - /tmp/source/version.txt
        printf 'child\n' | cmp - /tmp/source/nested/child.txt
        cmp /payload.bin /tmp/source/payload.bin
    fi
    if [ "$profile" = legacy ]; then
        btrfs inspect-internal dump-tree --noscan -t 2 /dev/vda > /tree
        grep -q 'item .* TREE_BLOCK_REF 409) .*itemsize 0$' /tree
    fi
    for id in 258 259; do
        btrfs inspect-internal dump-tree --noscan -t "$id" /dev/vda > /tree
        grep -q '^node .* level [1-9]' /tree
        grep -q '^leaf .* items .* owner 256$' /tree
        grep -q 'name: system.posix_acl_access$' /tree
        mkdir "/tmp/$id"
        # restore follows nested's copied directory item even without a root ref.
        btrfs restore -r "$id" --path-regex '^/(|acl\.txt|version\.txt|payload\.bin|branch\.txt|files(|/.*))$' \
            /dev/vda "/tmp/$id"
        cmp /payload.bin "/tmp/$id/payload.bin"
        printf 'old\n' | cmp - "/tmp/$id/version.txt"
        printf 'acl\n' | cmp - "/tmp/$id/acl.txt"
        printf 'file 511\n' | cmp - "/tmp/$id/files/511"
    done
    printf 'branch\n' | cmp - /tmp/259/branch.txt
else
    btrfs inspect-internal dump-tree --noscan -t 3 "$@" > /chunks
    raid=$(printf '%s' "$profile" | tr '[:lower:]' '[:upper:]')
    for kind in SYSTEM METADATA DATA; do
        grep "stripe_len 65536 type $kind|$raid$" /chunks
    done
    btrfs restore /dev/vda /tmp
    printf 'hello\n' | cmp - /tmp/hello.txt
    cmp /payload.bin /tmp/payload.bin
fi
if [ -x /bin/btrfs-conformance ]; then
    btrfs-conformance check-members "$@"
fi
printf 'VERIFIED %s\n' "$profile"
