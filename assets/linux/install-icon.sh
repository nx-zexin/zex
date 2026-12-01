#!/usr/bin/env bash
# 把图标和桌面入口装到当前用户目录（不需要 root）。
#
# Wayland 下窗口图标不在应用进程里设置 —— compositor 按窗口的 app_id
# 去找同名的 .desktop，再读其中的 Icon= 到图标主题里查。所以这三步：
#   1. 图标进 hicolor 主题（各尺寸各一份，compositor 按需挑）
#   2. .desktop 进 applications
#   3. 刷新缓存（不刷的话要等下次登录才生效）
#
# 只装位图，不装 SVG：现在的图标是一条折叠丝带，靠渐变和叠压阴影
# 表现体积，矢量版没法精确复刻（assets/icon/gen/.../zex-ribbon.svg
# 是照着位图重画的近似，没有采用）。hicolor 里放了 48~1024 这么多档，
# 桌面环境总能挑到合适的一档。
#
# 16/24/32 三档也由母版缩放而来，与大盘一致 —— 任务栏（KDE 面板取 32px）
# 显示的就是这几档，混用两套图标会让窗口与任务栏对不上，见 assets/icon/README.md。
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
icon_dir="$HOME/.local/share/icons/hicolor"
app_dir="$HOME/.local/share/applications"

for size in 16 24 32 48 64 128 256 512 1024; do
    src="$here/../icon/zex-$size.png"
    [ -f "$src" ] || continue
    install -Dm644 "$src" "$icon_dir/${size}x${size}/apps/zex.png"
done
install -Dm644 "$here/zex.desktop" "$app_dir/zex.desktop"

# 旧的 SVG 如果之前被装过，删掉 —— 否则它还留着旧的几何标志，
# 有些主题会优先选 scalable，导致显示和 PNG 对不上。
legacy_svg="$icon_dir/scalable/apps/zex.svg"
[ -f "$legacy_svg" ] && rm -f "$legacy_svg"

command -v gtk-update-icon-cache >/dev/null && gtk-update-icon-cache -f -t "$icon_dir" >/dev/null 2>&1 || true
command -v update-desktop-database >/dev/null && update-desktop-database "$app_dir" >/dev/null 2>&1 || true

echo "已安装："
echo "  图标  $icon_dir/*/apps/zex.png"
echo "  入口  $app_dir/zex.desktop"
