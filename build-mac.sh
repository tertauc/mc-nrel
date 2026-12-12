#!/usr/bin/env bash
# macOS（Intel x86_64）构建。
# 输出：dist/nrel-macos-x86_64
set -euo pipefail
cd "$(dirname "$0")"

TARGET="x86_64-apple-darwin"

# 缺少目标时先安装对应标准库。
rustup target add "$TARGET" >/dev/null 2>&1 || true

# 让链接器丢弃没有被引用的代码段。
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-dead_strip"

cargo build --release --target "$TARGET"

BIN="target/$TARGET/release/nrel"
if [ ! -f "$BIN" ]; then
    echo "找不到构建产物：$BIN" >&2
    exit 1
fi

# 去掉符号表，-x 会连同本地符号一起移除。
strip -x "$BIN" 2>/dev/null || strip "$BIN" 2>/dev/null || true

# UPX 自 4.2.0 起已停用 macOS 支持，这里仅在系统里存在旧版 UPX 时尝试一次。
if command -v upx >/dev/null 2>&1; then
    upx --lzma -9 "$BIN" || upx --best "$BIN" \
        || echo "当前 UPX 不支持 Mach-O，已保留 strip 后的二进制。" >&2
else
    echo "未找到 upx；UPX 自 4.2.0 起已停用 macOS 支持，strip 后的体积即当前最佳。" >&2
fi

mkdir -p dist
DEST="dist/nrel-macos-x86_64"
cp "$BIN" "$DEST"
chmod +x "$DEST"
echo "output: $DEST ($(wc -c < "$DEST" | tr -d ' ') bytes)"
