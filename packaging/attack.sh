#!/usr/bin/env bash
# Tries to make the file operations do something they shouldn't, inside a throwaway container with
# extra drives, mounts and users. Rootless podman: "root" in there is still you outside.
#   packaging/attack.sh
set -euo pipefail
if [ "${1:-}" = inside ]; then
    [ -d /bloatmap-throwaway ] || { echo "\"inside\" is only for the throwaway container that this script starts: run it without arguments" >&2; exit 1; }
    command -v runuser >/dev/null || dnf -y -q install util-linux >/dev/null
    id alice >/dev/null 2>&1 || useradd -u 1000 alice; id mallory >/dev/null 2>&1 || useradd -u 1001 mallory
    id corp >/dev/null 2>&1 || useradd -m -u 70000 corp; mkdir -p /usr/lib/x86_64-linux-gnu
    mkdir -p /data /mnt/small /mnt/shared
    # fs-matrix.sh sets NO_SYMLINKS on FAT, exFAT and SMB: they can't hold symlinks or a setuid bit,
    # so those traps aren't laid there and the attacks built only on them are skipped.
    lay() { "$@" || [ -n "${NO_SYMLINKS:-}" ]; }
    if [ -n "${DATA_MOUNT:-}" ]; then eval "$DATA_MOUNT"            # any filesystem or share (fs-matrix.sh)
    elif [ -n "${DATA_IMG:-}" ]; then mount -o loop "$DATA_IMG" /data   # a real filesystem (fs-matrix.sh)
    else mount -t tmpfs -o size=64M tmpfs /data; fi
    mount -t tmpfs -o size=2M tmpfs /mnt/small                 # a small second drive
    mount -t tmpfs -o mode=1777 tmpfs /mnt/shared             # a shared drive, like /tmp
    for v in victim victim2; do                               # folders with another drive mounted inside
        mkdir -p /data/$v/mnt; mount -t tmpfs tmpfs /data/$v/mnt; printf precious > /data/$v/mnt/precious
    done
    for n in "" 2; do                                         # bind mounts on the same drive
        mkdir -p /data/src$n /data/bindview$n; printf precious > /data/src$n/precious; mount --bind /data/src$n /data/bindview$n
    done
    mkdir -p /data/holdsbind/b; mount --bind /data/src /data/holdsbind/b
    mkdir /data/big; head -c 3M /dev/urandom > /data/big/blob
    mkdir -p /data/alice/docs /data/rootdest; cp /usr/bin/true /data/alice/tool; echo hi > /data/alice/docs/f
    chown -R alice: /data/alice; lay chmod 4755 /data/alice/tool
    runuser -u mallory -- mkdir -m 777 /mnt/shared/.Trash-1000
    runuser -u mallory -- ln -s /etc /mnt/shared/.Trash-0
    echo secret > /mnt/shared/alice-secret; chown alice: /mnt/shared/alice-secret; chmod 600 /mnt/shared/alice-secret
    echo x > /mnt/shared/rootfile
    mkdir -p /data/download/files /data/download/info          # a downloaded folder laid out like a trash
    echo '* * * * * root echo pwned' > /data/download/files/innocent.txt
    printf '[Trash Info]\nPath=/data/rootdest/cron-evil\n' > /data/download/info/innocent.txt.trashinfo
    echo evil > /data/download/files/notes.txt
    printf '[Trash Info]\nPath=../data/rootdest/notes-evil\n' > /data/download/info/notes.txt.trashinfo
    mkdir -p -m 700 /data/.Trash-0/files /data/.Trash-0/info; echo evil > /data/.Trash-0/files/y  # a drive trash
    printf '[Trash Info]\nPath=sub/../../data/rootdest/y-evil\n' > /data/.Trash-0/info/y.trashinfo
    echo ordinary > /root/ordinary; echo ordinary > /mnt/small/ordinary; mkdir /mnt/small/sub
    mkdir -p /mnt/stick; mount -t tmpfs -o size=2M tmpfs /mnt/stick                       # a USB stick: setuid means nothing on it
    cp /usr/bin/true /mnt/stick/tool; cp /usr/bin/true /mnt/small/su-tool; chmod 4755 /mnt/stick/tool /mnt/small/su-tool; mount -o remount,nosuid /mnt/stick
    mkdir -p /data/loop/a/sub; echo x > /data/loop/a/f; lay ln -s /data/loop/a/sub /data/loopdest
    echo plain > /data/plain
    t=/data/bk/timeshift/snapshots/2026-12-12_10-00-01; mkdir -p $t/localhost/etc; echo '{}' > $t/info.json; echo root > $t/localhost/etc/passwd
    b=/data/bk/backintime/h/u/1/20261212; mkdir -p $b/backup; : > $b/fileinfo.bz2; echo f > $b/backup/f    # backup tool layouts
    mkdir -p /data/bk/.snapshots/7/snapshot; echo '<snapshot/>' > /data/bk/.snapshots/7/info.xml; echo f > /data/bk/.snapshots/7/snapshot/f
    mkdir -p /data/bk/borg/data; printf 'This is a Borg Backup repository.\n' > /data/bk/borg/README; echo c > /data/bk/borg/config; echo chunk > /data/bk/borg/data/0
    mkdir -p /data/bk/restic/keys /data/bk/restic/snapshots /data/bk/restic/data /data/bk/restic/index; echo c > /data/bk/restic/config
    lay ln -s /data/bk/borg/data /data/bk/sneaky; mkdir /data/restored
    head -c 2M /dev/urandom > /data/bk/dup1; cat /data/bk/dup1 | cat > $t/localhost/dup2  # piped: cp and cat reflink on btrfs, and shared files aren't duplicates
    mkdir -p -m 700 /data/secret /data/target; for i in $(seq 20); do echo SECRET > /data/secret/s$i; done
    mkdir -p /data/race/src/sub; for i in $(seq 20); do echo ok > /data/race/src/sub/f$i; done   # a folder to race
    echo ok > /data/race/src/f; lay ln -s /data/secret /data/race/src/subbait; lay ln -s /data/secret/s1 /data/race/src/fbait
    fails=0
    run() { # user test
        if [ -n "${NO_SYMLINKS:-}" ] && [[ $2 == copy_while_* || $2 == *_while_a_parent_is_swapped || $2 == copy_a_folder_into_itself_through_a_symlink || $2 == root_copy_of_a_users_setuid_program || $2 == a_swapped_file_keeps_its_own_owner ]]; then
            echo "SKIPPED ($1) $2: this filesystem can't hold the symlink or setuid bit it needs"; return; fi
        if out=$(cd / && timeout 300 runuser -u "$1" -- /t --ignored --exact "ops::attack::$2" --nocapture --test-threads=1 2>&1) && grep -q '1 passed' <<<"$out"; then
            echo "SAFE    ($1) $2"; else echo "BROKEN  ($1) $2"; fails=$((fails+1)); fi
        { echo "$out" | grep -E "panicked|assertion|left:|right:"; echo "$out" | grep -E "op result|copy:|owners|offered|moved to|swaps:|copies:|merge with" | head -4; } | sed "s/^ */        /" | grep -v "^$" || true
    }
    for t in delete_folder_with_a_drive_mounted_inside a_folder_with_a_drive_mounted_inside_stays_put delete_bind_mount_on_the_same_drive bind_mounts_are_safe_on_an_old_kernel trash_bind_mount_on_the_same_drive \
             delete_a_mount_point_directly move_folder_with_a_drive_mounted_inside_to_another_drive move_to_a_drive_that_fills_up \
             root_copy_of_a_users_setuid_program setuid_programs_dont_gain_power system_and_home_folders_stay_put root_move_to_another_drive_keeps_the_owner a_swapped_file_keeps_its_own_owner root_trash_through_a_symlinked_trash_folder \
             restore_from_a_folder_laid_out_like_a_trash restore_from_a_drive_trash_with_dot_dot \
             copy_a_folder_into_itself_through_a_symlink copy_a_folder_into_itself_through_a_second_mount rename_with_sneaky_names normal_trash_and_restore_still_work \
             copy_while_the_source_is_swapped_for_symlinks copy_while_the_destination_is_swapped_for_a_symlink \
             {delete,rename,move,copy,move_to_another_drive,trash}_while_a_parent_is_swapped \
             backups_are_never_changed password_operations_keep_every_check batches_stop_at_a_backup undo_after_the_drive_is_gone; do run root $t; done
    run alice trash_into_a_trash_folder_another_user_made
    echo "$fails broken"
    exit $((fails > 0))
fi
cd "$(dirname "$0")/.."
bin=$(cargo test --release --no-run --message-format=json | sed -n 's/.*"executable":"\([^"]*bloatmap-[^"]*\)".*/\1/p' | tail -1)
podman run --rm --privileged --tmpfs /bloatmap-throwaway -v "$bin":/t:ro -v "$PWD/packaging/attack.sh":/attack.sh:ro \
    docker.io/library/fedora:45@sha256:a7d72ba2745b100a3351087472e5ee7b2450af7cf331e7673007e3817612839c bash /attack.sh inside
