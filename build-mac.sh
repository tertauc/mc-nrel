#!/usr/bin/env bash
# macOS（Intel x86_64）构建：cargo build + strip + UPX 压缩。
# 输出：dist/nrel-macos-x86_64
set -euo pipefail
cd "$(dirname "$0")"

TARGET="x86_64-apple-darwin"
# 缺少目标时先安装对应标准库。
rustup target add "$TARGET" >/dev/null 2>&1 || true

cargo build --release --target "$TARGET"

BIN="target/$TARGET/release/nrel"
if [ ! -f "$BIN" ]; then
    echo "找不到构建产物：$BIN" >&2
    exit 1
fi

# 去掉符号表，进一步减小体积。
strip "$BIN" 2>/dev/null || true

# UPX 对 Mach-O 的支持有限，失败时保留已 strip 的二进制。
if command -v upx >/dev/null 2>&1; then
    upx --lzma -9 "$BIN" || echo "UPX 压缩失败，保留已 strip 的二进制。" >&2
else
    echo "未找到 upx，已跳过压缩；brew install upx 后可进一步减小体积。" >&2
fi

mkdir -p dist
DEST="dist/nrel-macos-x86_64"
cp "$BIN" "$DEST"
chmod +x "$DEST"
echo "output: $DEST ($(wc -c < "$DEST" | tr -d ' ') bytes)"
