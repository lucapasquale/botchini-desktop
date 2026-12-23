#!/bin/sh
# Builds dist/botchini-desktop.exe from macOS or Linux.
#
# Needs on PATH: rustup's cargo, cmake, nasm (without it the video encoder is several
# times slower) and llvm-mingw's bin/ (https://github.com/mstorsjo/llvm-mingw/releases).
set -eu
cd "$(dirname "$0")/.."
target=x86_64-pc-windows-gnullvm

for tool in cargo cmake nasm x86_64-w64-mingw32-clang; do
  command -v "$tool" >/dev/null || { echo "missing on PATH: $tool" >&2; exit 1; }
done

rustup target add "$target"
cargo build --release --locked --target "$target"
exe="${CARGO_TARGET_DIR:-target}/$target/release/botchini-desktop.exe"

# A toolchain DLL would be missing on every other machine
if x86_64-w64-mingw32-objdump -p "$exe" | grep -i 'DLL Name: lib'; then
  echo "the .exe depends on a DLL that Windows doesn't have" >&2
  exit 1
fi

mkdir -p dist
cp "$exe" dist/
ls -l dist/botchini-desktop.exe
