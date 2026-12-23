#!/usr/bin/env bash
# Builds dist/Tung.app and dist/Tung.zip, then replaces the installed
# copy and opens it. Run on macOS.
#
#   scripts/bundle-macos.sh                 this Mac's architecture
#   INSTALL=0 scripts/bundle-macos.sh       build only
#   APP_DIR=~/Applications scripts/…        install somewhere else
#   UNIVERSAL=1 scripts/bundle-macos.sh     Apple silicon and Intel
#   SIGN_ID="Developer ID Application: …"   sign with a real certificate
#
# Without SIGN_ID the app is signed ad hoc, and Gatekeeper blocks it on other
# Macs until the user allows it in System Settings > Privacy & Security.
set -euo pipefail
cd "$(dirname "$0")/.."

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
target_dir=${CARGO_TARGET_DIR:-target}
app=dist/Tung.app
rm -rf "$app" dist/Tung.zip
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"

if [[ ${UNIVERSAL:-0} == 1 ]]; then
  binaries=()
  for triple in aarch64-apple-darwin x86_64-apple-darwin; do
    rustup target add "$triple"
    cargo build --release --locked --bin bucket-gui --target "$triple"
    binaries+=("$target_dir/$triple/release/bucket-gui")
  done
  lipo -create -output "$app/Contents/MacOS/bucket-gui" "${binaries[@]}"
else
  cargo build --release --locked --bin bucket-gui
  cp "$target_dir/release/bucket-gui" "$app/Contents/MacOS/bucket-gui"
fi

cp assets/app/icon.icns "$app/Contents/Resources/icon.icns"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Tung</string>
  <key>CFBundleIdentifier</key><string>io.github.inkz-vj.tung</string>
  <key>CFBundleExecutable</key><string>bucket-gui</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

if [[ -n ${SIGN_ID:-} ]]; then
  codesign --force --options runtime --timestamp --sign "$SIGN_ID" "$app"
else
  codesign --force --sign - "$app"
fi
ditto -c -k --keepParent "$app" dist/Tung.zip
echo "dist/Tung.zip"

[[ ${INSTALL:-1} == 1 ]] || exit 0

id=io.github.inkz-vj.tung
app_dir=${APP_DIR:-/Applications}
installed=$app_dir/Tung.app
incoming=$app_dir/.Tung.app.new
mkdir -p "$app_dir"
if [[ ! -w $app_dir ]]; then
  echo "Cannot write to $app_dir. Try: APP_DIR=~/Applications $0" >&2
  exit 1
fi
if [[ -e $installed ]] && ! grep -q "$id" "$installed/Contents/Info.plist" 2>/dev/null; then
  echo "$installed is a different app, so it was not replaced." >&2
  exit 1
fi

# Copy first, so a failed copy leaves the old app in place.
rm -rf "$incoming"
ditto "$app" "$incoming"

# Running transfers are cancelled.
running='Tung\.app/Contents/MacOS/bucket-gui'
if pgrep -f "$running" >/dev/null; then
  echo "Closing the running app"
  pkill -f "$running" || true
  for _ in {1..50}; do
    pgrep -f "$running" >/dev/null || break
    sleep 0.1
  done
  if pgrep -f "$running" >/dev/null; then
    rm -rf "$incoming"
    echo "Tung is still running. Quit it and run this again." >&2
    exit 1
  fi
fi

rm -rf "$installed"
mv "$incoming" "$installed"

# The app was called Buckets before; don't leave that copy next to this one.
old=$app_dir/Tung.app
if grep -q "$id" "$old/Contents/Info.plist" 2>/dev/null; then
  rm -rf "$old"
  echo "Removed $old"
fi
echo "Installed $installed ($version)"
open "$installed"
