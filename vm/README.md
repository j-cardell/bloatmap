# vm/

Test VM images for `packaging/fs-matrix.sh`. Nothing in this folder is committed except this file.

The script boots a throwaway Fedora VM and runs the file operation tests on real filesystems inside it: ext4, XFS, btrfs, F2FS, FAT, exFAT, NTFS, NFS (v4.2 and v3) and SMB. The VM serves its NFS and SMB shares to itself over 127.0.0.1, so nothing is shared with or mounted on your machine, and nothing outside the VM is touched.

## What you need

- An x86_64 Linux machine with hardware virtualization (Intel VT-x or AMD-V) turned on in the firmware settings.
- Access to `/dev/kvm`. Check with `ls -l /dev/kvm`. If you get "permission denied" when running the script, add yourself to the `kvm` group and log out and back in:

  ```sh
  sudo usermod -aG kvm "$USER"
  ```

- Rust (to build the test binary), qemu, `qemu-img`, xorriso and an ssh client:

  | Distro | Command |
  |---|---|
  | Fedora | `sudo dnf install qemu-kvm qemu-img xorriso openssh-clients` |
  | Debian, Ubuntu | `sudo apt install qemu-system-x86 qemu-utils xorriso openssh-client` |
  | Arch | `sudo pacman -S qemu-base xorriso openssh` |
  | openSUSE | `sudo zypper install qemu-x86 qemu-tools xorriso openssh-clients` |

- About 3 GB of free disk space: 600 MB for the Fedora image, 1.2 GB for the prepared copy with the test tools, and the rest for each run's temporary overlay.
- Internet access on the first run only, to download the image and the test tools. Later runs need no network.

The VM gets 4 GB of memory and 4 CPU cores while it runs.

## The image

Everyone runs the same image so results match: the Fedora 45 Cloud Base image, `fedora45.qcow2` in this folder. Your own distro doesn't matter; it only runs qemu.

The first run downloads it and checks its SHA-256 before using it. To get it yourself instead (behind a proxy, from a mirror, or ahead of time):

```sh
cd vm
curl -L -o fedora45.qcow2.part https://download.fedoraproject.org/pub/fedora/linux/releases/45/Cloud/x86_64/images/Fedora-Cloud-Base-Generic-45-1.4.x86_64.qcow2
echo "50bdc5e70f6a24f540932d15411c1c6ae9fcfa40fb990d876d83c5cc823b2ad0  fedora45.qcow2.part" | sha256sum -c && mv fedora45.qcow2.part fedora45.qcow2
```

Any Fedora mirror carrying the same file works. If the checksum doesn't match, don't use the file.

On the first run the script also boots it once, installs the test tools (filesystem tools, NFS, Samba, netem), and saves the result as `fedora45-tools-<hash>.qcow2`. Every later run boots that copy, so it starts in seconds with the same package versions each time. The hash comes from the package list in the script: change the list and the next run builds a new copy and deletes the old one.

The images are only ever read. Each run boots a copy-on-write overlay in a temporary folder and deletes it when the run ends, even if it fails, so every run starts from the same clean system.

## Running

From the repo root:

```sh
packaging/fs-matrix.sh                       # every filesystem
FS="nfs smb" packaging/fs-matrix.sh          # just some of them
FLAKY=1 FS="nfs nfs3 smb" packaging/fs-matrix.sh
STALL=1 FS="nfs nfs3 smb" packaging/fs-matrix.sh
```

`btrfs-full` is in the default list: a btrfs volume filled past 95% before every test runs on it, plus a test that copies and moves a file bigger than the space left (both have to fail with the original intact and nothing left behind, space included).

`FLAKY=1` makes the network shares slow and unreliable: about 30 ms of delay with jitter, 1% packet loss and a 40 Mbit/s cap. On top of that, it cuts each share off in the middle of a 100 MB copy, once on a hard mount (the copy has to wait and finish) and once on a soft mount (the copy has to fail cleanly and say what it left behind).

`STALL=1` cuts each share off for 45 seconds in the middle of a 100 MB copy and then lets it answer again, like a NAS that stops responding for a while. On a hard mount the copy has to wait and finish intact; on a soft mount it may finish or fail, but a failure has to be clean. Whether a soft mount finishes or fails depends on timing, so `STALL=3` runs the soft-mount stall three times.

Each check prints `ok` or `BROKEN`, and the last line counts the broken ones.

## Cleaning up

Delete the `.qcow2` files at any time to free the space. The next run downloads and prepares them again.
