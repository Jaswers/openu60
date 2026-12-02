#!/bin/bash
# Packs the Mac installer so that a double-click works:
#   mac_zip.sh <built binary> <output dir>   ->  <output dir>/OpenU60-Installer-macOS-arm64.zip
# A bare binary from a browser download has no extension and loses its executable bit, so Finder
# hands it to TextEdit ("the document could not be opened"). A zip keeps the executable bit, and
# the .command extension makes Finder run the file in Terminal.
set -eu
BIN="$1"; OUT="$(cd "$2" && pwd)"
NAME="OpenU60-Installer-macOS-arm64"
W="$(mktemp -d)"; mkdir "$W/$NAME"
cp "$BIN" "$W/$NAME/OpenU60-Installer.command"; chmod 755 "$W/$NAME/OpenU60-Installer.command"
cat > "$W/$NAME/READ-ME-FIRST.txt" <<'TXT'
SIM 随行 / OpenU60 安装程序（Mac，Apple 芯片）

1. 双击 OpenU60-Installer.command，它会在「终端」里打开，按菜单数字操作。
2. 第一次 macOS 会拦住，提示「未打开」或「Apple 无法验证」：点「完成」，
   然后打开 系统设置 → 隐私与安全性，拉到最下面，点「仍要打开」，再输入开机密码。
   之后再双击就能直接运行。
   （这个程序没有购买 Apple 的签名，所以会有这一步。源码是公开的。）

不想去系统设置的话：打开「终端」，输入 xattr -c 加一个空格，把
OpenU60-Installer.command 拖进终端窗口，按回车。然后再双击它。

----

SIM Go / OpenU60 installer (Mac, Apple silicon)

1. Double-click OpenU60-Installer.command. It opens in Terminal; pick menu numbers.
2. The first time, macOS blocks it ("Not Opened" / "Apple could not verify"): click Done,
   open System Settings > Privacy & Security, scroll to the bottom, click "Open Anyway"
   and enter your Mac password. After that a double-click runs it.
   (The program is not signed with a paid Apple certificate. The source is public.)

Or, instead of System Settings: open Terminal, type xattr -c and a space, drag
OpenU60-Installer.command into the Terminal window, press Return. Then double-click it.
TXT
rm -f "$OUT/$NAME.zip"
# ditto writes what Archive Utility expects (modes kept, no resource-fork entries).
ditto -c -k --norsrc --noextattr --keepParent "$W/$NAME" "$OUT/$NAME.zip"
rm -rf "$W"
echo "$OUT/$NAME.zip"
