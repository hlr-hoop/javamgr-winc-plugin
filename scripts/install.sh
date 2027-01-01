#!/bin/sh
# 把当前平台的插件二进制原子安装到 winc 插件目录。
# 为什么需要原子安装：
#   之前用 shutil.copyfile 原地覆写正在被 winc 加载的 javamgr，
#   文件的 inode 被改写，内核按页校验 code signature 时失败（CODESIGNING / Invalid Page），
#   新加载的进程被 SIGKILL，面板直接打不开。
#   这里改成：写入同目录临时文件 -> sync -> 校验签名/可执行 -> mv 原子替换。
set -e

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

case "$(uname)" in
  Darwin)
    SRC="$ROOT/plugins/javamgr/.winc-bin/javamgr"
    DST_DIR="$HOME/Library/Application Support/winc/plugins/hlr-hoop.javamgr/.winc-bin"
    DST="$DST_DIR/javamgr"
    ;;
  Linux)
    SRC="$ROOT/plugins/javamgr/.winc-bin/javamgr"
    DST_DIR="$HOME/.local/share/winc/plugins/hlr-hoop.javamgr/.winc-bin"
    DST="$DST_DIR/javamgr"
    ;;
  *)
    echo "install.sh: 当前平台 ($(uname)) 未定义 winc 插件目录，请手动拷贝 $ROOT/plugins/javamgr/.winc-bin/javamgr.exe 到目标插件 .winc-bin 目录" >&2
    exit 1
    ;;
esac

if [ ! -f "$SRC" ]; then
  echo "install.sh: 找不到构建产物 $SRC，请先运行 ./build.sh" >&2
  exit 1
fi

mkdir -p "$DST_DIR"
TMP="$DST.tmp.$$"
cp "$SRC" "$TMP"
chmod 755 "$TMP"
sync

# 安装前先确认这份二进制能被内核正常加载执行（被 SIGKILL 的坏文件会在此暴露）。
if ! printf '%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  | JAVAMGR_HOME="$(mktemp -d)" "$TMP" --mcp 2>/dev/null | grep -q '"serverInfo"'; then
  rm -f "$TMP"
  echo "install.sh: 新二进制启动校验失败，已放弃安装" >&2
  exit 1
fi

mv -f "$TMP" "$DST"
echo "installed: $DST"
shasum -a 256 "$DST" 2>/dev/null || sha256sum "$DST"
