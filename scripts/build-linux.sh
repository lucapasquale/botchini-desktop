#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
runtime_url=https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
runtime_sha256=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d

for tool in cargo cmake nasm clang mksquashfs curl; do
  command -v "$tool" >/dev/null || { echo "missing on PATH: $tool" >&2; exit 1; }
done

cargo build --release --locked
build=$(mktemp -d)
trap 'rm -rf "$build"' EXIT
mkdir "$build/app"
install -m 755 "${CARGO_TARGET_DIR:-target}/release/botchini-desktop" "$build/app/AppRun"
strip "$build/app/AppRun"
cp assets/icon.png "$build/app/botchini-desktop.png"
cp assets/icon.png "$build/app/.DirIcon"
cat > "$build/app/botchini-desktop.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=Botchini Desktop
Exec=AppRun
Icon=botchini-desktop
Categories=Network;AudioVideo;
Terminal=false
DESKTOP

curl -sSLf -o "$build/runtime" "$runtime_url"
echo "$runtime_sha256  $build/runtime" | sha256sum -c
mksquashfs "$build/app" "$build/app.squashfs" -all-root -noappend -quiet -comp zstd
mkdir -p dist
cat "$build/runtime" "$build/app.squashfs" > dist/botchini-desktop.AppImage
chmod 755 dist/botchini-desktop.AppImage
ls -l dist/botchini-desktop.AppImage
