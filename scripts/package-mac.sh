#!/bin/bash
set -euo pipefail
root="${1:-target/package}"
app="$root/MacWin.app"
mkdir -p "$app/Contents/MacOS"
install -m 755 target/release/macwin "$app/Contents/MacOS/macwin"
cat > "$app/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>macwin</string>
<key>CFBundleName</key><string>MacWin</string>
<key>CFBundleIdentifier</key><string>dev.macwin.desktop</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.3.0</string>
<key>CFBundleVersion</key><string>3</string>
<key>NSHighResolutionCapable</key><true/>
<key>NSLocalNetworkUsageDescription</key><string>发现局域网中的 MacWin 设备并与已配对电脑共享键鼠、剪贴板和文件。</string>
</dict></plist>
PLIST
codesign --force --sign - "$app"
codesign --verify --strict "$app"
cp README.md "$root/"
