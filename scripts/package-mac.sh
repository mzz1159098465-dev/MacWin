#!/bin/bash
set -euo pipefail
root="${1:-target/package}"
app="$root/MacWin.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
install -m 755 "${MACWIN_BIN:-target/release/macwin}" "$app/Contents/MacOS/macwin"
install -m 644 assets/MacWin.icns "$app/Contents/Resources/MacWin.icns"
version=$(awk -F'"' '/^version = "/ { print $2; exit }' Cargo.toml)
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]]
# macOS bundle version fields are numeric; the executable reports full SemVer.
bundle_version="${version%%-*}"
cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>macwin</string>
<key>CFBundleIconFile</key><string>MacWin.icns</string>
<key>CFBundleName</key><string>MacWin</string>
<key>CFBundleIdentifier</key><string>dev.macwin.desktop</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>$bundle_version</string>
<key>CFBundleVersion</key><string>$bundle_version</string>
<key>MacWinReleaseVersion</key><string>$version</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>发现局域网中的 MacWin 设备并与已配对电脑共享键鼠、剪贴板和文件。</string>
</dict></plist>
PLIST
codesign --force --sign - "$app"
codesign --verify --strict "$app"
cp README.md "$root/"
