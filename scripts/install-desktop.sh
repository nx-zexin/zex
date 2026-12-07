#!/usr/bin/env bash
# 把已编译的 zex 装成桌面应用：可执行文件 + 图标 + .desktop 入口。
#
# 只装到用户目录（~/.local），不碰 /usr —— 不需要 sudo，卸载就是删几个文件。
# 用法：scripts/install-desktop.sh [--uninstall]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_SRC="$ROOT/target/release/zex"
BIN_DST="$HOME/.local/bin/zex"
ICON_SRC="$ROOT/assets/icon"
ICON_ROOT="$HOME/.local/share/icons/hicolor"
DESKTOP_DIR="$HOME/.local/share/applications"
DESKTOP_FILE="$DESKTOP_DIR/zex.desktop"
SIZES=(16 24 32 48 64 128 256 512 1024)

if [[ "${1:-}" == "--uninstall" ]]; then
    rm -f "$BIN_DST" "$DESKTOP_FILE"
    for size in "${SIZES[@]}"; do
        rm -f "$ICON_ROOT/${size}x${size}/apps/zex.png"
    done
    rm -f "$ICON_ROOT/scalable/apps/zex.svg"
    command -v update-desktop-database >/dev/null && update-desktop-database "$DESKTOP_DIR" 2>/dev/null || true
    command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$ICON_ROOT" 2>/dev/null || true
    echo "已卸载 zex"
    exit 0
fi

if [[ ! -x "$BIN_SRC" ]]; then
    echo "找不到 $BIN_SRC，先跑 cargo build --release" >&2
    exit 1
fi

mkdir -p "$HOME/.local/bin" "$DESKTOP_DIR"

# 复制而不是软链：target/ 会被 cargo clean 清掉，桌面入口不能跟着失效
install -m 755 "$BIN_SRC" "$BIN_DST"

for size in "${SIZES[@]}"; do
    src="$ICON_SRC/zex-${size}.png"
    [[ -f "$src" ]] || continue
    dir="$ICON_ROOT/${size}x${size}/apps"
    mkdir -p "$dir"
    install -m 644 "$src" "$dir/zex.png"
done
if [[ -f "$ICON_SRC/zex.svg" ]]; then
    mkdir -p "$ICON_ROOT/scalable/apps"
    install -m 644 "$ICON_SRC/zex.svg" "$ICON_ROOT/scalable/apps/zex.svg"
fi

# 启动时的工作目录给 $HOME：从 wofi 启动时 cwd 是 / ，
# 相对路径的配置读写会跑到根目录去
cat > "$DESKTOP_FILE" << DESKTOP
[Desktop Entry]
Type=Application
Name=Zex
Name[zh_CN]=Zex
Comment=桌面数字助理
Comment[zh_CN]=桌面数字助理
Exec=$BIN_DST
Path=$HOME
Icon=zex
Terminal=false
Categories=Utility;
Keywords=ai;assistant;数字助理;聊天;
StartupWMClass=zex
DESKTOP

chmod 644 "$DESKTOP_FILE"

command -v update-desktop-database >/dev/null && update-desktop-database "$DESKTOP_DIR" 2>/dev/null || true
command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$ICON_ROOT" 2>/dev/null || true

echo "已安装："
echo "  可执行文件  $BIN_DST"
echo "  桌面入口    $DESKTOP_FILE"
echo "  图标        $ICON_ROOT/{16..1024}/apps/zex.png + scalable/apps/zex.svg"
