#!/usr/bin/env bash
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_BUNDLE="/Applications/LLMControl.app"
CONTENTS_DIR="$APP_BUNDLE/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
VENV_DIR="$HOME/.local/share/llmctl/fermion-venv"
BIN_LINK="$HOME/.local/bin/llmctl"
PYTHON_BIN="/opt/homebrew/opt/python@3.15/bin/python3.15"
FERMION_PKG="fermion-research>=0.3.37"
CARGO_FLAGS=()
if [ "${CARGO_OFFLINE:-0}" = "1" ]; then
  CARGO_FLAGS+=(--offline)
fi

echo "==> Checking permanent fermion-venv at $VENV_DIR"
if [ ! -x "$VENV_DIR/bin/fermion" ]; then
  mkdir -p "$(dirname "$VENV_DIR")"
  if command -v uv >/dev/null 2>&1; then
    if [ -x "$PYTHON_BIN" ]; then
      uv venv --python "$PYTHON_BIN" "$VENV_DIR"
    else
      uv venv "$VENV_DIR"
    fi
    uv pip install --python "$VENV_DIR/bin/python" "$FERMION_PKG"
  else
    BASE_PY="python3"
    if [ -x "$PYTHON_BIN" ]; then
      BASE_PY="$PYTHON_BIN"
    fi
    "$BASE_PY" -m venv "$VENV_DIR"
    "$VENV_DIR/bin/pip" install --upgrade pip
    "$VENV_DIR/bin/pip" install "$FERMION_PKG"
  fi
fi

echo "==> Running unit tests"
cargo test "${CARGO_FLAGS[@]}" --manifest-path "$PROJECT_DIR/Cargo.toml"

echo "==> Building release binary"
cargo build --release "${CARGO_FLAGS[@]}" --manifest-path "$PROJECT_DIR/Cargo.toml"

echo "==> Packaging $APP_BUNDLE"
rm -rf "$APP_BUNDLE"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
cp "$PROJECT_DIR/target/release/llmctl" "$MACOS_DIR/llmctl"
chmod +x "$MACOS_DIR/llmctl"

cat > "$CONTENTS_DIR/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key>
  <string>LLMControl</string>
  <key>CFBundleDisplayName</key>
  <string>LLMControl</string>
  <key>CFBundleIdentifier</key>
  <string>com.local.llmcontrol</string>
  <key>CFBundleVersion</key>
  <string>0.1.0</string>
  <key>CFBundleShortVersionString</key>
  <string>0.1.0</string>
  <key>CFBundleExecutable</key>
  <string>llmctl</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>LSMinimumSystemVersion</key>
  <string>26.0</string>
  <key>LSUIElement</key>
  <true/>
  <key>NSHighResolutionCapable</key>
  <true/>
</dict>
</plist>
PLIST

echo "==> Generating AppIcon.icns"
ICON_TMP="$(mktemp -d)"
trap 'rm -rf "$ICON_TMP"' EXIT
ICONSET="$ICON_TMP/AppIcon.iconset"
mkdir -p "$ICONSET"

python3 - "$ICON_TMP/base.png" <<'PY'
import math, struct, sys, zlib

out_path = sys.argv[1]
size = 1024
cx = cy = (size - 1) / 2.0
raw = bytearray()

for y in range(size):
    raw.append(0)
    for x in range(size):
        dx = x - cx
        dy = y - cy
        nx = abs(dx) / (size * 0.44)
        ny = abs(dy) / (size * 0.44)
        # Rounded squircle mask
        d_box = (nx ** 4.2 + ny ** 4.2) ** (1.0 / 4.2)
        if d_box > 1.0:
            raw.extend((0, 0, 0, 0))
            continue

        t = y / (size - 1)
        r = int(20 + 14 * (1 - t))
        g = int(24 + 22 * (1 - t))
        b = int(34 + 34 * (1 - t))

        dist = math.hypot(dx, dy)
        # Accent outer ring and glowing core
        if 205 <= dist <= 265:
            r, g, b = 76, 154, 255
        elif dist <= 125:
            r, g, b = 56, 193, 114
        elif 125 < dist < 155:
            mix = (155 - dist) / 30.0
            r = int(r * (1 - mix) + 56 * mix)
            g = int(g * (1 - mix) + 193 * mix)
            b = int(b * (1 - mix) + 114 * mix)

        alpha = 255 if d_box < 0.985 else int(255 * (1.0 - d_box) / 0.015)
        raw.extend((r, g, b, max(0, min(255, alpha))))

def chunk(tag, data):
    return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xffffffff)

png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(bytes(raw), 6))
png += chunk(b"IEND", b"")

with open(out_path, "wb") as f:
    f.write(png)
PY

for s in 16 32 128 256 512; do
  sips -z "$s" "$s" "$ICON_TMP/base.png" --out "$ICONSET/icon_${s}x${s}.png" >/dev/null
  s2=$((s * 2))
  sips -z "$s2" "$s2" "$ICON_TMP/base.png" --out "$ICONSET/icon_${s}x${s}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$RESOURCES_DIR/AppIcon.icns"

echo "==> Ad-hoc signing $APP_BUNDLE"
codesign --force --deep --sign - "$APP_BUNDLE"

echo "==> Creating symlink $BIN_LINK"
mkdir -p "$(dirname "$BIN_LINK")"
ln -sf "$MACOS_DIR/llmctl" "$BIN_LINK"

echo "==> Initializing config and syncing Pi models.json"
"$BIN_LINK" doctor || true

echo "==> Done! Launch with: open -a LLMControl"
