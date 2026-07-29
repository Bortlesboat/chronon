#!/usr/bin/env bash

set -euo pipefail

if [[ "${OSTYPE:-}" != darwin* ]]; then
  echo "This script is only for macOS." >&2
  exit 1
fi

python="${1:?usage: codesign_macos_python.sh <python>}"
real="$("$python" -c 'import os, sys; print(os.path.realpath(sys.executable))')"
bindir="$(dirname "$real")"
plist="${RUNNER_TEMP:?}/get_task_allow.plist"

cat > "$plist" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.cs.debugger</key>
    <true/>
    <key>com.apple.security.cs.disable-library-validation</key>
    <true/>
    <key>com.apple.security.get-task-allow</key>
    <true/>
</dict>
</plist>
EOF

signed=0
for binary in \
  "$bindir"/python* \
  "$bindir"/../Resources/Python*.app/Contents/MacOS/Python*
do
  if [[ -f "$binary" ]] && file "$binary" | grep -q "Mach-O"; then
    echo "Re-signing $binary for debugger access"
    sudo -n codesign --force --options runtime --sign - \
      --entitlements "$plist" "$binary"
    codesign -d --entitlements :- "$binary" 2>/dev/null | \
      /usr/bin/python3 -c 'import plistlib, sys; entitlements = plistlib.loads(sys.stdin.buffer.read()); assert entitlements.get("com.apple.security.cs.debugger") is True; assert entitlements.get("com.apple.security.cs.disable-library-validation") is True; assert entitlements.get("com.apple.security.get-task-allow") is True'
    signed=$((signed + 1))
  fi
done

test "$signed" -gt 0
