#!/bin/sh
# 构建 javamgr 插件：release 编译 + 测试 + 拷贝二进制到 plugins/javamgr/.winc-bin/（与线上插件布局一致）。
set -e
cd "$(dirname "$0")/javamgr"

echo "== cargo test =="
cargo test

echo "== cargo build --release =="
cargo build --release

cd ..
BIN_DIR="plugins/javamgr/.winc-bin"
mkdir -p "$BIN_DIR"
if [ "$(uname)" = "Windows_NT" ] || [ "${OS:-}" = "Windows_NT" ]; then
    cp javamgr/target/release/winc-javamgr.exe "$BIN_DIR/javamgr.exe"
elif [ "$(uname)" = "Darwin" ] || [ "$(uname)" = "Linux" ]; then
    cp javamgr/target/release/winc-javamgr "$BIN_DIR/javamgr"
    chmod 755 "$BIN_DIR/javamgr"
else
    echo "build.sh: 未知平台 $(uname)" >&2
    exit 1
fi

echo "== plugins/javamgr/.winc-bin =="
ls -la "$BIN_DIR"
echo "OK"
