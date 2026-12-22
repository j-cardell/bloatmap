#!/usr/bin/env bash
# Builds the release files into dist/: an AppImage and a plain tarball for this machine's CPU.
# Build on an old distro so the result runs on newer ones. CI uses AlmaLinux 8 (glibc 2.28):
#   podman run --rm -v "$PWD":/src -w /src almalinux:8@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342 packaging/build.sh
set -euo pipefail
cd "$(dirname "$0")/.."

arch=$(uname -m)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
# The AppImage runtime, pinned by hash: https://github.com/AppImage/type2-runtime/releases/tag/20251108
case $arch in
    x86_64)  sum=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d ;;
    aarch64) sum=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444 ;;
    *) echo "no AppImage runtime for $arch" >&2; exit 1 ;;
esac

if command -v dnf >/dev/null && [ "$(id -u)" = 0 ]; then dnf -y -q install gcc squashfs-tools >/dev/null; fi
if ! command -v cargo >/dev/null; then
    curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain 1.100.1 # the same compiler for everyone who builds this
    . "$HOME/.cargo/env"
fi
# Release files ship without debug info.
CARGO_PROFILE_RELEASE_DEBUG=false CARGO_PROFILE_RELEASE_STRIP=true \
    cargo build --release --locked --target-dir target/portable
bin=target/portable/release/bloatmap

rm -rf dist && mkdir -p dist
name=bloatmap-$version-$arch

# Plain tarball
mkdir dist/$name
cp $bin assets/bloatmap.desktop assets/bloatmap.svg README.md LICENSE assets/Inter-OFL.txt dist/$name/
tar -C dist -czf dist/$name-linux.tar.gz $name

# AppImage: the runtime followed by a squashfs of the AppDir
app=dist/AppDir
mkdir -p $app/usr/bin $app/usr/share/licenses/bloatmap $app/usr/share/applications $app/usr/share/icons/hicolor/scalable/apps $app/usr/share/icons/hicolor/256x256/apps
cp $bin $app/usr/bin/
cp LICENSE assets/Inter-OFL.txt $app/usr/share/licenses/bloatmap/
sed "/^Exec=/a X-AppImage-Version=$version" assets/bloatmap.desktop > $app/bloatmap.desktop && cp assets/bloatmap.desktop $app/usr/share/applications/
cp assets/bloatmap.svg $app/usr/share/icons/hicolor/scalable/apps/
cp assets/bloatmap.png $app/usr/share/icons/hicolor/256x256/apps/ && cp assets/bloatmap.png $app/
ln -s bloatmap.png $app/.DirIcon
ln -s usr/bin/bloatmap $app/AppRun
curl -sSfL -o dist/runtime https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-$arch
echo "$sum  dist/runtime" | sha256sum -c --quiet
# Where Gear Lever, AppImageUpdate and the like find new versions: the runtime has an empty section for it.
# They look for the .zsync file, which release.yml makes.
update="gh-releases-zsync|j-cardell|bloatmap|latest|bloatmap-*-$arch.AppImage.zsync"
read -r offset size < <(readelf -SW dist/runtime | sed -n 's/.* \.upd_info *[A-Z]* *[0-9a-f]* *\([0-9a-f]*\) *\([0-9a-f]*\) .*/\1 \2/p') || true # no such section: said below
if [ -z "${size:-}" ] || [ ${#update} -ge $((16#$size)) ]; then echo "no room for the update address in the AppImage runtime" >&2; exit 1; fi
printf %s "$update" | dd of=dist/runtime bs=1 seek=$((16#$offset)) conv=notrunc status=none
mksquashfs $app dist/app.squashfs -root-owned -noappend -comp gzip >/dev/null
cat dist/runtime dist/app.squashfs > dist/$name.AppImage
chmod +x dist/$name.AppImage
readelf --string-dump=.upd_info dist/$name.AppImage | grep -F "$update"
rm -rf $app dist/$name dist/runtime dist/app.squashfs
ls -l dist
