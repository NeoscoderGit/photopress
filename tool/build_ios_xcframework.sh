#!/usr/bin/env bash
# Build the Rust engine as PhotoPressRust.xcframework (dynamic framework) for Swift Package Manager.
# Usage: tool/build_ios_xcframework.sh [--zip <out.zip>]   (macOS with Xcode and rustup only)
set -euo pipefail

zip_out=""
if [ "${1:-}" = "--zip" ]; then
  zip_out="${2:?--zip needs an output path}"
  case "$zip_out" in /*) ;; *) zip_out="$PWD/$zip_out" ;; esac
fi

flutter_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
# Same lookup as the podspec: monorepo crate/, else the staged pub package rust/.
if [ -d "$flutter_dir/../crate/bindings/flutter" ]; then
  ws="$(cd "$flutter_dir/../crate" && pwd)"
else
  ws="$(cd "$flutter_dir/rust" && pwd)"
fi
[ -d "$ws/bindings/flutter" ] || { echo "crate not found under $ws" >&2; exit 1; }

version="$(sed -n 's/^version:[[:space:]]*\([^[:space:]]*\)[[:space:]]*$/\1/p' "$flutter_dir/pubspec.yaml" | head -1)"
[ -n "$version" ] || { echo "no version in pubspec.yaml" >&2; exit 1; }
short="${version%%[-+]*}"

name=PhotoPressRust
out="$flutter_dir/ios/photopress/Frameworks"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

export IPHONEOS_DEPLOYMENT_TARGET=13.0
# libaom on x86_64-apple-ios needs this toolchain file (Mach-O nasm objects). The monorepo sets it in
# crate/.cargo/config.toml, but pub.dev drops dot-folders, so default it here for the staged package.
: "${CMAKE_TOOLCHAIN_FILE_x86_64_apple_ios:=$ws/bindings/flutter/ios-sim-x86_64.cmake}"
export CMAKE_TOOLCHAIN_FILE_x86_64_apple_ios
targets="aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios"
for t in $targets; do
  (cd "$ws" && cargo build --release -p photopress-flutter --target "$t")
done

# Wrap one dylib as $1/PhotoPressRust.framework.
make_framework() {
  local dylib="$1" dest="$2"
  local fw="$dest/$name.framework"
  mkdir -p "$fw"
  cp "$dylib" "$fw/$name"
  install_name_tool -id "@rpath/$name.framework/$name" "$fw/$name"
  cat > "$fw/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>$name</string>
  <key>CFBundleIdentifier</key><string>dev.photopress.rust</string>
  <key>CFBundleName</key><string>$name</string>
  <key>CFBundlePackageType</key><string>FMWK</string>
  <key>CFBundleShortVersionString</key><string>$short</string>
  <key>CFBundleVersion</key><string>$short</string>
  <key>MinimumOSVersion</key><string>13.0</string>
</dict>
</plist>
PLIST
  strip -x "$fw/$name"
  nm -gU "$fw/$name" | grep -q frb_pde_ffi_dispatcher_primary \
    || { echo "frb symbols missing in $fw/$name" >&2; exit 1; }
}

lib=libphotopress_flutter.dylib
mkdir -p "$work/device" "$work/sim"
cp "$ws/target/aarch64-apple-ios/release/$lib" "$work/device-raw.dylib"
lipo -create "$ws/target/aarch64-apple-ios-sim/release/$lib" \
  "$ws/target/x86_64-apple-ios/release/$lib" -output "$work/sim-raw.dylib"
make_framework "$work/device-raw.dylib" "$work/device"
make_framework "$work/sim-raw.dylib" "$work/sim"

rm -rf "$out/$name.xcframework"
mkdir -p "$out"
xcodebuild -create-xcframework \
  -framework "$work/device/$name.framework" \
  -framework "$work/sim/$name.framework" \
  -output "$out/$name.xcframework"
echo "built $out/$name.xcframework"

if [ -n "$zip_out" ]; then
  rm -f "$zip_out"
  (cd "$out" && ditto -c -k --keepParent "$name.xcframework" "$zip_out")
  echo "zip: $zip_out"
  echo "checksum: $(swift package compute-checksum "$zip_out")"
fi
