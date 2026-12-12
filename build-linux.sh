#!/usr/bin/env bash
# Linux 构建：cargo build + strip + UPX 压缩。
# 输出：dist/nrel-linux-<arch>
set -euo pipefail
cd "$(dirname "$0")"

cargo build --release

BIN="target/release/nrel"
if [ ! -f "$BIN" ]; then
    echo "找不到构建产物：$BIN" >&2
    exit 1
fi

# 去掉符号表，进一步减小体积。
strip "$BIN" 2>/dev/null || true

# 与 Windows 构建一致：UPX 最高压缩。
if command -v upx >/dev/null 2>&1; then
    upx --lzma -9 "$BIN"
else
    echo "未找到 upx，已跳过压缩；安装 upx 后可获得与 Windows 接近的体积。" >&2
fi

case "$(uname -m)" in
    x86_64|amd64) ARCH=x86_64 ;;
    aarch64|arm64) ARCH=arm64 ;;
    i?86) ARCH=x86 ;;
    arm*) ARCH=arm ;;
    *) ARCH="$(uname -m)" ;;
esac

mkdir -p dist
DEST="dist/nrel-linux-$ARCH"
cp "$BIN" "$DEST"
chmod +x "$DEST"
echo "output: $DEST ($(wc -c < "$DEST" | tr -d ' ') bytes)"
