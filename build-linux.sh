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

# 先去掉全部符号表。
strip --strip-all "$BIN" 2>/dev/null || strip "$BIN" 2>/dev/null || true

# ELF 上 UPX 的 LZMA 压缩率最高，优先使用。
if command -v upx >/dev/null 2>&1; then
    upx --lzma -9 "$BIN"
else
    # 没有 UPX 时，用 sstrip 去掉节头，比单独 strip 更小一些。
    if command -v sstrip >/dev/null 2>&1; then
        sstrip "$BIN" || true
        echo "未找到 upx，已用 sstrip 压缩；安装 upx 可进一步减小体积。" >&2
    else
        echo "未找到 upx，仅做了 strip；安装 upx 可获得最小体积。" >&2
    fi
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
