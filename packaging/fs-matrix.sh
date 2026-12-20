#!/usr/bin/env bash
# Runs the file operation tests on real filesystems inside a throwaway Fedora VM (KVM + qemu), where
# we're real root and can format and mount them: ext4, XFS, btrfs, F2FS, FAT, exFAT, NTFS and NFS.
# Everyday operations run on each one as root and as a normal user; the attack suite runs on the
# POSIX ones. Needs qemu-system-x86_64, /dev/kvm and xorriso. The image is cached in ~/.cache/bloatmap-vm.
#   packaging/fs-matrix.sh
set -euo pipefail

if [ "${1:-}" = inside ]; then # in the VM, as root
    FS=${FS:-ext4 xfs btrfs f2fs vfat exfat ntfs3 nfs}
    dnf -y -q install dosfstools exfatprogs xfsprogs btrfs-progs f2fs-tools ntfsprogs nfs-utils util-linux >/dev/null
    id alice >/dev/null 2>&1 || useradd -u 1000 alice
    a=$(id -u alice)
    mkdir -p /srv/nfs && chmod 1777 /srv/nfs
    echo "/srv/nfs 127.0.0.1(rw,sync,root_squash,no_subtree_check,fsid=1)" > /etc/exports
    # nfsdctl in recent nfs-utils can leave the server half started; bring it up the classic way.
    systemctl start nfs-server 2>/dev/null; rpc.nfsd 0; systemctl start rpcbind nfs-mountd; exportfs -ra; rpc.nfsd 8 2>/dev/null
    fails=0
    mkfs() { # fs image
        case $1 in
            ext4) mkfs.ext4 -q -F "$2" ;; xfs) mkfs.xfs -q -f "$2" ;; btrfs) mkfs.btrfs -q -f "$2" ;;
            f2fs) mkfs.f2fs -q -f "$2" ;; vfat) mkfs.vfat "$2" >/dev/null ;; exfat) mkfs.exfat "$2" >/dev/null ;;
            ntfs3) mkfs.ntfs -Q -F "$2" >/dev/null 2>&1 ;;
        esac
    }
    for fs in $FS; do
        m=/fs/$fs; mkdir -p $m
        if [ $fs = nfs ]; then
            timeout 60 mount -t nfs -o vers=4.2 127.0.0.1:/srv/nfs $m || { echo "== nfs: couldn't mount (test setup problem)"; fails=$((fails+1)); continue; }
        else
            truncate -s 512M /var/tmp/$fs.img; mkfs $fs /var/tmp/$fs.img
            case $fs in # like a desktop (udisks) mounts a stick
                vfat) opts=loop,uid=$a,gid=$a,shortname=mixed,utf8=1,showexec,flush ;;
                exfat|ntfs3) opts=loop,uid=$a,gid=$a,iocharset=utf8 ;; *) opts=loop ;;
            esac
            mount -t $fs -o $opts /var/tmp/$fs.img $m
            if [ $opts = loop ]; then chown alice: $m; fi
        fi
        echo "== $fs ($(findmnt -no FSTYPE,OPTIONS $m | cut -c1-70))"
        for u in root alice; do # the whole normal test suite with its files on this filesystem (it needs hardlinks and symlinks)
            case $fs in vfat|exfat|nfs) continue ;; esac
            d=$m/$u-suite; runuser -u $u -- mkdir -p $d
            if out=$(cd / && timeout 600 runuser -u $u -- env BM_TESTDIR=$d HOME=$(eval echo ~$u) /t --test-threads=1 2>&1); then
                echo "  ok      test suite as $u: $(grep -o '[0-9]* passed' <<<"$out")"
            else echo "  BROKEN  test suite as $u"; fails=$((fails+1)); grep -E 'panicked|^---- |assert' <<<"$out" | head -8 | sed 's/^ */            /'; fi
        done
        if [ $fs = btrfs ]; then
            if out=$(cd / && BM_TESTDIR=$m/snaps /t --ignored --exact ops::attack::btrfs_subvolumes_and_snapshots --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      snapshots and subvolumes"; else echo "  BROKEN  snapshots and subvolumes"; fails=$((fails+1)); fi
            grep -E '^    |assert' <<<"$out" | sed 's/^ */            /'
        fi
        if [ $fs = btrfs ]; then # snapshots in every form, and a rolled-back system running from one
            b=$m/bk; mkdir -p $b; btrfs -q subvolume create $b/vol; echo data > $b/vol/data
            btrfs -q subvolume snapshot $b/vol $b/snapw; btrfs -q subvolume snapshot -r $b/vol $b/snapr
            btrfs -q subvolume snapshot $b/vol $b/live
            dev=$(findmnt -no SOURCE $m | sed "s/\[.*//"); mkdir -p /live /rofstab /bind
            printf '%s /live btrfs subvol=bk/live 0 0\n%s /rofstab btrfs subvol=bk/snapr 0 0\n' $dev $dev >> /etc/fstab
            mount -o subvol=bk/live $dev /live; mount -o subvol=bk/snapr $dev /rofstab; mount --bind $b/snapw /bind
            if out=$(cd / && BM_TESTDIR=$m/snapout BM_SNAPW=$b/snapw BM_SNAPR=$b/snapr BM_LIVE=/live BM_ROFSTAB=/rofstab BM_BIND=/bind \
                    timeout 300 /t --ignored --exact ops::attack::btrfs_snapshots_are_locked --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      snapshots are locked, a rolled-back system isn't"; else echo "  BROKEN  snapshot locking"; fails=$((fails+1)); fi
            grep -E '^    |assert|panicked' <<<"$out" | sed 's/^ */            /' || true
            umount /live /rofstab /bind; sed -i '\#^'"$dev"' /\(live\|rofstab\) #d' /etc/fstab
        fi
        for u in root alice; do
            d=$m/$u-area; runuser -u $u -- mkdir -p $d
            if out=$(cd / && timeout 300 runuser -u $u -- env BM_DIR=$d BM_OTHER=/tmp/other-$u-$fs HOME=$(eval echo ~$u) \
                    /t --ignored --exact ops::attack::everyday_operations_on_this_drive --nocapture --test-threads=1 2>&1) \
               && grep -q '1 passed' <<<"$out"; then echo "  ok      everyday operations as $u"; else echo "  BROKEN  everyday operations as $u"; fails=$((fails+1)); fi
            grep -E 'FAILED|symlink|assertion|panicked' <<<"$out" | grep -v '^test result' | sed 's/^ */            /' || true
            if out=$(cd / && timeout 300 runuser -u $u -- env BM_TESTDIR=$d HOME=$(eval echo ~$u) \
                    /t --ignored --exact ops::attack::features_degrade_honestly --nocapture --test-threads=1 2>&1) \
               && grep -q '1 passed' <<<"$out"; then echo "  ok      duplicates and frees as $u"; else echo "  BROKEN  duplicates and frees as $u"; fails=$((fails+1)); fi
            grep -E '^    (merge|frees|scanned|4 GiB)|assert|panicked' <<<"$out" | sed 's/^ */            /' || true
        done
        umount $m
    done
    for fs in $FS; do # the attack suite
        case $fs in ext4|xfs|btrfs|f2fs) ;; *) continue ;; esac # with /data on a real filesystem
        truncate -s 512M /var/tmp/a-$fs.img; mkfs $fs /var/tmp/a-$fs.img
        echo "== attacks on $fs"
        if DATA_IMG=/var/tmp/a-$fs.img unshare -m --propagation private bash /attack.sh inside > /tmp/a-$fs.log 2>&1; then
            echo "  ok      $(tail -1 /tmp/a-$fs.log)"
        else
            echo "  BROKEN  $(tail -1 /tmp/a-$fs.log)"; grep -A8 BROKEN /tmp/a-$fs.log | sed 's/^ */            /'; fails=$((fails+1))
        fi
    done
    echo "$fails broken"
    exit $((fails > 0))
fi

cd "$(dirname "$0")/.."
cache=${XDG_CACHE_HOME:-$HOME/.cache}/bloatmap-vm
img=$cache/fedora45.qcow2
if [ ! -f "$img" ]; then
    mkdir -p "$cache"
    curl -sSfL -o "$img.part" https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2
    echo "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0  $img.part" | sha256sum -c --quiet
    mv "$img.part" "$img"
fi
bin=$(cargo test --release --no-run --message-format=json 2>/dev/null | sed -n 's/.*"executable":"\([^"]*bloatmap-[^"]*\)".*/\1/p' | tail -1)

w=$(mktemp -d); qpid=
trap '[ -n "$qpid" ] && kill $qpid 2>/dev/null; rm -rf "$w"' EXIT
FS=${FS:-ext4 xfs btrfs f2fs vfat exfat ntfs3 nfs} # or pick some: FS="nfs xfs" packaging/fs-matrix.sh
ssh-keygen -q -t ed25519 -N '' -f "$w/key"
cat > "$w/user-data" <<EOC
#cloud-config
users:
  - name: tester
    uid: 2000
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh_authorized_keys: [$(cat "$w/key.pub")]
EOC
printf 'instance-id: bloatmap-fs\nlocal-hostname: bloatmap-fs\n' > "$w/meta-data"
xorriso -as mkisofs -quiet -o "$w/seed.iso" -V cidata -J -r "$w/user-data" "$w/meta-data"
qemu-img create -q -f qcow2 -F qcow2 -b "$img" "$w/disk.qcow2" 20G # changes go here; the image stays clean
port=$((20000 + RANDOM % 20000))
qemu-system-x86_64 -enable-kvm -cpu host -m 4096 -smp 4 -display none -serial "file:$w/console.log" \
    -drive "file=$w/disk.qcow2,if=virtio" -drive "file=$w/seed.iso,media=cdrom" \
    -nic "user,model=virtio,hostfwd=tcp:127.0.0.1:$port-:22" </dev/null &
qpid=$!
ssh=(ssh -q -p "$port" -i "$w/key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 tester@127.0.0.1)
for i in $(seq 60); do "${ssh[@]}" true 2>/dev/null && break; sleep 3; done
"${ssh[@]}" true || { echo "VM didn't come up; console log:"; tail -20 "$w/console.log"; exit 1; }
"${ssh[@]}" "sudo tee /t >/dev/null && sudo chmod 755 /t" < "$bin"
"${ssh[@]}" "sudo tee /attack.sh >/dev/null" < packaging/attack.sh
"${ssh[@]}" "sudo tee /fs-matrix.sh >/dev/null" < packaging/fs-matrix.sh
echo "VM: $("${ssh[@]}" 'uname -r; grep PRETTY /etc/os-release' | tr '\n' ' ')"
"${ssh[@]}" -o ServerAliveInterval=10 -o ServerAliveCountMax=30 "sudo FS='$FS' bash /fs-matrix.sh inside" || {
    r=$?; echo "-- VM console, last lines:"; tail -25 "$w/console.log"; exit $r; }
