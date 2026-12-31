#!/bin/sh
# 构建 javamgr 插件：release 编译 + 测试 + 拷贝二进制到 plugin/bin/。
set -e
cd "$(dirname "$0")/javamgr"

echo "== cargo test =="
cargo test

echo "== cargo build --release =="
cargo build --release

cd ..
if [ "$(uname)" = "Darwin" ]; then
    mkdir -p plugin/bin/macos
    cp javamgr/target/release/winc-javamgr plugin/bin/macos/javamgr
elif [ "$(uname)" = "Linux" ]; then
    mkdir -p plugin/bin/linux
    cp javamgr/target/release/winc-javamgr plugin/bin/linux/javamgr
else
    mkdir -p plugin/bin/windows
    cp javamgr/target/release/winc-javamgr.exe plugin/bin/windows/javamgr.exe
fi

echo "== plugin/ =="
ls -R plugin
echo "OK"
