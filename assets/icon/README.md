# 图标

## 一句话

一条丝带折成字母 Z：上横、右上到左下的粗斜段、向左下展开的下横，
三段折面靠青蓝紫渐变和叠压阴影表现厚度。

## 几何

形状取自 `gen/B_transparent/master/zex-icon.png`（由 AI 生成，
见下面「来历」），轮廓是从 alpha 通道降采样逐行描出来再连成贝塞尔的近似。

```
上横   顶边带弧度、左低右高，右端向下折回
斜段   右上 → 左下的粗带，压在上横下横之间
下横   从左下展开的一大块，右端上翘收尾
```

折面之间的遮挡关系是重点：斜段压住上横的右下角和下横的左段，
压住的区域用半透明深色叠一层。少了这层，三段会读成三根独立笔画，
而不是一条连续折出来的带子。

## 配色

| 位置 | 起 | 止 |
|---|---|---|
| 上横 | `#8FE9F2` 亮青 | `#1A2580` 深蓝 |
| 斜段 | `#3B5FD8` | `#4A3BE0`，中段 `#5CCBF2` 最亮 |
| 下横 | `#2551B8` 深蓝 | `#B65BE8` 亮紫 |

底板透明，没有背景色 —— 图标要能放在任何主题色上。

## 文件

| 文件 | 用途 |
|---|---|
| `zex-256.png` 及以上 | **当前生效的图标**，透明底，由 `gen/B_transparent` 生成 |
| `zex-16/24/32.png` | 由 1024 母版 Lanczos 缩到目标尺寸，与大盘统一为丝带版 |
| `zex.svg` / `zex-small.svg` | 旧版的矢量源，目前**不再用于渲染 PNG**，保留作为历史 |
| `zex-titlebar.png` | 48px，标题栏小图 |
| `ref-z.png` | 生成时的参考图（本地留档，**不入库**） |
| `gen/` | 生成过程留档，见下（**不入库**） |
| `../linux/` | `.desktop` 与安装脚本 |

**小尺寸曾经保留旧标志**：丝带的细斜段在 16px 下只剩不到两个像素，早期
判断是"会糊成色块"，所以 16/24/32 一度继续用笔画加粗的几何 Z/X 标志。

后来改成统一：任务栏（KDE 面板取 32px、Windows 取 32/48）显示的是这几档，
两套图标并存的结果是**窗口里是新丝带、任务栏里是旧标志**，比"微微发糊"
更让人困惑。现在三档都从母版缩放，实测 32px 有 720 种颜色、24px 413 种，
渐变纹理仍在，没有退化成色块。

如果将来觉得 16px 仍不够清晰，正确做法是为丝带单独画一档「加粗小尺寸版」，
而不是回退到另一套图形。

## 来历

原图是 AI 生成的（火山方舟 Seedream 5.5），参考图 `ref-z.png`：

```bash
python3 ~/.zex/skills/volcengine-image-gen/gen.py \
  --prompt "以图1为唯一参考，生成一个透明背景的应用图标。……" \
  -i assets/icon/ref-z.png --size 2K --background transparent
```

生成物在 `gen/` 下，`master/zex-icon.png` 是 trim + 居中后的 1024 母版，
`sizes/` 是从它切出来的一套。

`master/zex-ribbon.svg` 是照着位图重画的矢量近似版 —— **没有采用**：
立体折叠的渐变和遮挡用 SVG 路径没法精确复刻，做出来只是「像但不对」。
所以安装脚本不装 SVG，只装 PNG。

## 重新生成

```bash
cd assets/icon
# 从母版切各尺寸
for s in 48 64 128 256 512 1024; do
  magick gen/B_transparent/master/zex-icon.png -filter Lanczos -resize ${s}x${s} zex-$s.png
done
```

## 接进系统

**X11**：`WindowOptions.icon` 直接给像素（`zex-app` 的 `window_icon()`，
嵌入 `zex-256.png`）。

**Wayland**：窗口图标不在进程里设置 —— compositor 按窗口的 `app_id`
（代码里是 `"zex"`）去找同名 `.desktop`，再按其中的 `Icon=zex` 到图标
主题里查。所以需要：

```bash
assets/linux/install-icon.sh
```

装完重启应用即可。`app_id`、`.desktop` 文件名、`StartupWMClass` 三者
必须是同一个名字，对不上就没有图标。
