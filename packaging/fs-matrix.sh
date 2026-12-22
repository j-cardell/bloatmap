#!/usr/bin/env bash
# Runs the file operation tests on real filesystems inside a throwaway Fedora VM (KVM + qemu), where
# we're real root and can format and mount them: ext4, XFS, btrfs, F2FS, FAT, exFAT, NTFS, NFS (v4.2 and v3)
# and SMB. The network shares are served by the VM to itself over 127.0.0.1, so nothing leaves it.
# Everyday operations run on each one as root and as a normal user, and so does the attack suite
# (on FAT, exFAT and SMB, minus the attacks that need symlinks or a setuid bit). btrfs-full is btrfs
# filled past 95% before the tests run. FLAKY=1 makes the shares slow and lossy and cuts them off
# mid-copy; STALL=1 cuts them off for 45 s mid-copy, like a NAS that stops answering for a while. Needs qemu-system-x86_64, /dev/kvm and xorriso. The base image is kept in vm/ (gitignored).
#   packaging/fs-matrix.sh
set -euo pipefail
# Everything the VM needs (plus kernel-modules-extra for its kernel). Changing this list rebuilds vm/fedora45-tools-*.qcow2.
PKGS="dosfstools exfatprogs xfsprogs btrfs-progs f2fs-tools ntfsprogs nfs-utils util-linux samba cifs-utils iproute-tc nftables"

if [ "${1:-}" = inside ]; then # in the VM, as root
    [ -d /bloatmap-throwaway ] || { echo "\"inside\" is only for the throwaway VM that this script starts: run it without arguments" >&2; exit 1; }
    FS=${FS:-ext4 xfs btrfs btrfs-full f2fs vfat exfat ntfs3 nfs nfs3 smb}
    rpm -q $PKGS "kernel-modules-extra-$(uname -r)" >/dev/null || dnf -y -q install $PKGS "kernel-modules-extra-$(uname -r)" >/dev/null
    id alice >/dev/null 2>&1 || useradd -u 1000 alice
    a=$(id -u alice)
    # Client and server are the same machine here, so recent kernels skip the network for file data
    # (NFS LOCALIO). A NAS never gets that shortcut: turn it off so data really goes over the wire.
    modprobe nfs; echo N > /sys/module/nfs/parameters/localio_enabled 2>/dev/null || true
    mkdir -p /srv/nfs /srv/nfsa && chmod 1777 /srv/nfs
    # The attacks lay root-owned traps, so their export keeps root as root (a squashed one just refuses them).
    printf '%s\n' "/srv/nfs 127.0.0.1(rw,sync,root_squash,no_subtree_check,fsid=1)" \
        "/srv/nfsa 127.0.0.1(rw,sync,no_root_squash,no_subtree_check,fsid=2)" > /etc/exports
    # nfsdctl in recent nfs-utils can leave the server half started; bring it up the classic way.
    systemctl start nfs-server 2>/dev/null; rpc.nfsd 0; systemctl start rpcbind nfs-mountd; exportfs -ra; rpc.nfsd 8 2>/dev/null
    # SMB: a share with its own account, mounted like a desktop mounts one (files show as the user's).
    mkdir -p /srv/smb && chmod 1777 /srv/smb && chcon -t samba_share_t /srv/smb
    printf '[global]\n  server min protocol = SMB3\n[t]\n  path = /srv/smb\n  writable = yes\n  valid users = smbu\n' > /etc/samba/smb.conf
    id smbu >/dev/null 2>&1 || useradd -M -s /sbin/nologin smbu
    printf 'smbtest1\nsmbtest1\n' | smbpasswd -s -a smbu >/dev/null; systemctl restart smb
    if [ -n "${FLAKY:-}${STALL:-}" ]; then # get ready to cut the shares off
        nft add table inet flaky; nft add chain inet flaky in '{ type filter hook input priority 0 ; }'
        head -c 100M /dev/urandom > /var/tmp/src.bin; chmod 644 /var/tmp/src.bin
    fi
    if [ -n "${STALL:-}" ] && [ -z "${FLAKY:-}" ]; then # NAS speed, so the 100 MB copy is still going when the share stalls
        modprobe sch_netem; tc qdisc add dev lo root netem rate 40mbit
    fi
    if [ -n "${FLAKY:-}" ]; then
        # Share traffic goes over loopback (ssh doesn't): make it slow and lossy.
        modprobe sch_netem
        tc qdisc add dev lo root netem delay 30ms 10ms loss 1% rate 40mbit
        echo "share traffic: $(tc qdisc show dev lo | grep -o 'delay.*')"
    fi
    net_mount() { # fs [extra mount options]
        case $1 in
            nfs) mount -t nfs -o vers=4.2${2:+,$2} 127.0.0.1:/srv/nfs $m ;; nfs3) mount -t nfs -o vers=3${2:+,$2} 127.0.0.1:/srv/nfs $m ;;
            smb) mount -t cifs -o username=smbu,password=smbtest1,uid=$a,gid=$a${2:+,$2} //127.0.0.1/t $m ;;
        esac
    }
    # Copy 100 MB onto the share and cut it off a few seconds in. Hard mounts wait out a 20 s outage and
    # must finish; soft mounts give up, and then nothing may be left under the real name.
    # With a third argument, the share is cut off for exactly that many seconds instead, like a NAS that
    # stalls: a hard mount must still finish; a soft one may finish or fail, but cleanly.
    outage() { # fs hard|soft [stall seconds]
        local port=2049 log=/tmp/outage-$1-$2${3:+-$3}.log out=$m/outage-$1-$2${3:+-$3}; [ $1 = smb ] && port=445
        umount $m; net_mount $1 $([ $2 = hard ] && echo hard || { [ $1 = smb ] && echo soft,echo_interval=2 || echo soft,timeo=20,retrans=1; })
        runuser -u alice -- rm -rf $out; runuser -u alice -- mkdir -p $out; rm -f /tmp/failed /tmp/back # alice's: root is squashed on NFS
        (cd / && runuser -u alice -- env BM_SRC=/var/tmp/src.bin BM_DEST=$out BM_FAILED=/tmp/failed BM_BACK=/tmp/back BM_EXPECT=$([ $2 = hard ] && echo ok) \
            timeout 900 /t --ignored --exact ops::attack::copy_through_a_share_outage --nocapture --test-threads=1 > $log 2>&1 && echo 0 > $log.rc || echo 1 > $log.rc) &
        local copying=
        for _ in $(seq 200); do [ -n "$(find $out -name '.bloatmap-part-*' -size +1M 2>/dev/null)" ] && copying=1 && break; sleep 0.1; done # cut off mid-copy, not before or after
        nft add rule inet flaky in iif lo tcp dport $port drop; nft add rule inet flaky in iif lo tcp sport $port drop
        if [ -n "${3:-}" ]; then sleep $3; elif [ $2 = hard ]; then sleep 20; else for _ in $(seq 300); do [ -e /tmp/failed ] && break; sleep 1; done; fi
        nft flush chain inet flaky in; touch /tmp/back; wait
        local what="$2 mount, share cut off mid-copy${3:+ for $3 s}"
        if [ -z "$copying" ]; then echo "  BROKEN  $what: never saw the copy running (test setup problem)"; fails=$((fails+1))
        elif [ "$(cat $log.rc)" = 0 ] && grep -q '1 passed' $log; then echo "  ok      $what"
        else echo "  BROKEN  $what"; fails=$((fails+1)); fi
        grep -A1 -E 'copy ended|assert|panicked' $log | grep -v '^--$' | sed 's/^ */            /' || true
    }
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
        if [ $fs = nfs ] || [ $fs = nfs3 ] || [ $fs = smb ]; then
            net_mount $fs || { echo "== $fs: couldn't mount (test setup problem)"; fails=$((fails+1)); continue; }
        else
            truncate -s $([ $fs = btrfs-full ] && echo 2G || echo 512M) /var/tmp/$fs.img; mkfs ${fs%-full} /var/tmp/$fs.img
            case $fs in # like a desktop (udisks) mounts a stick
                vfat) opts=loop,uid=$a,gid=$a,shortname=mixed,utf8=1,showexec,flush ;;
                exfat|ntfs3) opts=loop,uid=$a,gid=$a,iocharset=utf8 ;; *) opts=loop ;;
            esac
            mount -t ${fs%-full} -o $opts /var/tmp/$fs.img $m
            if [ $opts = loop ]; then chown alice: $m; fi
            if [ $fs = btrfs-full ]; then # over 95% full: 5000 small files, then one big one for nearly all the rest
                mkdir $m/filler; for i in $(seq 5000); do echo "$i" > $m/filler/f$i; done; sync
                fallocate -l $(( $(df -B1 --output=avail $m | tail -1) - 64 * 1024 * 1024 )) $m/filler/big; sync
                chmod -R a+rX $m/filler
            fi
        fi
        echo "== $fs ($(findmnt -no FSTYPE,OPTIONS $m | cut -c1-70))"
        for u in root alice; do # the whole normal test suite with its files on this filesystem (it needs hardlinks and symlinks)
            case $fs in vfat|exfat|nfs|nfs3|smb) echo "  SKIPPED test suite as $u: it needs links and a drive that belongs to you"; continue ;; esac
            d=$m/$u-suite-$fs; runuser -u $u -- mkdir -p $d # per filesystem: NFS v4.2 and v3 share one export
            if out=$(cd / && timeout 600 runuser -u $u -- env BM_TESTDIR=$d HOME=$(eval echo ~$u) /t --test-threads=1 2>&1); then
                echo "  ok      test suite as $u: $(grep -o '[0-9]* passed' <<<"$out")"
            else echo "  BROKEN  test suite as $u"; fails=$((fails+1)); grep -E 'panicked|^---- |assert' <<<"$out" | head -8 | sed 's/^ */            /' || true; fi
        done
        if [ ${fs%-full} = btrfs ]; then
            if out=$(cd / && BM_TESTDIR=$m/snaps /t --ignored --exact ops::attack::btrfs_subvolumes_and_snapshots --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      snapshots and subvolumes"; else echo "  BROKEN  snapshots and subvolumes"; fails=$((fails+1)); fi
            grep -E '^    |assert' <<<"$out" | sed 's/^ */            /'
        fi
        if [ ${fs%-full} = btrfs ]; then # snapshots in every form, and a rolled-back system running from one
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
        if [ ${fs%-full} = btrfs ]; then
            b=$m/sr; mkdir -p $b/got; btrfs -q subvolume create $b/sent; echo data > $b/sent/data; btrfs -q subvolume snapshot -r $b/sent $b/first
            btrfs -q send $b/first | btrfs -q receive $b/got
            if out=$(cd / && BM_DIR=$b /t --ignored --exact ops::attack::btrfs_received_backups_are_locked --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      received backups are locked"; else echo "  BROKEN  received backups are locked"; fails=$((fails+1)); fi
            grep -E 'assert|panicked|refused:' <<<"$out" | sed 's/^ */            /' || true
        fi
        case $fs in ext4|xfs|btrfs|f2fs)
            if out=$(cd / && BM_DIR=$m/chattr BM_OTHER=/tmp/chattr-$fs /t --ignored --exact ops::attack::locked_files_stop_a_delete_before_it_starts --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      locked files stop a delete before it starts"; else echo "  BROKEN  locked files stop a delete before it starts"; fails=$((fails+1)); fi
            grep -E 'assert|panicked' <<<"$out" | sed 's/^ */            /' || true ;;
        esac
        if [ $fs = vfat ]; then # mounted for everyone, so that every file is root's
            truncate -s 64M /var/tmp/everyone.img; mkfs vfat /var/tmp/everyone.img; mkdir -p /everyone; mount -t vfat -o loop,uid=0,gid=0,umask=000 /var/tmp/everyone.img /everyone
            if out=$(cd / && runuser -u alice -- env BM_DIR=/tmp/everyone-src BM_DEST=/everyone HOME=~alice /t --ignored --exact ops::attack::copy_to_a_drive_where_nothing_is_yours --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      copies to a drive where every file is root's"; else echo "  BROKEN  copies to a drive where every file is root's"; fails=$((fails+1)); fi
            grep -E 'assert|panicked' <<<"$out" | sed 's/^ */            /' || true
            umount /everyone
        fi
        if [[ $fs =~ ^(nfs|nfs3|smb)$ ]]; then
            d=edits-$fs; mkdir -p $m/$d /var/tmp/$d
            if out=$(cd / && BM_DIR=$m/$d BM_SERVER=/srv/${fs%3}/$d BM_OTHER=/var/tmp/$d /t --ignored --exact ops::attack::edits_by_another_computer_are_noticed --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      edits by another computer are noticed"; else echo "  BROKEN  edits by another computer are noticed"; fails=$((fails+1)); fi
            grep -E 'assert|panicked|notice$' <<<"$out" | sed 's/^ */            /' || true
            for u in root alice; do
                d=add-$fs-$u; runuser -u $u -- mkdir -p $m/$d /var/tmp/$d
                if out=$(cd / && runuser -u $u -- env BM_DIR=$m/$d BM_OTHER=/var/tmp/$d HOME=$(eval echo ~$u) /t --ignored --exact ops::attack::network_drives_are_only_added_to --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
                then echo "  ok      nothing is removed from it unless allowed, as $u"; else echo "  BROKEN  nothing is removed from it unless allowed, as $u"; fails=$((fails+1)); fi
                grep -E 'assert|panicked|let through|refused' <<<"$out" | sed 's/^ */            /' || true
            done
        fi
        if [[ $fs =~ ^nfs ]]; then # a second drive in the server, inside the shared folder
            d=nested-$fs; s=/srv/nfs/$d; mkdir -p $s/media/inner /var/tmp/$d; mount -t tmpfs tmpfs $s/media/inner; printf precious > $s/media/inner/f
            chmod -R 777 $s; exportfs -o rw,no_root_squash,no_subtree_check,nohide,fsid=9 127.0.0.1:$s/media/inner
            if out=$(cd / && BM_DIR=$m/$d BM_SERVER=$s BM_OTHER=/var/tmp/$d /t --ignored --exact ops::attack::a_drive_inside_a_share_stays --nocapture 2>&1) && grep -q '1 passed' <<<"$out"
            then echo "  ok      a drive inside a share stays"; else echo "  BROKEN  a drive inside a share stays"; fails=$((fails+1)); fi
            grep -E 'assert|panicked|op result| went |mounted already' <<<"$out" | sed 's/^ */            /' || true
            umount $m/$d/media/inner 2>/dev/null || true; exportfs -u 127.0.0.1:$s/media/inner; umount $s/media/inner
        fi
        for u in root alice; do
            d=$m/$u-area-$fs; runuser -u $u -- mkdir -p $d
            if out=$(cd / && timeout 300 runuser -u $u -- env BM_DIR=$d BM_OTHER=/tmp/other-$u-$fs HOME=$(eval echo ~$u) \
                    /t --ignored --exact ops::attack::everyday_operations_on_this_drive --nocapture --test-threads=1 2>&1) \
               && grep -q '1 passed' <<<"$out"; then echo "  ok      everyday operations as $u"; else echo "  BROKEN  everyday operations as $u"; fails=$((fails+1)); fi
            grep -E 'FAILED|symlink|assertion|panicked' <<<"$out" | grep -v '^test result' | sed 's/^ */            /' || true
            if out=$(cd / && timeout 300 runuser -u $u -- env BM_TESTDIR=$d HOME=$(eval echo ~$u) \
                    /t --ignored --exact ops::attack::features_degrade_honestly --nocapture --test-threads=1 2>&1) \
               && grep -q '1 passed' <<<"$out"; then echo "  ok      duplicates and frees as $u"; else echo "  BROKEN  duplicates and frees as $u"; fails=$((fails+1)); fi
            grep -E '^    (merge|frees|scanned|4 GiB)|assert|panicked' <<<"$out" | sed 's/^ */            /' || true
        done
        if [ $fs = btrfs-full ]; then
            echo "  drive is $(df --output=pcent $m | tail -1 | tr -d ' ') full"
            head -c 200M /dev/urandom > /tmp/toobig; chmod 644 /tmp/toobig
            for u in root alice; do
                if out=$(cd / && timeout 600 runuser -u $u -- env BM_DIR=$m/$u-full BM_SRC=/tmp/toobig HOME=$(eval echo ~$u) \
                        /t --ignored --exact ops::attack::nearly_full_drive --nocapture --test-threads=1 2>&1) \
                   && grep -q '1 passed' <<<"$out"; then echo "  ok      nearly full drive as $u"; else echo "  BROKEN  nearly full drive as $u"; fails=$((fails+1)); fi
                grep -E '^    |assert|panicked' <<<"$out" | sed 's/^ */            /' || true
            done
        fi
        if [ -n "${FLAKY:-}" ] && [[ $fs =~ ^(nfs|nfs3|smb)$ ]]; then outage $fs hard; outage $fs soft; fi
        if [ -n "${STALL:-}" ] && [[ $fs =~ ^(nfs|nfs3|smb)$ ]]; then outage $fs hard 45; for _ in $(seq ${STALL:-1}); do outage $fs soft 45; done; fi
        umount $m
    done
    for fs in $FS; do # the attack suite, with /data on this filesystem or share
        no_links=
        case $fs in
            nfs|nfs3) mkdir -p /srv/nfsa/$fs; v=4.2; [ $fs = nfs3 ] && v=3
                      data="mount -t nfs -o vers=$v 127.0.0.1:/srv/nfsa/$fs /data" ;;
            smb) mkdir -p /srv/smb/attack && chmod 1777 /srv/smb/attack; no_links=1
                 data="mount -t cifs -o username=smbu,password=smbtest1,uid=$a,gid=$a //127.0.0.1/t/attack /data" ;;
            *) truncate -s $([ $fs = btrfs-full ] && echo 2G || echo 512M) /var/tmp/a-$fs.img; mkfs ${fs%-full} /var/tmp/a-$fs.img
               if [ $fs = btrfs-full ]; then # the attacks on a drive over 95% full too
                   mount -o loop /var/tmp/a-$fs.img /mnt; fallocate -l $(( $(df -B1 --output=avail /mnt | tail -1) - 64 * 1024 * 1024 )) /mnt/filler; umount /mnt
               fi
               case $fs in # mounted like a desktop mounts a stick, as for the everyday tests
                   vfat) no_links=1; data="mount -t vfat -o loop,uid=$a,gid=$a,shortname=mixed,utf8=1,showexec,flush /var/tmp/a-$fs.img /data" ;;
                   exfat) no_links=1; data="mount -t exfat -o loop,uid=$a,gid=$a,iocharset=utf8 /var/tmp/a-$fs.img /data" ;;
                   ntfs3) data="mount -t ntfs3 -o loop,uid=$a,gid=$a,iocharset=utf8 /var/tmp/a-$fs.img /data" ;;
                   *) data="mount -o loop /var/tmp/a-$fs.img /data" ;;
               esac ;;
        esac
        echo "== attacks on $fs"
        if DATA_MOUNT=$data NO_SYMLINKS=$no_links unshare -m --propagation private bash /attack.sh inside > /tmp/a-$fs.log 2>&1; then
            echo "  ok      $(tail -1 /tmp/a-$fs.log)"; grep '^SKIPPED' /tmp/a-$fs.log | sed 's/^/          /' || true
        else
            echo "  BROKEN  $(tail -1 /tmp/a-$fs.log)"; { grep -A8 BROKEN /tmp/a-$fs.log || true; } | sed 's/^ */            /'; fails=$((fails+1))
        fi
    done
    echo "$fails broken"
    exit $((fails > 0))
fi

cd "$(dirname "$0")/.."
cache=$PWD/vm # absolute: the overlay in a temp folder refers to it
img=$cache/fedora45.qcow2
if [ ! -f "$img" ]; then
    mkdir -p "$cache"
    curl -sSfL -o "$img.part" https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2
    echo "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0  $img.part" | sha256sum -c --quiet
    mv "$img.part" "$img"
fi
bin=$(cargo test --release --no-run --message-format=json | sed -n 's/.*"executable":"\([^"]*bloatmap-[^"]*\)".*/\1/p' | tail -1)

w=$(mktemp -d); qpid=
trap '[ -n "$qpid" ] && kill $qpid 2>/dev/null; rm -rf "$w"' EXIT
FS=${FS:-ext4 xfs btrfs btrfs-full f2fs vfat exfat ntfs3 nfs nfs3 smb} # or pick some: FS="nfs smb" packaging/fs-matrix.sh
ssh-keygen -q -t ed25519 -N '' -f "$w/key"
boot() { # base image: start a throwaway overlay of it and wait for ssh
    cat > "$w/user-data" <<EOC
#cloud-config
users:
  - name: tester
    uid: 2000
    sudo: ALL=(ALL) NOPASSWD:ALL
    ssh_authorized_keys: [$(cat "$w/key.pub")]
EOC
    # A new instance id every boot, so cloud-init sets up the user and key again on a prepared image.
    printf 'instance-id: bloatmap-fs-%s\nlocal-hostname: bloatmap-fs\n' "$RANDOM$RANDOM" > "$w/meta-data"
    rm -f "$w/seed.iso" "$w/disk.qcow2"
    xorriso -as mkisofs -quiet -o "$w/seed.iso" -V cidata -J -r "$w/user-data" "$w/meta-data"
    qemu-img create -q -f qcow2 -F qcow2 -b "$1" "$w/disk.qcow2" 20G # changes go here; the image stays clean
    port=$((20000 + RANDOM % 20000))
    qemu-system-x86_64 -enable-kvm -cpu host -m 4096 -smp 4 -display none -serial "file:$w/console.log" \
        -drive "file=$w/disk.qcow2,if=virtio" -drive "file=$w/seed.iso,media=cdrom" \
        -nic "user,model=virtio,hostfwd=tcp:127.0.0.1:$port-:22" </dev/null &
    qpid=$!
    ssh=(ssh -q -p "$port" -i "$w/key" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 tester@127.0.0.1)
    for i in $(seq 60); do "${ssh[@]}" true 2>/dev/null && break; sleep 3; done
    "${ssh[@]}" true || { echo "VM didn't come up; console log:"; tail -20 "$w/console.log"; exit 1; }
}

# The tools are installed once into a copy of the image, then every run boots that copy: no downloads,
# and the same package versions each time.
tools=$cache/fedora45-tools-$(echo "$PKGS" | sha256sum | cut -c1-8).qcow2
if [ ! -f "$tools" ]; then
    echo "Installing the test tools into vm/$(basename "$tools") (first run only)"
    boot "$img"
    "${ssh[@]}" "sudo dnf -y -q install $PKGS \"kernel-modules-extra-\$(uname -r)\" >/dev/null && sudo dnf clean all >/dev/null"
    "${ssh[@]}" "sudo poweroff" || true
    for i in $(seq 60); do kill -0 $qpid 2>/dev/null || break; sleep 2; done
    if kill -0 $qpid 2>/dev/null; then echo "the VM didn't shut down; not saving the prepared image"; exit 1; fi
    qpid=
    qemu-img convert -O qcow2 "$w/disk.qcow2" "$tools.part" && mv "$tools.part" "$tools"
    for f in "$cache"/fedora45-tools-*.qcow2; do [ "$f" = "$tools" ] || rm -f "$f"; done # older package lists
fi
boot "$tools"
"${ssh[@]}" "sudo tee /t >/dev/null && sudo chmod 755 /t" < "$bin"
"${ssh[@]}" "sudo tee /attack.sh >/dev/null" < packaging/attack.sh
"${ssh[@]}" "sudo tee /fs-matrix.sh >/dev/null" < packaging/fs-matrix.sh
echo "VM: $("${ssh[@]}" 'uname -r; grep PRETTY /etc/os-release' | tr '\n' ' ')"
"${ssh[@]}" -o ServerAliveInterval=10 -o ServerAliveCountMax=30 "sudo mkdir -p /bloatmap-throwaway && sudo FS='$FS' FLAKY='${FLAKY:-}' STALL='${STALL:-}' bash /fs-matrix.sh inside" || {
    r=$?; echo "-- VM console, last lines:"; tail -25 "$w/console.log"; exit $r; }
