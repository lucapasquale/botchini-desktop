#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export MACOSX_DEPLOYMENT_TARGET=13.0
id=codes.luca.botchini-desktop
app="dist/Botchini Desktop.app"
target_dir="${CARGO_TARGET_DIR:-target}"

for tool in cargo cmake nasm; do
  command -v "$tool" >/dev/null || { echo "missing on PATH: $tool" >&2; exit 1; }
done

for target in aarch64-apple-darwin x86_64-apple-darwin; do
  rustup target add "$target"
  cargo build --release --locked --target "$target"
done

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
lipo -create -output "$app/Contents/MacOS/botchini-desktop" \
  "$target_dir/aarch64-apple-darwin/release/botchini-desktop" \
  "$target_dir/x86_64-apple-darwin/release/botchini-desktop"

icons=$(mktemp -d)/icon.iconset
mkdir "$icons"
for size in 16 32 128 256; do
  sips -z "$size" "$size" assets/icon.png --out "$icons/icon_${size}x${size}.png" >/dev/null
done
sips -z 32 32 assets/icon.png --out "$icons/icon_16x16@2x.png" >/dev/null
sips -z 64 64 assets/icon.png --out "$icons/icon_32x32@2x.png" >/dev/null
sips -z 256 256 assets/icon.png --out "$icons/icon_128x128@2x.png" >/dev/null
iconutil -c icns -o "$app/Contents/Resources/icon.icns" "$icons"

version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>$id</string>
  <key>CFBundleName</key><string>Botchini Desktop</string>
  <key>CFBundleExecutable</key><string>botchini-desktop</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>$MACOSX_DEPLOYMENT_TARGET</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

codesign --force --sign - --identifier "$id" --requirements "=designated => identifier \"$id\"" "$app"
codesign --verify --strict "$app"
rm -f dist/botchini-desktop-macos.zip
ditto -c -k --keepParent "$app" dist/botchini-desktop-macos.zip
ls -l dist/botchini-desktop-macos.zip
