//! Zex GUI 二进制。
//!
//! 视觉按参考设计稿实现：浅色主题、橙色品牌色、左侧会话栏、
//! 文档流消息、独立工具调用卡片、内嵌审批条。
//!
//! 双世界桥接的 UI 侧（ADR-002）：gpui 主线程只做渲染与输入，
//! 内核在独立 tokio 线程里跑，两者用 channel 通信。

// Windows：不要那个黑色控制台窗口。
//
// 没有这一行，rustc 默认把二进制编成 console 子系统 —— 双击 exe 会先弹出
// 一个终端停在后面，用户看到的第一个东西就是个黑框。GUI 程序要的是
// windows 子系统。
//
// 这里不分 debug/release：既然日志已经落到 `~/.zex/logs/zex.log`（见
// `zex_app::log_file`），就不必再靠控制台看输出了。调试要看实时日志：
//
//     tail -f ~/.zex/logs/zex.log        # Linux / macOS
//     Get-Content $HOME\.zex\logs\zex.log -Wait -Tail 50   # PowerShell
#![cfg_attr(windows, windows_subsystem = "windows")]
// 测试代码允许 unwrap/expect：断言失败就该 panic，生产代码里才禁止。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::VecDeque;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::Icon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::hover_card::HoverCard;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::ContextMenuExt as _;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};
use gpui_kit::component::text::{TextView, TextViewStyle, markdown};
use gpui_kit::*;

use tokio::sync::mpsc;
use zex_agent::ApprovalBroker;
use zex_app::theme::{self, palette};
use zex_core::{ApprovalId, ApprovalRequest, CoreEvent, RememberScope, UiCommand, Usage};

/// 界面快捷键动作。
///
/// `InterruptTask`：Esc 中断当前任务。
/// `HistoryPrev`/`HistoryNext`：输入框为空时 ↑↓ 回溯指令历史。
mod keys {
    #![allow(missing_docs)]
    gpui_kit::actions!(zex, [InterruptTask, HistorySearch]);
}
use keys::{HistorySearch, InterruptTask};

// ─── 配色 ───
//
// 颜色不在这里定义：从 `zex_app::theme::palette()` 取语义名
// （`rgb(palette().text)`）。换一套配色 = 换一个 `Palette`，渲染代码不动。
const MONO: &str = "JetBrains Mono";

/// 消息正文字号与行高。
///
/// 界面里读得最多的字就是它。行高按 1.65 倍取（14 × 1.65 ≈ 23）：
/// 长段落（模型回复动辄两三屏）靠行距分隔比靠字号堆砌舒服得多。
const MSG_FONT: f32 = 14.0;
const MSG_LINE: f32 = 23.0;
/// 用户自己敲的那句话，比模型回复略大一点，便于回看时定位。
const USER_FONT: f32 = 14.5;

/// 信息流主内容的最大宽度。
///
/// 再宽，长段落一眼扫不完，视线要在两端来回跑。
const CONTENT_MAX_W: f32 = 960.0;

/// 工作台里嵌一个完整应用时的默认高度（逻辑像素）。
///
/// 应用是整屏界面，塞进 140px 的卡片高度里等于什么都看不见；
/// 360 大约是"能用，但还留得下工作台其它内容"的折中。
const APP_PANEL_HEIGHT: u32 = 360;
/// 信息流左侧那一列定位刻度的宽度。
///
/// 输入框要让开这一列，才能和正文左边缘对齐 —— 所以它得是个常量，
/// 不能在两处各写一个数字。
const NAV_RAIL_W: f32 = 34.0;
/// 导航条每条刻度占的高度：6px 行高 + 4px 间距。
const RAIL_ROW_H: f32 = 10.0;
/// 滑动窗口最多显示几条刻度。
const RAIL_MAX: usize = 30;
/// 翻页按钮一次移动几条。
const RAIL_STEP: usize = 10;
/// 信息流每行左右的内边距。
const FEED_PAD_X: f32 = 32.0;

/// 右侧面板默认宽度，以及拖拽的上下限。
const DEFAULT_PANEL_WIDTH: f32 = 420.0;
const MIN_PANEL_WIDTH: f32 = 320.0;
const MAX_PANEL_WIDTH: f32 = 900.0;
/// 组里的一步：一次调用 + 它的结果。
#[derive(Clone)]
struct ToolStep {
    name: String,
    args: String,
    risk: String,
    /// `None` 表示还没出结果（正在跑，或这一轮被中断了）。
    result: Option<ToolOutcome>,
    /// 给人看的参数视图。
    ///
    /// `args` 是给复制和排查用的原始 JSON，但直接摊在卡片上没人读得下去 ——
    /// 写文件的 content 被压成一行空格串，shell 的命令裹在两层引号里。
    /// 这里按工具类型预先算好一份人读的形态。
    preview: Option<ToolPreview>,
    /// `show_image` 的图片源（本地绝对路径或图片 URL）。
    ///
    /// 单独存一份而不是渲染时再解 `args`：这张图要异步加载、
    /// 要能点开，随时从 JSON 里掏容易和参数格式脱节。
    image_src: Option<String>,
}

/// 工具参数的"人话"形态。
#[derive(Clone)]
enum ToolPreview {
    /// 写入新文件：直接看内容。
    Write {
        /// 按扩展名取的高亮语言。
        lang: String,
        body: String,
    },
    /// 覆盖已有文件：看差异比看全文有用得多。
    Diff { lines: Vec<DiffLine> },
    /// 执行命令：命令本身，不需要 JSON 外壳。
    Command {
        text: String,
        /// 模型自述这条命令要做什么。只用于显示。
        about: Option<String>,
    },
}

/// diff 里的一行。
#[derive(Clone)]
struct DiffLine {
    kind: DiffKind,
    text: String,
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum DiffKind {
    /// 未改动，作为上下文保留。
    Same,
    Removed,
    Added,
}

/// 工具执行结果。
#[derive(Clone)]
struct ToolOutcome {
    ok: bool,
    output: String,
}

/// 信息流里一张图的加载状态。
///
/// 三态而不是 `Option`：失败要能说清楚为什么（链接挂了 / 不是图片），
/// 否则用户只看到一个永远转不完的占位。
#[derive(Clone)]
enum ShownImage {
    /// 正在读文件或下载。
    Loading,
    /// 已解码，可以直接画。
    Ready(std::sync::Arc<gpui::Image>),
    /// 加载失败，附带原因。
    Failed(String),
}

/// 全屏看图。
struct ImageViewer {
    /// 图片源（本地绝对路径或 URL），也是缓存里的键。
    source: String,
    /// 缩放倍数。1.0 = 原始大小（但不超过窗口）。
    zoom: f32,
    /// 拖动偏移。(0, 0) = 图片居中。
    ///
    /// 放大之后一张截图往往比视口大好几倍，只能看到中间一块。
    /// 偏移量把"想看的那一块"挪到眼前。
    pan: Point<Pixels>,
    /// 是否正在拖动。按住左键移动时置位。
    dragging: bool,
    /// 按下时的鼠标位置。
    drag_from: Point<Pixels>,
    /// 按下时的偏移量。拖动算的是相对量，不记录起点会越拖越快。
    pan_from: Point<Pixels>,
}

impl ImageViewer {
    /// 缩放上下限。
    ///
    /// 下限卡在 0.1：再小就只剩一个点，用户会以为图没加载出来。
    /// 上限 8 倍够看清截图里的字，再往上像素就糊成方块了。
    const MIN_ZOOM: f32 = 0.1;
    const MAX_ZOOM: f32 = 8.0;

    /// 图片显示区占窗口的比例。
    ///
    /// 渲染和拖动钳制必须用同一组数字，否则拖到边上会先"空转"
    /// 一段距离才停 —— 因为两边算出来的边界不一样。
    const VIEW_W_RATIO: f32 = 0.92;
    const VIEW_H_RATIO: f32 = 0.82;

    fn new(source: String) -> Self {
        Self {
            source,
            zoom: 1.0,
            pan: point(px(0.0), px(0.0)),
            dragging: false,
            drag_from: point(px(0.0), px(0.0)),
            pan_from: point(px(0.0), px(0.0)),
        }
    }

    /// 按倍数缩放，夹在上下限之间。
    fn zoomed(&self, factor: f32) -> f32 {
        (self.zoom * factor).clamp(Self::MIN_ZOOM, Self::MAX_ZOOM)
    }

    /// 图片当前显示的像素尺寸。
    ///
    /// 用**确定值**而不是 `max_*`：只给上限的话，一张 300px 的小图
    /// 在 100%→200% 之间根本不变，看起来就像"缩放没反应"。
    fn img_size(&self) -> (f32, f32) {
        (
            (900.0 * self.zoom).clamp(80.0, 6000.0),
            (650.0 * self.zoom).clamp(60.0, 4000.0),
        )
    }

    /// 把偏移夹住，保证图片边缘不会离开视口边缘。
    ///
    /// 两个方向各自算"多出来的那一半"：图片比视口大多少，就能拖多远。
    /// 图片比视口小时上限是 0，也就拖不动 —— 否则能把图拖出屏幕外，
    /// 用户只会看到一片空白，还以为图没了。
    fn clamp_pan(pan: Point<Pixels>, img: (f32, f32), view: (f32, f32)) -> Point<Pixels> {
        let max_x = ((img.0 - view.0) / 2.0).max(0.0);
        let max_y = ((img.1 - view.1) / 2.0).max(0.0);
        point(
            px(f32::from(pan.x).clamp(-max_x, max_x)),
            px(f32::from(pan.y).clamp(-max_y, max_y)),
        )
    }
}

/// 在**捕获阶段**接管滚轮事件的包装元素。
///
/// 为什么需要它：消息流用的虚拟列表在 capture 阶段就处理滚动并可能
/// 截断事件，普通 `div().on_scroll()` 走的是 bubble —— 等轮到弹窗时，
/// 这次滚轮早被列表吃掉了。捕获阶段是自顶向下派发的，弹窗在最上层，
/// 所以能先拿到，再把事件截住不往下传（弹窗开着时滚轮不该滚动对话）。
type WheelHandler = std::rc::Rc<dyn Fn(&ScrollEvent, &mut Window, &mut App)>;

struct WheelCapture<E> {
    id: ElementId,
    child: E,
    handler: WheelHandler,
}

// `IntoElement` 不在这里写：gpui 有 `impl<T: Element> IntoElement for T`
// 的 blanket 实现，`WheelCapture<E: Element>` 已经自动获得它。
// 早期版本手写过一份，升级到 gpui-kit 0.11 后与之冲突（E0119）。

impl<E: Element> Element for WheelCapture<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = (E::PrepaintState, Hitbox, Bounds<Pixels>);

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.child.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let child = self
            .child
            .prepaint(id, inspector_id, bounds, layout, window, cx);
        // 兜底：万一布局还是给了个空矩形，就按整窗算。
        // 空 hitbox 永远不会命中，滚轮会静默地穿透到下层 ——
        // 这种失败不报错，只能靠这里挡一道。
        let bounds = if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
            Bounds {
                origin: point(px(0.0), px(0.0)),
                size: window.viewport_size(),
            }
        } else {
            bounds
        };
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static PREPAINTED: AtomicBool = AtomicBool::new(false);
            if !PREPAINTED.swap(true, Ordering::Relaxed) {
                tracing::warn!(?bounds, "wheel-capture: prepaint 首次执行");
            }
        }
        (child, hitbox, bounds)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (child_state, _hitbox, _) = prepaint;
        let handler = self.handler.clone();
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static PAINTED: AtomicBool = AtomicBool::new(false);
            if !PAINTED.swap(true, Ordering::Relaxed) {
                tracing::warn!("wheel-capture: paint 首次执行（元素在渲染树里）");
            }
        }
        // 只处理这一帧的滚轮。`on_mouse_event` 的监听器每帧重建，
        // 所以弹窗关掉之后就不用再收拾。
        //
        // 不查 hitbox：`window.on_mouse_event` 的监听器是**全局按序派发**的，
        // 压根不看鼠标命中哪个元素（`should_handle_scroll` 是我们自己加的
        // 过滤条件，而它一直没成立过）。弹窗铺满整个窗口，
        // 事件能到这里就等于落在弹窗上，直接接住即可。
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase != DispatchPhase::Capture {
                return;
            }
            tracing::warn!(
                target: "zex::wheel",
                ?bounds,
                delta = ?event.delta,
                "弹窗捕获到滚轮"
            );
            handler(event, window, cx);
            cx.stop_propagation();
        });
        self.child
            .paint(id, inspector_id, bounds, layout, child_state, window, cx);
    }
}

/// 从 `show_image` 的参数里取图片源。
///
/// 其它工具一律返回 `None` —— 只有这个工具的参数里 `source`
/// 是"要展示的图片"，别的工具的同名字段不是。
fn image_src_for(name: &str, args: &serde_json::Value) -> Option<String> {
    if name != "show_image" {
        return None;
    }
    args.get("source")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 从历史工具结果的文本里把截图路径找回来。
///
/// `browser_screenshot` 的路径不在参数里 —— 那是运行时才生成的，
/// 参数只有 `{"full_page":true}`。所以重开会话后卡片上就没了图，
/// 只剩一句"已保存到某处"。路径本身在输出第一行，按
/// [`zex_tools::browser::SHOT_SAVED_PREFIX`] 这个约定取出来。
fn image_src_from_tool_result(name: Option<&str>, content: &str) -> Option<String> {
    // 限定工具名：别的工具输出里碰巧出现同样的话，不该被当成图。
    // 名字缺失时放行 —— 前缀足够特殊，误判概率可以忽略。
    if !matches!(name, Some("browser_screenshot") | None) {
        return None;
    }
    let rest = content.strip_prefix(zex_tools::browser::SHOT_SAVED_PREFIX)?;
    let path = rest.lines().next()?.trim();
    if path.is_empty() {
        return None;
    }
    Some(path.to_string())
}

/// 从一串消息里收集所有要展示的图片源。
fn collect_image_sources(items: &[MsgItem]) -> Vec<String> {
    let mut out = Vec::new();
    for m in items {
        if let MsgKind::ToolGroup { steps } = &m.kind {
            for step in steps {
                if let Some(src) = &step.image_src {
                    out.push(src.clone());
                }
            }
        }
    }
    out
}

/// 读一张图的字节。
///
/// **阻塞**，必须在独立线程里调用（见 [`View::ensure_image`]）。
fn load_image_bytes(source: &str) -> Result<Vec<u8>, String> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("无法创建网络运行时: {e}"))?;
        rt.block_on(async {
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .user_agent("Mozilla/5.0 (compatible; Zex/0.1)")
                .build()
                .map_err(|e| format!("无法创建 HTTP 客户端: {e}"))?;
            let resp = client
                .get(source)
                .send()
                .await
                .map_err(|e| format!("下载失败: {e}"))?;
            let status = resp.status();
            if !status.is_success() {
                return Err(format!("下载失败：HTTP {status}"));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| format!("读取响应失败: {e}"))?;
            if bytes.len() > MAX_IMAGE_BYTES {
                return Err(format!(
                    "图片 {} MB，超过 {} MB 上限",
                    bytes.len() / 1024 / 1024,
                    MAX_IMAGE_BYTES / 1024 / 1024
                ));
            }
            Ok(bytes.to_vec())
        })
    } else {
        let meta = std::fs::metadata(source).map_err(|e| format!("读不到文件: {e}"))?;
        if meta.len() as usize > MAX_IMAGE_BYTES {
            return Err(format!(
                "文件 {} MB，超过 {} MB 上限",
                meta.len() / 1024 / 1024,
                MAX_IMAGE_BYTES / 1024 / 1024
            ));
        }
        std::fs::read(source).map_err(|e| format!("读取失败: {e}"))
    }
}

/// 把图片模糊成"毛玻璃"用的底图。
///
/// 先缩到一半再模糊：1920×1200 直接做大半径高斯要几百毫秒，缩一半后
/// 快约四倍；显示时 GPUI 会再把小图放大，放大本身就是一层柔化。
///
/// 输出 PNG 而不是 JPEG：模糊后的图几乎没有高频细节，PNG 压缩率很高，
/// 而且不会有 JPEG 的块状伪影 —— 那种伪影在模糊图上特别显眼。
fn blur_image_bytes(bytes: &[u8], radius: f32) -> Result<Vec<u8>, String> {
    let img = image::load_from_memory(bytes).map_err(|e| format!("解码失败: {e}"))?;
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 {
        return Err("图片尺寸为 0".into());
    }
    // 缩一半：省掉四分之三的解码内存，大半径模糊也快得多。但本来就不大的
    // 图缩完再放大回去会糊成色块，那就不缩。
    //
    // 用**短边**判断，宽高分别取 max 会让 200×120 变成 160×160 —— 画面被
    // 拉伸变形，这个坑测试抓到过一次。
    let (tw, th) = if w.min(h) >= 320 {
        (w / 2, h / 2)
    } else {
        (w, h)
    };
    let small = img.resize_exact(tw, th, image::imageops::FilterType::Triangle);
    // radius 是给原图定的，缩过一半就按一半算
    let sigma = (radius / 2.0).max(0.1);
    let blurred = image::imageops::blur(&small, sigma);

    let mut out = Vec::new();
    let mut cursor = std::io::Cursor::new(&mut out);
    blurred
        .write_to(&mut cursor, image::ImageFormat::Png)
        .map_err(|e| format!("编码失败: {e}"))?;
    Ok(out)
}

/// 按文件头判断图片格式。
///
/// 不看扩展名：`show_image` 收到的也可能是下载来的图片，
/// 服务器给的扩展名和真实格式对不上是常事，按魔数判最稳。
fn sniff_image_format(bytes: &[u8]) -> gpui::ImageFormat {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        gpui::ImageFormat::Png
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        gpui::ImageFormat::Jpeg
    } else if bytes.starts_with(b"GIF8") {
        gpui::ImageFormat::Gif
    } else if bytes.len() > 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        gpui::ImageFormat::Webp
    } else if bytes.starts_with(b"BM") {
        gpui::ImageFormat::Bmp
    } else {
        // 兜底按 PNG 试一次：解码失败会显示成裂图，比直接拒绝好 ——
        // 有些格式（比如 apng）魔数和 PNG 一样
        gpui::ImageFormat::Png
    }
}

/// 单张图片的字节上限。
///
/// 20MB：够放下手机拍的图和大多数截图，再大的多半是误传了原始素材，
/// 塞进 GPUI 的纹理里会把显存吃满。
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

impl MsgItem {
    /// 这条消息在信息流里的唯一标识，用于记住「哪个工具卡被展开了」。
    ///
    /// 用序号而不是消息下标：下标会随着新消息追加、会话切换而漂移，
    /// 展开状态会莫名其妙跳到别人身上。
    fn key(&self, idx: usize) -> String {
        format!("row-{idx}")
    }
}

/// 消息里的一张图。
///
/// 只记引用和媒体类型，**不扣着原始字节**。早先这里存的是
/// `Arc<gpui::Image>`，而它带着完整的图片字节 —— 一个会话贴二十张截图
/// 就是几百 MB 常驻内存，可那些图大多永远不会被滚到第二次。
/// 现在字节在渲染到它时才从 blob 取，取过的留在 `image_cache` 里周转。
#[derive(Clone, Debug)]
struct MsgImage {
    /// `blob:<sha256>`（新数据）或内联 base64（旧数据）。
    blob_id: String,
    /// 如 `image/png`。
    media_type: String,
}

impl MsgImage {
    /// 纹理缓存的键。
    ///
    /// 对引用本身取摘要：同一张图在多个会话里出现也是同一个键，只解一次。
    fn key(&self) -> u64 {
        image_id(self.blob_id.as_bytes())
    }
}

#[derive(Clone)]
enum MsgKind {
    /// 用户消息。
    User {
        /// 随消息一起提交的图片（只存引用，字节渲染时才取）。
        images: Vec<MsgImage>,
    },
    Assistant,
    /// 连续的一串工具调用。
    ///
    /// 一轮里模型常常连着调好几个工具（读文件、跑命令、再读…），
    /// 每次一张卡会把整屏刷满，真正要读的回复被挤到看不见的地方。
    /// 所以按"连续的调用"聚成一组，默认只占一行。
    ToolGroup {
        steps: Vec<ToolStep>,
    },
    /// 模型的思考过程（provider 支持时才有）。
    ///
    /// 默认折叠成一行：推理往往几百上千字，摊开会把正文顶下去；
    /// 但它解释「模型为什么这么做」，需要时得能翻出来。
    Thinking,
    System,
    /// 子智能体的一步动作。缩进显示在主对话里，
    /// 让用户不切视图也知道后台那些 agent 在干什么。
    SubAgentStep {
        /// 哪个 agent。
        agent: String,
        /// 工具名。
        name: String,
        /// 参数摘要。
        args: String,
    },
}

/// 右侧面板正在看哪个子智能体。
///
/// 单独一块而不是切主会话：用户想「看一眼它在干什么」，
/// 不是「离开当前对话」。
struct SubAgentPanel {
    /// agent 标识。
    id: String,
    /// 它占的会话 id。
    session: String,
    /// 职责描述，显示在面板标题下方。
    description: String,
    /// 状态标签。
    status: String,
    /// 已经发生的消息。
    messages: Vec<MsgItem>,
    /// 正在流式输出的文本。
    streaming: Option<String>,
}

/// 右侧面板的一个标签页。
enum PanelTab {
    /// 子智能体执行过程。
    SubAgent(SubAgentPanel),
    /// 文件预览。
    File(FilePreview),
    /// 扩展面板（gpui-shell 脚本画的界面）。
    Extension(ExtensionPanel),
}

/// 应用界面放在哪。
///
/// 只有两种，且是互斥的：同一个 `ScriptView` 只能在一个地方渲染，
/// 同时挂两处会共享状态、各自布局，行为不可预期。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Placement {
    /// 右侧面板（默认）：与应用并排，不打断对话。
    Panel,
    /// 主区域：独占中间那块，画布更大。
    Main,
}

/// 面板当前该渲染哪一页。
///
/// **`active` 优先。** 这里曾经写成"永远取第一个留在面板里的页"，
/// 结果是点标签改了 `active` 却什么也不发生 —— 单开一个应用时
/// `active` 恰好是 0，看起来正常，开第二个才暴露。
///
/// 唯一需要兜底的情况：`active` 指向的应用被挪到了主区域，那个标签
/// 在标签栏里已经不显示了，再拿它渲染就和标签栏对不上。这时退到第一个
/// 还留在面板里的页。
fn resolve_active(tabs: &[PanelTab], active: usize) -> Option<usize> {
    let in_panel = |t: &PanelTab| match t {
        PanelTab::Extension(e) => e.placement == Placement::Panel,
        _ => true,
    };
    match tabs.get(active) {
        Some(t) if in_panel(t) => Some(active),
        _ => tabs.iter().position(in_panel),
    }
}

impl Placement {
    fn as_str(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Main => "main",
        }
    }

    /// 认不出来的一律当面板：配置是给人手改的，写错词不该让应用消失。
    fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "main" => Self::Main,
            _ => Self::Panel,
        }
    }
}

/// 一个已挂载的扩展面板。
struct ExtensionPanel {
    /// 扩展 id。
    id: String,
    /// 展示名，用于标签。
    name: String,
    /// 它专用的会话 id（`ext-<id>`）。事件按它归位。
    session: String,
    /// 这块界面渲染在哪。切换只改这个值，`view` 始终待在这里不动 ——
    /// 移动 Entity 会牵出重挂、重跑脚本、会话迁移一连串问题。
    placement: Placement,
    /// 脚本 View。`None` = 还没挂上 / 挂失败。
    view: Option<gpui::Entity<zex_extension::ScriptView>>,
    /// 挂载失败的原因。
    error: Option<String>,
    /// 正在把这个扩展的回复攒起来。
    streaming: Option<String>,
    /// 状态栏文字。
    status: String,
    /// 还没得到确认的网络申请（主机清单）。`Some` = 该弹确认卡片。
    net_request: Option<Vec<String>>,
    /// 还没得到确认的剪贴板申请。`true` = 该弹确认卡片。
    clip_request: bool,
    /// 它申请了剪贴板的哪一半（卡片上的措辞要用）。
    clip_read: bool,
    clip_write: bool,
}

impl PanelTab {
    /// 标签上显示的名字。
    fn title(&self) -> String {
        match self {
            PanelTab::SubAgent(p) => p.id.clone(),
            // 只取文件名：完整路径太长，三个标签一挤就全变成
            // "crates/zex..."。真实路径在内容区顶部还写着一份
            PanelTab::File(f) => f
                .display
                .rsplit('/')
                .next()
                .unwrap_or(f.display.as_str())
                .to_string(),
            PanelTab::Extension(e) => e.name.clone(),
        }
    }

    /// 去重用的键：同一个文件/同一个 agent 只占一个标签。
    fn key(&self) -> String {
        match self {
            PanelTab::SubAgent(p) => format!("agent:{}", p.session),
            PanelTab::File(f) => format!("file:{}", f.path),
            PanelTab::Extension(e) => format!("ext:{}", e.id),
        }
    }
}

/// 文件预览。
struct FilePreview {
    /// 绝对路径：既是标签唯一键，也用于重新读取。
    path: String,
    /// 相对工作目录的显示名（短，适合放标签上）。
    display: String,
    /// 文件内容（超长会截断）。
    content: String,
    /// 语法高亮的语言名，空串表示不着色。
    lang: String,
    /// 截断/读取异常之类的说明。
    note: Option<String>,
}

/// 右侧面板：一组标签页，当前激活其中一页。
struct RightPanel {
    tabs: Vec<PanelTab>,
    active: usize,
}

/// 待发送的附件。
///
/// 图片走 `Part::Image`（provider 会转成 base64 data URL），
/// 其它文件以路径形式进上下文 —— 模型用 fs_read 自己读。
#[derive(Clone)]
struct Attachment {
    /// 绝对路径。粘贴进来的图片没有真实路径，用一个虚拟标识代替 ——
    /// 它只用于去重，不进模型上下文。
    path: std::path::PathBuf,
    /// 显示名（文件名）。
    name: String,
    /// 图片则已读成 base64，否则为 None。
    image_b64: Option<String>,
    /// 图片的 MIME 类型。
    media_type: String,
}

#[derive(Clone)]
struct MsgItem {
    kind: MsgKind,
    text: String,
}

/// 上一轮没跑完时用户又发的一条输入。
///
/// 存下来而不是丢掉：用户看着模型跑，想起一句要补充的，发出去就该算数。
/// 等这一轮 `TurnEnded` 再按顺序发，不打断正在做的事。
struct QueuedPrompt {
    text: String,
    /// 发给内核的图片引用。
    images: Vec<zex_core::message::ImageRef>,
    /// 界面上画缩略图用。
    shown: Vec<MsgImage>,
    /// 是不是已经作为 steering 投给正在跑的那一轮了。
    ///
    /// `true` 的条目在收到 `SteerApplied` 后从队列里划掉；万一没等到回执
    /// （插话赶在轮末到达），它会在 `TurnEnded` 时作为 follow-up 补发一次。
    /// 两种路径只有一个会成功，不会重复。
    steered: bool,
}

/// 一条短暂浮出来的提示。
///
/// 只在**后台会话**跑完时用：用户正盯着看的那个会话，结果就在眼前，
/// 再弹一张卡片只是噪音。
struct Toast {
    /// 用于定时移除和做渲染 key。
    id: u64,
    text: String,
    /// 点它跳过去的会话。
    session: Option<String>,
    kind: ToastKind,
}

/// 提示的语义色彩。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ToastKind {
    /// 任务完成。
    Done,
    /// 出错。
    Error,
}

/// 新建自动任务时能选的节奏类型。
///
/// 第一期只开放这两种。"每周哪几天"在存储层已经支持（`Schedule::Weekly`），
/// 但界面上要一个七选一的多选控件，等这一版跑顺了再加。
#[derive(Clone, Copy, PartialEq, Eq)]
enum AutoKind {
    /// 每 N 小时（整点对齐）。
    Hours,
    /// 每天某个时刻。
    Daily,
}

/// 主区域显示什么。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    /// 工作台：离开期间发生了什么。
    Dashboard,
    /// 自动任务：什么时候自动跑什么。
    Automations,
    /// 对话。
    Chat,
}

/// 设置页的分区。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    /// 人格：用户给助理设定的语气与称呼。
    Persona,
    /// 会话：只对当前会话生效的预设。
    Session,
    /// 外观：明暗与主题。
    Appearance,
    /// 模型与 provider。
    Model,
    /// 技能（预留）。
    Skill,
    /// MCP 服务（预留）。
    Mcp,
    /// 扩展（gpui-shell 脚本面板）。
    Extension,
    /// 聊天平台（飞书等）：在外面也能用这个助理。
    Im,
    /// 版本、路径等信息。
    About,
}

/// 会话列表项。
#[derive(Clone)]
struct SessionItem {
    id: String,
    title: String,
    /// 这个会话上次用的模型（`provider/model`），空=用配置默认。
    model: String,
    /// 这个会话上次的运行模式。
    mode: zex_core::RunMode,
}

/// 主视图。
struct ChatView {
    /// 多行输入。真实任务描述经常是分点的，单行框里滚动查看太难受。
    input: Entity<TextareaState>,
    messages: Vec<MsgItem>,
    streaming: Option<String>,
    /// 哪些会话正在跑任务。
    ///
    /// 侧栏据此打点：内核支持并行执行，用户得能一眼看出别的会话还在干活，
    /// 否则切走之后就跟忘了它们一样。
    running_sessions: std::collections::HashSet<String>,
    /// 后台会话跑完的提示。自动消失，不需要用户处理。
    toasts: Vec<Toast>,
    /// 递增的提示 id。
    next_toast_id: u64,
    /// 这一轮是否还在跑（从提交到 `TurnEnded`）。
    ///
    /// 不能用 `streaming.is_some()` 代替：每次工具调用前 `flush_streaming`
    /// 会把累积的文本落盘并从 `streaming` 里取走，于是**工具执行期间**
    /// 它一直是 `None`。用那个当判据，停止键就在每个工具调用的空档里
    /// 闪一下不见、下一步又冒出来 —— 看起来像任务已经结束了。
    running: bool,
    /// 已经发过取消，等后端把这一轮收尾。
    ///
    /// 单独一个字段是为了让按钮给出反馈：点了停止却什么变化都没有，
    /// 用户只会再点三次（`cancel` 本身是幂等的，但看起来像坏了）。
    cancelling: bool,
    /// 上一轮还在跑时用户又发的话，排队等这一轮结束。
    ///
    /// 以前是直接拒收（`submit` 里 `streaming.is_some()` 就 return），
    /// 用户发出去的话凭空消失，输入框还清空了 —— 最容易让人以为程序坏了。
    queued: VecDeque<QueuedPrompt>,
    /// 任务快照（工作台展示用）。
    tasks: Vec<zex_store::tasks::TaskRecord>,
    /// 当前显示的是工作台还是对话。
    mode: ViewMode,
    /// 重命名会话用的输入框（侧栏内联编辑）。
    rename_input: Entity<InputState>,
    /// 飞书配置：App ID。
    im_app_id: Entity<InputState>,
    /// 飞书配置：App Secret。
    im_app_secret: Entity<InputState>,
    /// 飞书配置：允许操作的用户 open_id，逗号或换行分隔。
    im_allowed: Entity<InputState>,
    /// 正在为哪条会话挑聊天群（打开设置页时定的目标）。
    ///
    /// `None` = 没人在挑，设置页按"当前选中的会话"走。
    im_bind_target: Option<String>,
    /// 聊天窗口列表的搜索框。
    ///
    /// 群多了必须有：一百个群一路滚下去找某一串 `oc_…` 不现实。
    im_chat_filter: Entity<InputState>,
    /// 「新建关联」表单是否展开。
    ///
    /// 展开后是"输入 chat_id + 从会话列表里挑一个" —— 不需要先去侧栏
    /// 选中目标会话，一步到位。
    im_new_bind_open: bool,
    /// 表单里选中的会话。
    im_new_bind_session: Option<String>,
    /// 手动输入要关联的聊天地址（`oc_` 群 / `ou_` 个人）。
    ///
    /// 为什么要手填：地址列表只收录"发过消息的"，而用户常常是先想配好、
    /// 再让人来用 —— 总不能要求对方先发一句废话才能配。
    im_bind_input: Entity<InputState>,
    /// 运行中的 IM 渠道。
    ///
    /// 存 `Arc<dyn ImChannel>` 而不是具体类型：界面只关心
    /// "有几个渠道、通没通"，不关心是哪个平台。
    im_channels: Vec<Arc<dyn zex_im::ImChannel>>,
    /// 各渠道的连接状态，键是渠道名。
    im_status: std::collections::BTreeMap<String, zex_im::ChannelStatus>,
    /// 见过的聊天地址（哪怕还没绑定）：地址 → 给人看的标签。
    ///
    /// 两种地址都算：群的 `chat_id`（`oc_…`）和个人的 `open_id`（`ou_…`）。
    /// 私聊时两者都能定位到同一个人，但用户手上往往只有 open_id ——
    /// 邀请他绑定的时候要把这个 id 报出来。
    ///
    /// 只存在内存里：重启后重新发一条消息就又有了。
    im_seen_chats: std::collections::BTreeMap<String, String>,
    /// IM 会话映射：飞书 chat_id → 本机会话 id。
    ///
    /// 同一个聊天窗口的多轮对话要落在同一个会话里，否则上下文全断，
    /// 用户每句话都要重新自我介绍。
    ///
    /// 值是配置里**用户绑定的**会话；没绑定过的不在这里，
    /// 走 `im-<chat_id>` 的自动派生（见 [`Self::session_for_chat`]）。
    im_sessions: std::collections::BTreeMap<String, String>,
    /// 正在就地重命名的会话 id（`None` 表示没有）。
    ///
    /// 用 id 而不是 bool：菜单可以对任意一行发起重命名，
    /// 而不只是当前会话。
    renaming: Option<String>,
    /// 消息区的虚拟列表状态。
    ///
    /// 之前用手写的 `ScrollHandle` + `overflow_y_scrollbar`，但实测
    /// `bounds` 与 `max_offset` 恒为 0（容器没拿到尺寸），滚动定位
    /// 从未生效过。改用组件库的 `MessageScroller`：它内置
    /// `FollowMode::Tail`，新内容到达时自动贴底，切会话时 `reset`
    /// 即可，且是虚拟列表，几百条消息也不会卡。
    scroller: Entity<MessageScrollerState>,
    /// 图片纹理的周转缓存。
    ///
    /// 消息里只留 `blob:` 引用，真正的字节在这里按需解码并限量保留：
    /// 屏幕上同时看得到的就那几张，没必要把整个会话的图都扣在手里。
    /// 用 `RefCell` 是因为渲染是 `&self`，而填缓存要改内容 ——
    /// GPUI 是单线程的，不存在竞争。
    image_cache: std::cell::RefCell<std::collections::VecDeque<(u64, std::sync::Arc<gpui::Image>)>>,
    running_tool: Option<String>,
    status: String,
    approval: Option<ApprovalRequest>,
    cmd_tx: mpsc::Sender<UiCommand>,
    broker: Arc<ApprovalBroker>,
    sessions: Vec<SessionItem>,
    active_session: String,
    /// 用户点了关闭、但还有任务在跑时，先停下来问一句。
    confirm_close: bool,
    /// 子智能体团队。非空时在对话里显示一块团队面板。
    team: Vec<zex_core::event::SubAgentView>,
    /// 右侧面板：正在看的子智能体。
    right_panel: Option<RightPanel>,
    /// 待发送的附件。
    attachments: Vec<Attachment>,
    /// 上一次输入的长度，用来发现"粘进来一大段"。
    last_input_len: usize,
    /// 正在录音。
    recording: Option<zex_voice::Recording>,
    /// 正在等转写结果。
    transcribing: bool,
    /// 斜杠命令菜单是否展开。
    slash_open: bool,
    /// `@` 引用的候选文件（懒加载，只扫一次）。
    file_index: Option<Vec<String>>,
    /// `@` 菜单是否展开。
    at_open: bool,
    /// Ctrl+R 的历史列表是否展开。
    history_search_open: bool,
    /// 弹出菜单里当前选中第几项。
    menu_cursor: usize,
    /// 本轮用哪个模型（`provider/model`）；None 用配置默认。
    selected_model: Option<String>,
    /// 可选的模型清单，按 provider 分组：一级机构，二级模型。
    models_by_provider: std::collections::BTreeMap<String, Vec<String>>,
    /// 默认模型所属的 provider，用于菜单里的选中标记。
    active_provider: String,
    /// `/`、`@` 菜单的方向键拦截器。
    ///
    /// 必须走 `intercept_keystrokes`：输入框把 up/down 绑成了移动光标，
    /// keybinding 先于 key listener 执行并停掉事件，
    /// `capture_key_down` 在这里根本收不到方向键。
    _key_interceptor: Option<gpui::Subscription>,
    /// 设置页是否打开（None = 没开），以及停在哪个分区。
    settings: Option<SettingsTab>,
    /// `config.json` 的原始内容：设置页要展示、也要能改。
    config: zex_app::FileConfig,
    /// 已加载的技能库。
    skills: std::sync::Arc<zex_skill::SkillRegistry>,
    /// MCP 连接结果（启动后填充）。
    mcp_status: Vec<zex_mcp::ServerStatus>,
    /// provider 编辑表单：外层 Some 表示表单开着，内层 Some(name) 表示改现有的。
    provider_form: Option<Option<String>>,
    /// 等待确认删除的 provider 名。
    provider_pending_delete: Option<String>,
    /// 正在给哪个 provider 添加模型（provider 名）。
    adding_model_for: Option<String>,
    /// models.dev 目录（`None` = 还没加载出来）。
    ///
    /// 用 `Arc` 是因为渲染每帧都要读它，克隆整个目录太贵；
    /// 目录本身几 MB，也只该有一份。
    md_catalog: Option<std::sync::Arc<zex_app::models_dev::Catalog>>,
    /// 是否正在后台拉目录。
    md_loading: bool,
    /// 拉取失败的原因（`None` = 没失败过）。
    md_error: Option<String>,
    /// provider 表单里的目录搜索框。
    md_provider_q: Entity<InputState>,
    /// 添加模型面板里的搜索框。
    md_model_q: Entity<InputState>,
    /// 表单里选中的目录条目（provider id）。保存时据此带出模型清单。
    md_picked: Option<String>,
    /// provider 表单的输入框。
    pf_name: Entity<InputState>,
    pf_kind: Entity<InputState>,
    pf_base_url: Entity<InputState>,
    pf_key_env: Entity<InputState>,
    /// 新模型名。
    pf_model: Entity<InputState>,
    /// MCP 服务表单：外层 `Some` 表示表单打开，内层是正在编辑的服务名
    /// （`None` 表示新增）。
    mcp_form: Option<Option<String>>,
    /// MCP 表单的输入框。
    mf_name: Entity<InputState>,
    mf_command: Entity<InputState>,
    mf_args: Entity<InputState>,
    mf_env: Entity<InputState>,
    /// 正在编辑参数的模型：`(provider, model)`。
    editing_params_for: Option<(String, String)>,
    /// 参数表单：温度、最大输出 token。
    pf_temperature: Entity<InputState>,
    pf_max_tokens: Entity<InputState>,
    /// 当前会话的运行模式。
    run_mode: zex_core::RunMode,
    /// 思考强度（每轮随 prompt 下发，不落会话）。
    thinking: zex_llm::ThinkingEffort,
    /// 正在编辑模型名。
    editing_model: bool,
    model_input: Entity<InputState>,
    /// 本会话发过的指令，↑ 回溯用。
    input_history: Vec<String>,
    /// 当前回溯到第几条（None = 正在编辑新内容）。
    history_cursor: Option<usize>,
    /// 开始回溯前的草稿，回溯回来要还原。
    history_draft: String,
    /// 各会话**没发出去**的草稿：会话 id → 文本。
    ///
    /// 输入框是同一个实例（重建 `TextareaState` 会丢焦点、输入法和光标），
    /// 所以切换会话时必须自己把内容搬走。不搬的话，在 A 会话说了一半的话
    /// 会原样出现在 B 的输入框里 —— 接着发出去就串到另一个会话了。
    drafts: std::collections::HashMap<String, String>,
    /// 哪些卡片被**展开**了（默认折叠的那几种：思考过程、技能正文）。
    ///
    /// 和 `collapsed_tools` 是反过来的两套：思考动辄几百上千字、技能正文
    /// 更长，默认摊开会把正文顶出屏幕；工具调用则相反 —— 默认收着等于
    /// 让用户逐条点开才能看见执行了什么。
    expanded_tools: std::collections::HashSet<String>,
    /// 鼠标正停在哪条刻度上（按消息下标记）。
    ///
    /// 用状态字段而不是 `group_hover`：那个是组件库的样式机制，实测改宽度
    /// 不生效（改 `visible` 却可以），只能自己记状态重绘。
    hovered_mark: Option<usize>,
    /// 导航条滑动窗口的手动起始位置（第几条用户输入）。
    ///
    /// `None` = 跟随阅读位置。用户点按钮或用滚轮挪过之后变成 `Some`，
    /// 窗口钉在那里 —— 他要看的是"别处"，不该被滚动位置拽回去。
    /// 等他滚动消息流（阅读位置变了），下一帧渲染时自动清回 `None`。
    rail_manual_start: std::cell::Cell<Option<usize>>,
    /// 上一帧的阅读位置。用来判断"是不是用户滚了消息流"：
    /// 变了就说明刚才那次窗口移动该作废了。
    rail_last_vis: std::cell::Cell<Option<usize>>,
    /// 当前这一帧实际用的窗口起点。滚轮事件要基于它增减 ——
    /// 事件回调里拿不到渲染时的局部变量。
    rail_current_start: std::cell::Cell<usize>,
    /// 哪些卡片被**收起**了（默认展开的那些：工具组本身）。
    ///
    /// 只到组这一层：组内的每一步仍然默认折叠，点开才看命令与输出。
    collapsed_tools: std::collections::HashSet<String>,
    /// 自动任务列表的缓存（进视图时从库里读一次）。
    ///
    /// 不做实时订阅：调度循环改的是 `next_run_at` 和 `last_status`，
    /// 用户在这个页面上停留的时间很短，进页面读一次就够。
    automations: Vec<zex_store::automations::Automation>,
    /// 正在编辑的草稿；`None` 表示不在编辑态。
    automation_draft: Option<zex_store::automations::Automation>,
    /// 右侧消息流里正在看的那个任务。
    ///
    /// 选中的是**任务**而不是会话：用户脑子里记的是"每天早上那个"，
    /// 不是某个 session id。会话由 `automation.session_id` 推导。
    automation_selected: Option<String>,
    /// 选中任务最近一次运行的完整过程（已转成可渲染的条目）。
    automation_msgs: Vec<MsgItem>,
    /// 信息流里展示过的图片，按源串缓存。
    ///
    /// 缓存而不是每帧重读：一张图解码一次就够，重复解码会让滚动掉帧；
    /// 而且远程图片重下一次就是白花流量。
    shown_images: std::collections::HashMap<String, ShownImage>,
    /// 人格名（单行）。进设置页时用已存的值填一遍。
    persona_name: Entity<InputState>,
    /// 人设说明（多行）。用 `Textarea` 而不是 `Input`：一段人设几十个字，
    /// 单行框里要左右滚动才看得全，写着难受。
    persona_instruction: Entity<TextareaState>,
    /// 用户对自己的介绍（多行）。和上面那个是一对：一个说助理是谁，
    /// 一个说用户是谁。
    user_profile_input: Entity<TextareaState>,
    /// 当前会话的预设（多行）。只对这一个会话生效，换会话就换内容。
    session_brief_input: Entity<TextareaState>,
    /// 正在全屏查看的图片。`None` 表示没有弹窗。
    image_viewer: Option<ImageViewer>,
    /// 上次扫图片时的「会话:条数」。避免每帧都遍历整个消息流。
    image_scan_key: String,
    /// 新建表单：名称 / 提示词 / 每天的时刻 / 每几小时。
    auto_name: Entity<InputState>,
    auto_prompt: Entity<InputState>,
    auto_time: Entity<InputState>,
    auto_hours: Entity<InputState>,
    /// 新建表单当前选的节奏类型。
    auto_kind: AutoKind,
    /// 自然语言输入框（「每天早上九点整理下载文件夹」）。
    auto_nl: Entity<InputState>,
    /// 正在解析中（网络往返期间按钮变灰）。
    auto_parsing: bool,
    /// 模型建议的权限。**只是展示用的建议**，生效的是 `auto_scope`。
    auto_suggested: zex_core::scope::AutoScope,
    /// 用户勾选出来的权限（默认全空 = 只读）。
    auto_scope: zex_core::scope::AutoScope,
    /// 手工添加权限时填的路径 / 命令名。
    auto_scope_input: Entity<InputState>,
    /// 侧栏会话列表的滚动状态。
    ///
    /// 只为了一件事：判断"下面还有没有会话"。没有 handle 就拿不到滚动
    /// 偏移量，也就没法在列表底部提示用户继续往下滚。
    session_scroll: gpui::ScrollHandle,
    /// 哪些 provider 的模型列表被展开了（按 provider 名记）。
    ///
    /// 从目录里选一家就带进十几个模型，anthropic 十八个、openrouter 四百多，
    /// 全铺出来会把其它 provider 顶出屏幕。
    models_expanded: std::collections::HashSet<String>,
    /// 已安装的扩展（目录扫描结果）。
    ///
    /// 只在设置页打开时刷新：扫描目录要读文件，没必要每帧做。
    extensions: Vec<zex_extension::Extension>,
    /// 已打开的扩展 → 脚本文件的最后修改时间（纳秒）。
    ///
    /// 用来做热重载：变了就重挂。`runtime.watch` 需要 `ShellRoot`，
    /// 而我们是面板挂载（View 直接塞进标签），用不了它。
    ext_mtimes: std::collections::HashMap<String, u128>,
    /// 扩展宿主（首次打开扩展时才建）。
    ///
    /// 建它就要起一个 QuickJS VM（十几 MiB 内存），所以不跟着启动走 ——
    /// 绝大多数会话用不到扩展。
    ext_host: Option<std::rc::Rc<zex_extension::ExtensionHost>>,
    /// 工作台上已挂载的扩展卡片：扩展 id → 脚本视图。
    ///
    /// 和右侧面板各自持有一份视图实例，不共用：同一个 `ScriptView`
    /// 只能渲染在一处（同时挂两处会共享状态、各自布局，行为不可预期）。
    dashboard_card_views:
        std::collections::HashMap<String, gpui::Entity<zex_extension::ScriptView>>,
    /// 卡片挂载失败的说明：扩展 id → 错误文本。
    ///
    /// 单独存而不是塞进视图：挂载失败根本没有视图可挂错误横幅，
    /// 得在卡片位置显示一段文字，否则用户看到的是一块空白。
    dashboard_card_errors: std::collections::HashMap<String, String>,
    /// 工作台卡片挂载时的脚本戳：扩展 id → `ext_stamp` 的结果。
    ///
    /// 和 `ext_mtimes` 分开两张表：那边记的是"右侧面板打开的"，这边记的是
    /// "工作台挂着的" —— 同一个扩展可以两边都开，重挂时机却不同。
    dashboard_card_stamps: std::collections::HashMap<String, u128>,
    /// 右侧子智能体面板的宽度（像素，可拖拽）。
    subagent_panel_width: f32,
    /// 正在拖面板边框。
    subagent_resizing: bool,
    /// 拖拽起点：按下时的鼠标 x 与当时的宽度。
    subagent_drag_origin: (f32, f32),
    /// 别的会话发来的授权请求。切到那个会话时再摆出来，
    /// 免得后台任务把当前视图顶掉。
    pending_approvals: Vec<(String, ApprovalRequest)>,
    /// 用来刷新待办列表。后台会话跑完时当前视图不动，但要更新任务。
    store: Arc<zex_store::Store>,
    cwd: String,
    model: String,
    usage: Usage,
    /// 上一次标题栏按下的时刻。
    ///
    /// 双击最大化要自己记时间：Windows 上第一击投递的 HTCAPTION
    /// 模态拖动循环会吞掉抬键消息，gpui 的连击计数到不了 2
    /// （实测确认），`ev.click_count == 2` 在那边基本等不到。
    /// 自己隔 500ms（系统双击时限）内再按下即视为双击，跨平台成立。
    titlebar_click_at: Option<std::time::Instant>,
}

/// 常见系统目录的第一段。
///
/// `/tmp`、`/home` 这种"只有一个词"的输入也可能是路径，不能因为不像
/// `/new` 那样带参数就当成命令吃掉。
const SYSTEM_ROOT_SEGMENTS: &[&str] = &[
    "home",
    "users",
    "tmp",
    "temp",
    "var",
    "etc",
    "usr",
    "opt",
    "root",
    "dev",
    "srv",
    "mnt",
    "media",
    "proc",
    "sys",
    "boot",
    "private",
    "system",
    "volumes",
    "bin",
    "sbin",
    "lib",
    "lib64",
    "run",
    "snap",
    "workspace",
    "project",
    "projects",
];

impl ChatView {
    /// 十三个参数是"界面初始化要交进去的全部状态"。
    ///
    /// 抽 builder 得在 gpui 的 `Context` 生命周期里多绕一步（`new` 里立刻
    /// 就要 `cx.spawn`），而调用点只有一处 —— 收益只有这条 lint 本身。
    #[allow(clippy::too_many_arguments)]
    fn new(
        cmd_tx: mpsc::Sender<UiCommand>,
        broker: Arc<ApprovalBroker>,
        sessions: Vec<SessionItem>,
        active_session: String,
        cwd: String,
        model: String,
        models_by_provider: std::collections::BTreeMap<String, Vec<String>>,
        active_provider: String,
        history: Vec<MsgItem>,
        tasks: Vec<zex_store::tasks::TaskRecord>,
        store: Arc<zex_store::Store>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder("请输入您的指令，或选择一个快捷操作…")
        });
        // 在 active_session 被移进结构体之前先把历史捞出来
        let restored_history = load_input_history(&store, &active_session);
        // provider 表单的几个框：常驻，打开表单时填值
        let pf_name =
            cx.new(|cx| InputState::new(window, cx).placeholder("provider 名，如 deepseek"));
        let pf_kind =
            cx.new(|cx| InputState::new(window, cx).placeholder("openai-compat 或 anthropic"));
        let pf_base_url =
            cx.new(|cx| InputState::new(window, cx).placeholder("https://api.example.com/v1"));
        let pf_key_env =
            cx.new(|cx| InputState::new(window, cx).placeholder("环境变量名，如 DEEPSEEK_API_KEY"));
        let pf_model = cx.new(|cx| InputState::new(window, cx).placeholder("模型名，如 gpt-4o"));
        // MCP 表单：常驻，打开时填值
        let mf_name = cx.new(|cx| InputState::new(window, cx).placeholder("服务名，如 filesystem"));
        let mf_command =
            cx.new(|cx| InputState::new(window, cx).placeholder("npx / uvx / 绝对路径"));
        let mf_args = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("空格分隔，如 -y @modelcontextprotocol/server-filesystem /tmp")
        });
        let mf_env =
            cx.new(|cx| InputState::new(window, cx).placeholder("可选，空格分隔的 KEY=VALUE"));
        let md_provider_q = cx
            .new(|cx| InputState::new(window, cx).placeholder("搜索 provider，如 deepseek / kimi"));
        let md_model_q =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索模型，如 flash / haiku"));
        let pf_temperature =
            cx.new(|cx| InputState::new(window, cx).placeholder("温度 0–2，留空用服务端默认"));
        let pf_max_tokens =
            cx.new(|cx| InputState::new(window, cx).placeholder("最大输出 token，留空用 8192"));
        let persona_name = cx
            .new(|cx| InputState::new(window, cx).placeholder("称呼，如「小助」。留空则不提名字"));
        let persona_instruction = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("说话语气、习惯、口头禅。例如：温和耐心，先给结论再解释，偶尔用比喻。")
        });
        let user_profile_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(
                "关于你：职业、常用技术栈、希望怎么称呼你、不喜欢的表达。\n                 例如：后端工程师，主要写 Rust 和 Go，叫我老王就行，别用「您」。",
            )
        });

        let session_brief_input = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(
                "这个会话专门做什么、有哪些固定约束。\n                 例如：只做代码审查，逐条列出问题并标出文件行号；不要直接改文件。",
            )
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("会话标题"));
        // IM 渠道的框：常驻，进设置页时用已存的值填一遍
        let im_app_id = cx.new(|cx| InputState::new(window, cx).placeholder("cli_ 开头的 App ID"));
        let im_app_secret =
            cx.new(|cx| InputState::new(window, cx).placeholder("App Secret（会明文存进配置）"));
        let im_allowed = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("ou_xxx, ou_yyy（逗号或换行分隔，留空=谁都不许）")
        });
        let im_bind_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("oc_…（群）或 ou_…（个人）"));
        let im_chat_filter =
            cx.new(|cx| InputState::new(window, cx).placeholder("搜索群名或 chat_id"));
        // 自动任务表单的框：常驻，打开表单时填值
        let auto_name = cx.new(|cx| InputState::new(window, cx).placeholder("给它起个名字"));
        let auto_prompt = cx.new(|cx| {
            InputState::new(window, cx).placeholder("要它做什么（这句话会原样发给模型）")
        });
        let auto_time = cx.new(|cx| InputState::new(window, cx).placeholder("09:00"));
        let auto_hours = cx.new(|cx| InputState::new(window, cx).placeholder("2"));
        let auto_scope_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("~/Downloads/**  或  mv"));
        let auto_nl = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("说一下你想让它什么时候做什么，比如：每天早上九点整理下载文件夹")
        });
        let model_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("provider/model，例如 deepseek/deepseek-flash")
        });

        // Enter 发送，Shift+Enter 换行。输入框自己无法区分这两者的语义，
        // 由外层决定"按下回车意味着提交"。
        cx.subscribe_in(
            &input,
            window,
            |this, _input, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift, .. } = ev {
                    if !shift {
                        this.submit(window, cx);
                    }
                }
                // 焦点变化要重绘，否则高亮边框不跟手
                if matches!(ev, InputEvent::Focus | InputEvent::Blur) {
                    cx.notify();
                }
                // 以 / 开头就亮出命令菜单
                if let InputEvent::Change = ev {
                    let v = this.input.read(cx).value();
                    // 一次增加几百字基本只可能是粘贴 —— 提一句，
                    // 免得用户以为界面卡了
                    let len = v.chars().count();
                    if len > this.last_input_len + 500 {
                        this.status = format!("已插入 {} 字", len - this.last_input_len);
                    }
                    this.last_input_len = len;
                    let v = v.trim_start();
                    this.slash_open = Self::looks_like_command(v) && !v.contains(' ');
                    // 候选集变了，游标回到第一项
                    this.menu_cursor = 0;
                    // @ 提到最后一个 @ 之后的词
                    let at = v.rfind('@').map(|i| &v[i + 1..]);
                    this.at_open = at.map(|t| !t.contains(' ')).unwrap_or(false);
                    if this.at_open {
                        this.ensure_file_index();
                    }
                }
            },
        )
        .detach();

        // 模型输入框：回车确认，Esc 取消
        cx.subscribe_in(
            &model_input,
            window,
            |this, _input, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.commit_model_edit(window, cx);
                }
            },
        )
        .detach();

        // 目录搜索框：输入即重绘列表。
        // gpui 里 InputState 的变化不会自动让父视图重绘，
        // 不订阅的话筛选条件是变了、列表还是老的。
        for q in [&md_provider_q, &md_model_q] {
            cx.subscribe_in(q, window, |_this, _input, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
        }

        // 重命名输入框里按回车等于点"确定"
        cx.subscribe_in(
            &rename_input,
            window,
            |this, _input, ev: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.commit_rename(cx);
                }
            },
        )
        .detach();

        // 调试用：启动后自动发一条，方便在没有人手的情况下验证流式、
        // 停止按钮、错误提示这些只在"跑起来"时才出现的界面。
        if let Ok(prompt) = std::env::var("ZEX_DEBUG_PROMPT") {
            if !prompt.trim().is_empty() {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1200))
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.input
                            .update(cx, |st, cx| st.set_value(prompt, window, cx));
                        this.submit(window, cx);
                    })
                    .ok();
                })
                .detach();
            }
        }

        // 扩展热重载：每 1.2 秒看一次已打开扩展的脚本有没有变。
        // 工作台卡片走同一条心跳 —— 它们不在右侧标签里，`ext_mtimes`
        // 那张表管不到，单独比一遍 mtime 才知道该不该重挂。
        // 没有打开的扩展、布局里没有卡片时这个循环几乎不花时间。
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1200))
                    .await;
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        this.poll_extension_changes(window, cx);
                        this.poll_dashboard_cards(cx);
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        // 主题热加载：改了 ~/.zex/themes/ 里的文件，界面当场跟着变。
        //
        // 只比"指纹"（文件名 + mtime + 大小），不每次全量解析：用户存盘
        // 的那一刻指纹就变了，而空闲时这个循环只做几次 stat。
        cx.spawn_in(window, async move |this, cx| {
            let mut last = zex_app::theme::signature();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(1500))
                    .await;
                let now = zex_app::theme::signature();
                if now == last {
                    continue;
                }
                last = now;
                let problems = zex_app::theme::reload();
                let alive = this
                    .update_in(cx, |this, window, cx| {
                        apply_appearance(window.appearance(), cx);
                        // 解析出的问题摆到状态栏：用户改坏了自己的主题，
                        // 只写进日志等于没告诉他
                        if !problems.is_empty() {
                            this.status = problems.join("；");
                        }
                        cx.notify();
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        // 测试钩子：ZEX_AUTO_EXTENSION=<id> 启动后直接把那个扩展挂进右侧面板。
        //
        // 扩展开、关、加载失败这几条路都得有人跑一遍。靠截图点鼠标验证
        // 在无头环境里会卡在"点不到"上，所以给它一个确定性的入口。
        if let Ok(id) = std::env::var("ZEX_AUTO_EXTENSION") {
            if !id.trim().is_empty() {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(800))
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.settings = None;
                        this.open_extension(&id, window, cx);
                    })
                    .ok();
                })
                .detach();
            }
        }

        // 测试钩子：ZEX_AUTO_GRANT=<id> 启动后替用户点一下「允许」。
        //
        // 这个环境里 XTest 被挡着，合成鼠标点击拉不动指针 —— 但"点允许
        // 之后应用能不能立刻联网"是这次改动的核心，必须有人跑过。所以走
        // 和按钮**同一个函数**，验证的仍是配置写入 + 网关刷新 + 原地重挂。
        if let Ok(id) = std::env::var("ZEX_AUTO_GRANT") {
            if !id.trim().is_empty() {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1600))
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.grant_network(&id, true, window, cx);
                    })
                    .ok();
                })
                .detach();
            }
        }

        // 测试钩子：ZEX_AUTO_GRANT_CLIP=<id> 启动后替用户点一下「允许剪贴板」。
        //
        // 和网络那个钩子同一个理由：合成点击在这个环境里拉不动指针，
        // 而"点了允许之后脚本立刻能读"正是这条能力的关键路径。
        // 走的是按钮调用的同一个函数，所以验证的仍是配置写入 + 授权表刷新 + 重挂。
        if let Ok(id) = std::env::var("ZEX_AUTO_GRANT_CLIP") {
            if !id.trim().is_empty() {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(1600))
                        .await;
                    this.update_in(cx, |this, window, cx| {
                        this.grant_clipboard(&id, true, window, cx);
                    })
                    .ok();
                })
                .detach();
            }
        }

        // 测试钩子：ZEX_AUTO_CHECK=<id> 启动后静默跑一次扩展校验，
        // 把结论打到 stderr。
        //
        // 用途是验证「校验不弹窗」这条：`WindowOptions.show` 在 Linux 后端
        // 没有实现，"我自己没看见窗口"不能算证据，得有确定的入口 + 数窗口数。
        if let Ok(spec) = std::env::var("ZEX_AUTO_CHECK") {
            let app_id = spec.trim().to_string();
            if !app_id.is_empty() {
                cx.spawn_in(window, async move |this, cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(900))
                        .await;
                    this.update_in(cx, move |this, _window, cx| {
                        let (id, _) = zex_extension::check::request(&app_id);
                        let mut rx = zex_extension::check::register(&id);
                        this.run_extension_check(&id, &app_id, cx);
                        match rx.try_recv() {
                            Ok(r) => eprintln!(
                                "ZEX_AUTO_CHECK 结果：ok={} error={:?} note={:?} tree={:?}",
                                r.is_ok(),
                                r.error,
                                r.note,
                                r.tree.map(|t| t.chars().take(200).collect::<String>())
                            ),
                            Err(e) => eprintln!("ZEX_AUTO_CHECK 没有回音：{e}"),
                        }
                    })
                    .ok();
                })
                .detach();
            }
        }

        let scroller = cx.new(|cx| MessageScrollerState::new(history.len(), cx));

        // 打开就先看工作台：用户想知道「我不在的时候发生了什么」
        let mode = ViewMode::Dashboard;

        // 跟着恢复的会话走：硬编码成 Confirm 的话，
        // 用户上次设在"完全访问"的会话一重启就显示成"变更前确认"
        let initial_mode = sessions
            .iter()
            .find(|s| s.id == active_session)
            .map(|s| s.mode)
            .unwrap_or_default();

        let mut view = ChatView {
            input,
            tasks,
            mode,
            messages: history,
            streaming: None,
            running: false,
            running_sessions: std::collections::HashSet::new(),
            toasts: Vec::new(),
            next_toast_id: 0,
            cancelling: false,
            queued: VecDeque::new(),
            scroller,
            image_cache: std::cell::RefCell::new(std::collections::VecDeque::new()),
            rename_input,
            im_app_id,
            im_app_secret,
            im_allowed,
            im_bind_input,
            im_bind_target: None,
            im_new_bind_open: false,
            im_new_bind_session: None,
            im_chat_filter,
            im_channels: Vec::new(),
            im_status: std::collections::BTreeMap::new(),
            im_sessions: std::collections::BTreeMap::new(),
            im_seen_chats: std::collections::BTreeMap::new(),
            renaming: None,
            running_tool: None,
            status: "Ready".into(),
            approval: None,
            cmd_tx,
            broker,
            sessions,
            active_session,
            confirm_close: false,
            team: Vec::new(),
            right_panel: None,
            attachments: Vec::new(),
            last_input_len: 0,
            recording: None,
            transcribing: false,
            slash_open: false,
            file_index: None,
            at_open: false,
            history_search_open: false,
            menu_cursor: 0,
            selected_model: None,
            models_by_provider,
            active_provider,
            _key_interceptor: None,
            settings: None,
            config: zex_app::read_file_config().unwrap_or_default(),
            skills: zex_app::load_skills(),
            mcp_status: Vec::new(),
            provider_form: None,
            provider_pending_delete: None,
            adding_model_for: None,
            md_catalog: None,
            md_loading: false,
            md_error: None,
            md_provider_q,
            md_model_q,
            md_picked: None,
            pf_name,
            pf_kind,
            pf_base_url,
            pf_key_env,
            pf_model,
            mcp_form: None,
            mf_name,
            mf_command,
            mf_args,
            mf_env,
            editing_params_for: None,
            pf_temperature,
            pf_max_tokens,
            run_mode: initial_mode,
            thinking: zex_llm::ThinkingEffort::Off,
            editing_model: false,
            model_input,
            input_history: restored_history,
            history_cursor: None,
            history_draft: String::new(),
            drafts: std::collections::HashMap::new(),
            expanded_tools: std::collections::HashSet::new(),
            collapsed_tools: std::collections::HashSet::new(),
            hovered_mark: None,
            rail_manual_start: std::cell::Cell::new(None),
            rail_last_vis: std::cell::Cell::new(None),
            rail_current_start: std::cell::Cell::new(0),
            automations: Vec::new(),
            automation_draft: None,
            automation_selected: None,
            automation_msgs: Vec::new(),
            shown_images: std::collections::HashMap::new(),
            persona_name,
            persona_instruction,
            user_profile_input,
            session_brief_input,
            image_viewer: None,
            image_scan_key: String::new(),
            auto_name,
            auto_prompt,
            auto_time,
            auto_hours,
            auto_kind: AutoKind::Daily,
            auto_nl,
            auto_parsing: false,
            auto_suggested: zex_core::scope::AutoScope::default(),
            auto_scope: zex_core::scope::AutoScope::default(),
            auto_scope_input,
            session_scroll: gpui::ScrollHandle::new(),
            models_expanded: std::collections::HashSet::new(),
            extensions: zex_extension::scan_default(),
            ext_mtimes: std::collections::HashMap::new(),
            ext_host: None,
            dashboard_card_views: std::collections::HashMap::new(),
            dashboard_card_errors: std::collections::HashMap::new(),
            dashboard_card_stamps: std::collections::HashMap::new(),
            subagent_panel_width: DEFAULT_PANEL_WIDTH,
            subagent_resizing: false,
            subagent_drag_origin: (0.0, 0.0),
            pending_approvals: Vec::new(),
            store,
            cwd,
            model,
            usage: Usage::default(),
            titlebar_click_at: None,
        };

        // 启动后连 MCP 服务：连接要 spawn 子进程并等握手，异步做，
        // 不阻塞窗口显示。连上后把状态填进设置页。
        {
            let cfg = view.config.clone();
            // 连接会 spawn 子进程并等握手，放到后台线程：
            // 服务端启动慢的话不该让窗口卡住
            let task = cx
                .background_executor()
                .spawn(async move { zex_app::connect_mcp_servers(&cfg) });
            cx.spawn(async move |this, cx| {
                let (_tools, status, _hub) = task.await;
                if status.is_empty() {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    this.mcp_status = status;
                    cx.notify();
                });
            })
            .detach();
        }

        // 测试钩子：ZEX_AUTO_SETTINGS=model|skill|mcp|about 直接打开设置页
        if let Ok(tab) = std::env::var("ZEX_AUTO_SETTINGS") {
            view.settings = Some(match tab.as_str() {
                "skill" => SettingsTab::Skill,
                "mcp" => SettingsTab::Mcp,
                "extension" | "ext" => SettingsTab::Extension,
                "about" => SettingsTab::About,
                _ => SettingsTab::Model,
            });
            view.ensure_catalog(cx);
        }

        // 方向键：菜单导航与历史回溯
        //
        // 只能在 keystroke interceptor 里做。输入框把 up/down 绑成了
        // 「移动光标」，这一层跑在 keybinding 之前，能先一步把键吃掉；
        // 放在 capture_key_down 里收不到 —— 事件已被 keybinding
        // 标记消费，listener 阶段直接跳过了。
        let weak = cx.entity().downgrade();
        view._key_interceptor = Some(cx.intercept_keystrokes(move |event, window, cx| {
            let key = event.keystroke.key.as_str();

            // Enter：菜单开着时由这里确认选中项。
            // 输入框是多行 Textarea，它收到 Enter 会先往值里插一个换行，
            // 再发 PressEnter —— 等 submit 拿到时值已变成 "@/\n"，
            // 过滤条件带着换行符，候选直接变空。
            if key == "enter" {
                let mut picked = false;
                let _ = weak.update(cx, |this, cx| {
                    if this.menu_is_open() {
                        let cursor = this.menu_cursor;
                        this.menu_pick(cursor, &mut *window, cx);
                        picked = true;
                    }
                });
                if picked {
                    cx.stop_propagation();
                }
                return;
            }

            if key != "up" && key != "down" {
                return;
            }
            let is_up = key == "up";
            let handled = weak
                .update(cx, |this, cx| {
                    // 菜单优先：↑↓ 在候选里走，不动输入框光标
                    if this.menu_is_open() {
                        let n = this.menu_items(cx).len();
                        if is_up {
                            this.menu_cursor = this.menu_cursor.saturating_sub(1);
                        } else if this.menu_cursor + 1 < n {
                            this.menu_cursor += 1;
                        }
                        cx.notify();
                        return true;
                    }
                    // 空输入时回溯历史；有内容就把 ↑↓ 让给输入框
                    if is_up && this.input.read(cx).value().trim().is_empty() {
                        this.recall_history(true, &mut *window, cx);
                        return true;
                    }
                    false
                })
                .unwrap_or(false);
            if handled {
                cx.stop_propagation();
            }
        }));

        // 打开就能打字：否则用户要先点一下输入框，
        // 而这是整个应用唯一的入口
        window.focus(&view.input.focus_handle(cx), cx);
        view
    }

    /// 就地重命名：把输入框里的标题发给内核。
    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.renaming.take() else {
            return;
        };
        let title = self.rename_input.read(cx).value().trim().to_string();
        if !title.is_empty()
            && self
                .cmd_tx
                .try_send(UiCommand::RenameSession {
                    session: zex_core::SessionId::from(session),
                    title,
                })
                .is_ok()
        {
            // 发出去了，等 SessionTitled 事件回来更新侧栏
        }
        cx.notify();
    }

    /// 渲染虚拟列表的第 `ix` 行。
    ///
    /// `messages.len()` 那一行留给流式中的回复 —— 这样"正在输出"和
    /// "已落定的消息"共用同一套跟随逻辑，不必单独处理滚动。
    fn render_row(&self, ix: usize, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let inner = if ix < self.messages.len() {
            self.render_message(&self.messages[ix], ix, 1.0, cx)
        } else {
            self.render_streaming(cx)
        };
        // 左右留出呼吸：不加这层，正文会直接贴到侧栏和窗口右边框上。
        // 上下只留 2px —— 行间距已经由 `with_row_style` 统一管着，
        // 这里再加一份就是双份空隙
        div()
            .px(px(FEED_PAD_X))
            .py(px(2.0))
            .child(inner)
            .into_any_element()
    }

    /// 正在流式输出的那条回复。
    fn render_streaming(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(text) = self.streaming.as_ref() else {
            return div().into_any_element();
        };

        if text.is_empty() {
            // 请求已发出但还没吐字：界面上必须有东西，
            // 否则用户看到的是一个静默的空白，会以为卡死
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_lg()
                                .text_color(rgb(palette().text_dim))
                                .child("思考中"),
                        )
                        // 静态圆点一眼就被当成装饰；让它呼吸起来，
                        // 才看得出"这东西还活着"
                        .child(
                            div()
                                .size(px(6.0))
                                .rounded_full()
                                .bg(rgb(palette().brand))
                                .with_animation(
                                    "thinking-dot",
                                    gpui_kit::Animation::new(std::time::Duration::from_millis(
                                        1200,
                                    ))
                                    .repeat()
                                    .with_max_fps(30.0)
                                    .with_easing(|t: f32| (t * std::f32::consts::PI).sin()),
                                    |el, t| el.opacity(0.25 + 0.75 * t),
                                ),
                        ),
                )
                .into_any_element();
        }

        let content = markdown(text.clone()).into_any_element();
        let _ = cx;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(content)
            // 正文末尾一个跳动的小方块：文字正在一个词一个词地长出来，
            // 没有这个标记，用户分不清"它还在写"和"它写完了在等我"
            .child(
                div()
                    .w(px(7.0))
                    .h(px(15.0))
                    .rounded(px(2.0))
                    .bg(rgb(palette().brand))
                    .with_animation(
                        "stream-caret",
                        gpui_kit::Animation::new(std::time::Duration::from_millis(900))
                            .repeat()
                            // 硬切换而不是渐变：光标就是该跳，渐隐渐显
                            // 看着像在喘气，反而分散注意力
                            .with_easing(|t: f32| if t < 0.5 { 1.0 } else { 0.0 })
                            .with_max_fps(10.0),
                        |el, t| el.opacity(0.1 + 0.9 * t),
                    ),
            )
            .into_any_element()
    }

    /// 让虚拟列表的行数与当前实际内容对齐。
    ///
    /// 只在内容真的变化时动它，避免每帧 reset 把用户滚到一半的位置顶掉。
    fn sync_scroller(&mut self, cx: &mut Context<Self>) {
        let target = self.messages.len() + usize::from(self.streaming.is_some());
        let current = self.scroller.read(cx).item_count();
        if target == current {
            return;
        }
        if target > current {
            self.scroller.update(cx, |s, cx| {
                s.append(target - current, cx);
            });
        } else {
            self.scroller.update(cx, |s, cx| {
                s.reset(target, cx);
            });
        }
    }

    /// 弹出的菜单是否打开。
    fn menu_is_open(&self) -> bool {
        self.slash_open || self.at_open || self.history_search_open
    }

    /// 渲染弹出菜单。
    ///
    /// 键盘（↑↓ + Enter）和鼠标（点击）走同一份候选与同一个游标，
    /// 不会出现"看到 A、执行 B"。
    fn render_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let items = self.menu_items(cx);
        if items.is_empty() {
            return None;
        }
        let hint = if self.slash_open {
            "命令"
        } else if self.at_open {
            "引用文件"
        } else {
            "历史指令"
        };

        let mut menu = div()
            .rounded(px(10.0))
            .border_1()
            .border_color(rgb(palette().border))
            .bg(rgb(palette().bg_main))
            .p_1()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!("{hint}  ↑↓ 选择 · Enter 确认 · Esc 取消")),
            );

        for (i, item) in items.iter().enumerate() {
            let picked = i == self.menu_cursor;
            let label = if self.slash_open {
                SLASH_COMMANDS
                    .iter()
                    .find(|(n, _)| n == item)
                    .map(|(n, d)| format!("{n}  —  {d}"))
                    .unwrap_or_else(|| item.clone())
            } else {
                item.clone()
            };
            let idx = i;
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .rounded(px(6.0));
            if picked {
                row = row.bg(rgb(palette().bg_hover));
            }
            menu = menu.child(
                row.child(div().text_xs().child(if self.slash_open {
                    "›"
                } else if self.at_open {
                    "📄"
                } else {
                    "↺"
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_xs()
                        .text_color(if picked {
                            rgb(palette().text)
                        } else {
                            rgb(palette().text_muted)
                        })
                        .overflow_hidden()
                        .child(label),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.menu_pick(idx, window, cx);
                    }),
                ),
            );
        }
        Some(menu.into_any_element())
    }

    /// 选中菜单里第 `i` 项。
    ///
    /// `/` 只做补全，不执行 —— 命令多带参数（`/model deepseek/…`），
    /// 选中就发出去的话用户没有补参数的余地。`@` 是插入引用，同样不改内容。
    fn menu_pick(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.menu_items(cx);
        let Some(item) = items.get(i).cloned() else {
            return;
        };
        if self.slash_open {
            self.complete_slash(&item, window, cx);
        } else if self.at_open {
            self.insert_at_reference(&item, window, cx);
        } else if self.history_search_open {
            self.input
                .update(cx, |st, cx| st.set_value(item, window, cx));
            self.history_search_open = false;
            cx.notify();
        }
    }

    /// 把选中的命令补全进输入框，光标停在末尾，等用户自己回车执行。
    fn complete_slash(&mut self, cmd: &str, window: &mut Window, cx: &mut Context<Self>) {
        // 带一个尾随空格：多数命令后面要跟参数，直接接着打字即可
        let text = format!("{cmd} ");
        let end = text.len();
        self.input.update(cx, |st, cx| {
            st.set_value(text, window, cx);
            // set_value 内部会 reset_selection（多行输入回到 0），
            // 不显式挪的话下一个字会插到命令前面
            st.set_selected_range(end..end, cx);
        });
        self.menu_cursor = 0;
        self.slash_open = false;
        cx.notify();
    }

    /// 当前菜单的候选。
    ///
    /// 渲染和键盘导航共用这一份：两边各算一次的话，筛选条件一改就会
    /// 出现「看到的是 A、回车执行的是 B」。
    fn menu_items(&self, cx: &Context<Self>) -> Vec<String> {
        if self.slash_open {
            let typed = self.input.read(cx).value().trim_start().to_string();
            SLASH_COMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(&typed))
                .map(|(name, _)| (*name).to_string())
                .collect()
        } else if self.at_open {
            let typed = self.input.read(cx).value().to_string();
            // trim：多行输入框可能在尾部留下换行
            let q = typed
                .rfind('@')
                .map(|i| typed[i + 1..].trim().to_lowercase())
                .unwrap_or_default();
            let mut hits: Vec<String> = self
                .file_index
                .as_ref()
                .map(|all| {
                    all.iter()
                        .filter(|f| f.to_lowercase().contains(&q))
                        .take(8)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            hits.sort_by_key(|f| f.len());
            hits
        } else if self.history_search_open {
            self.input_history.iter().rev().take(8).cloned().collect()
        } else {
            Vec::new()
        }
    }

    /// 扫一遍工作目录，给 `@` 引用用。
    ///
    /// 只在第一次用到时扫，跳过大目录 —— 用户等不了几百毫秒的索引。
    fn ensure_file_index(&mut self) {
        if self.file_index.is_some() {
            return;
        }
        const SKIP: &[&str] = &[
            ".git",
            "target",
            "node_modules",
            "dist",
            "build",
            ".venv",
            "__pycache__",
            ".next",
            ".cache",
            "vendor",
        ];
        const MAX: usize = 4000;
        let mut out = Vec::new();
        let root = std::path::PathBuf::from(&self.cwd);
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 4 || out.len() >= MAX {
                continue;
            }
            let Ok(rd) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || SKIP.contains(&name.as_str()) {
                    continue;
                }
                let path = entry.path();
                if let Ok(ft) = entry.file_type() {
                    if ft.is_dir() {
                        stack.push((path, depth + 1));
                    } else if let Ok(rel) = path.strip_prefix(&root) {
                        out.push(rel.display().to_string());
                    }
                }
            }
        }
        out.sort();
        self.file_index = Some(out);
    }

    /// 把 `@片段` 换成 `@完整路径`。
    fn insert_at_reference(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let v = self.input.read(cx).value().trim_end().to_string();
        let new = match v.rfind('@') {
            Some(i) => format!("{}@{} ", &v[..i], path),
            None => format!("{v}@{path} "),
        };
        let end = new.len();
        self.input.update(cx, |st, cx| {
            st.set_value(new, window, cx);
            st.set_selected_range(end..end, cx);
        });
        self.at_open = false;
        cx.notify();
    }

    /// 执行一条斜杠命令。
    ///
    /// 返回 true 表示这次输入被当作命令消费掉了，不该发给模型。
    /// 这行输入是不是一条斜杠命令。
    ///
    /// 只看第一个词：命令名是 `/new`、`/model` 这种单词，而
    /// `/home/adam/Workspace/x` 是绝对路径。少了这条判断，任何以路径开头
    /// 描述任务的提示词都会被当成"未知命令"吞掉 —— 用户看到的就是
    /// "打了字、按了发送、什么都没发生"。
    fn looks_like_command(text: &str) -> bool {
        let text = text.trim_start();
        let Some(rest) = text.strip_prefix('/') else {
            return false;
        };
        let first = rest.split_whitespace().next().unwrap_or("");
        // 命令名里不该再有分隔符；有就是路径
        if first.contains('/') {
            return false;
        }
        // 单个词也可能是一条路径：`/tmp 下建个文件`、`/home 看一下`。
        // 拿常见系统目录的头一段兜一下 —— 这些不可能是命令名。
        !SYSTEM_ROOT_SEGMENTS
            .iter()
            .any(|seg| seg.eq_ignore_ascii_case(first))
    }

    fn run_slash(&mut self, cmd: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let cmd = cmd.trim();
        let (name, rest) = match cmd.split_once(' ') {
            Some((n, r)) => (n, r.trim()),
            None => (cmd, ""),
        };
        match name {
            "/new" => {
                let tx = self.cmd_tx.clone();
                cx.spawn(async move |_this, _cx| {
                    let _ = tx.send(UiCommand::NewSession).await;
                })
                .detach();
            }
            "/clear" => {
                let tx = self.cmd_tx.clone();
                let session = self.active_session.clone();
                cx.spawn(async move |_this, _cx| {
                    let _ = tx
                        .send(UiCommand::ClearSession {
                            session: zex_core::SessionId::from(session),
                        })
                        .await;
                })
                .detach();
                self.messages.clear();
            }
            "/model" => {
                if rest.is_empty() {
                    self.begin_model_edit(window, cx);
                } else {
                    self.model_input
                        .update(cx, |st, cx| st.set_value(rest, window, cx));
                    self.commit_model_edit(window, cx);
                }
            }
            "/help" | "/?" => {
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: "/new 新会话　/clear 清空当前会话　/model [名称] 切换模型　\
                           /task <内容> 排队到当前任务之后　/help 帮助"
                        .into(),
                });
            }
            _ => {
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: format!("没有 `{name}` 这个命令。试试 /help"),
                });
            }
        }
        self.input.update(cx, |st, cx| st.set_value("", window, cx));
        self.slash_open = false;
        cx.notify();
        true
    }

    /// 点麦克风：开始录音，再点停止并转写。
    fn toggle_recording(&mut self, cx: &mut Context<Self>) {
        if self.transcribing {
            return;
        }
        if self.recording.is_some() {
            let Some(rec) = self.recording.take() else {
                return;
            };
            let secs = rec.elapsed().as_secs();
            if secs == 0 {
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: "录得太短了，按住多说一会儿".into(),
                });
                cx.notify();
                return;
            }
            self.status = "识别中…".into();
            self.transcribing = true;
            let tx = self.cmd_tx.clone();
            // 停止录音要等后台线程收尾，别卡住界面
            cx.spawn(async move |this, cx| {
                let wav = rec.stop();
                let _ = this.update(cx, |this, cx| match wav {
                    Ok(bytes) => {
                        let _ = tx.try_send(UiCommand::Transcribe { audio: bytes });
                    }
                    Err(e) => {
                        this.transcribing = false;
                        this.status = "Ready".into();
                        this.messages.push(MsgItem {
                            kind: MsgKind::System,
                            text: format!("录音失败：{e}"),
                        });
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
            return;
        }

        match zex_voice::Recording::start() {
            Ok(rec) => {
                self.recording = Some(rec);
                self.status = "录音中…（再点一次结束）".into();
                // 每秒刷新时长；超过 110 秒自动停 —— ASR 上限 120 秒，
                // 撞上限会直接 400，不如提前收尾
                cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(1))
                            .await;
                        let Some(secs) = this
                            .update(cx, |this, cx| {
                                let s = this.recording.as_ref().map(|r| r.elapsed().as_secs());
                                if let Some(s) = s {
                                    this.status = format!("录音中 {s}s（再点一次结束）");
                                    if s >= 110 {
                                        this.toggle_recording(cx);
                                    }
                                    cx.notify();
                                }
                                s
                            })
                            .ok()
                            .flatten()
                        else {
                            break;
                        };
                        if secs == 0 || secs >= 110 {
                            break;
                        }
                    }
                })
                .detach();
            }
            Err(e) => {
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: format!("无法开始录音：{e}"),
                });
            }
        }
        cx.notify();
    }

    /// 点模型名进入编辑：预填当前值，回车生效。
    ///
    /// 做成可编辑而不是固定下拉：配置里的 provider 组合是用户自己写的，
    /// 界面猜不准他想配哪个模型名。
    fn begin_model_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cur = self
            .selected_model
            .clone()
            .unwrap_or_else(|| self.model.clone());
        self.model_input
            .update(cx, |st, cx| st.set_value(cur, window, cx));
        self.editing_model = true;
        cx.notify();
    }

    /// 提交模型编辑。空输入等于取消。
    fn commit_model_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v = self.model_input.read(cx).value().trim().to_string();
        self.editing_model = false;
        if v.is_empty() {
            cx.notify();
            return;
        }
        // 只接受配置里声明过的 provider，否则那一轮会静默用默认模型
        // 认「provider/model」和「光写模型名」两种写法：
        // 光写模型名时，只要它属于任一声明过的 provider 就放行
        let ok = self
            .models_by_provider
            .values()
            .any(|list| list.iter().any(|m| m == &v))
            || self
                .models_by_provider
                .contains_key(v.split('/').next().unwrap_or(""));
        if ok {
            self.selected_model = if v == self.model { None } else { Some(v) };
        } else {
            self.messages.push(MsgItem {
                kind: MsgKind::System,
                text: format!("模型 `{v}` 不在配置里，仍用 {}", self.model),
            });
        }
        let _ = window;
        cx.notify();
    }

    /// 把拖进来的文件收成附件。
    ///
    /// 图片读成 base64（模型能直接看），其它类型只记路径 ——
    /// 让模型按需用 fs_read 读，比一股脑塞进上下文省 token。
    fn add_attachments(&mut self, paths: &[std::path::PathBuf], cx: &mut Context<Self>) {
        for p in paths {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.display().to_string());

            let ext = p
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let media_type = match ext.as_str() {
                "png" => "image/png",
                "jpg" | "jpeg" => "image/jpeg",
                "gif" => "image/gif",
                "webp" => "image/webp",
                _ => "",
            };

            let image_b64 = if media_type.is_empty() {
                None
            } else {
                match std::fs::read(p) {
                    // 空文件编出来是空串，当成图片发出去 provider 会 400，
                    // 所以这里就退回"按文件处理"
                    Ok(bytes) if !bytes.is_empty() => Some(base64_encode(&bytes)),
                    Ok(_) => {
                        tracing::warn!(path = %p.display(), "图片是空文件，改按附件处理");
                        None
                    }
                    Err(e) => {
                        tracing::warn!(path = %p.display(), error = %e, "读图片失败");
                        None
                    }
                }
            };

            // 同一个文件别重复加
            if self.attachments.iter().any(|a| a.path == *p) {
                continue;
            }
            self.attachments.push(Attachment {
                path: p.clone(),
                name,
                image_b64,
                media_type: media_type.to_string(),
            });
        }
        cx.notify();
    }

    /// 处理一份粘贴内容：图片/文件收成附件，纯文本交给输入框。
    ///
    /// 返回 true 表示已消费（不要再插文本）。
    ///
    /// 键盘 Ctrl+V 和右键菜单的 Paste 都汇集到这里 —— 组件库的
    /// `on_paste` 钩子对两条路径一致，分开处理只会漏掉其中一条。
    fn take_paste(&mut self, item: &gpui::ClipboardItem, cx: &mut Context<Self>) -> bool {
        let mut took = false;
        let mut pasted_paths: Vec<std::path::PathBuf> = Vec::new();

        for entry in &item.entries {
            match entry {
                gpui::ClipboardEntry::Image(img) => {
                    if self.push_pasted_image(&img.bytes, img.format) {
                        took = true;
                    }
                }
                gpui::ClipboardEntry::ExternalPaths(paths) => {
                    // 文件管理器里复制文件 → 粘贴，直接当附件收下
                    pasted_paths.extend(paths.paths().iter().cloned());
                    took = true;
                }
                gpui::ClipboardEntry::String(_) => {
                    // 文本留给输入框，不在这里抢
                }
            }
        }

        if !pasted_paths.is_empty() {
            self.add_attachments(&pasted_paths, cx);
        }
        if took {
            cx.notify();
        }
        took
    }

    /// 把一段图片字节收成附件。返回 false 表示同内容的已经在了。
    fn push_pasted_image(&mut self, bytes: &[u8], format: gpui::ImageFormat) -> bool {
        let (ext, media) = match format {
            gpui::ImageFormat::Png => ("png", "image/png"),
            gpui::ImageFormat::Jpeg => ("jpg", "image/jpeg"),
            gpui::ImageFormat::Webp => ("webp", "image/webp"),
            gpui::ImageFormat::Gif => ("gif", "image/gif"),
            gpui::ImageFormat::Bmp => ("bmp", "image/bmp"),
            // SVG 走不了多模态通道（模型看的是位图），明确跳过而不是塞进去
            _ => return false,
        };

        // 剪贴板偶尔给空字节（图片读取失败但格式已识别）。
        // 收进来会变成一张"空图片"，发出去就是 400
        if bytes.is_empty() {
            tracing::warn!("粘贴的图片内容为空，已忽略");
            return false;
        }

        let b64 = base64_encode(bytes);
        // 同一张图连点两次粘贴很常见，按内容去重
        if self
            .attachments
            .iter()
            .any(|a| a.image_b64.as_deref() == Some(b64.as_str()))
        {
            return false;
        }

        // 序号取当前图片数，只是为了给个能看的名字
        let n = self
            .attachments
            .iter()
            .filter(|a| a.image_b64.is_some())
            .count()
            + 1;
        let name = format!("粘贴的图片 {n}.{ext}");
        self.attachments.push(Attachment {
            // 虚拟路径：仅用于去重，不会出现在 prompt 里
            path: std::path::PathBuf::from(format!("paste://{n}.{ext}")),
            name,
            image_b64: Some(b64),
            media_type: media.to_string(),
        });
        true
    }

    /// ↑↓ 在历史里走。
    ///
    /// 只在输入框为空时触发（见根元素的 `ZexEmpty` context），
    /// 所以不会抢掉多行编辑里的光标上下移动。
    fn recall_history(&mut self, prev: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.input_history.is_empty() {
            return;
        }

        if prev {
            let next = match self.history_cursor {
                None => {
                    // 第一次回溯：先记住正在打的内容，回来时还原
                    self.history_draft = self.input.read(cx).value().to_string();
                    self.input_history.len() - 1
                }
                Some(0) => 0, // 已经在最旧的一条
                Some(i) => i - 1,
            };
            self.history_cursor = Some(next);
            let text = self.input_history[next].clone();
            self.input
                .update(cx, |st, cx| st.set_value(text, window, cx));
        } else {
            match self.history_cursor {
                None => return,
                Some(i) if i + 1 < self.input_history.len() => {
                    self.history_cursor = Some(i + 1);
                    let text = self.input_history[i + 1].clone();
                    self.input
                        .update(cx, |st, cx| st.set_value(text, window, cx));
                }
                Some(_) => {
                    // 走到最新一条之后再按 ↓ 就回到草稿
                    self.history_cursor = None;
                    let draft = std::mem::take(&mut self.history_draft);
                    self.input
                        .update(cx, |st, cx| st.set_value(draft, window, cx));
                }
            }
        }
        cx.notify();
    }

    /// 输入框高度：跟着内容长，三行起步、六行封顶。
    ///
    /// 起步三行是刻意的：一句话的指令一行就够，但真正有价值的需求
    /// 往往要分点写，给足初始空间比让用户先看见一条缝强。
    fn composer_height(&self, cx: &Context<Self>) -> f32 {
        const LINE: f32 = 22.0;
        const MIN_LINES: usize = 3;
        const MAX_LINES: usize = 6;
        let text = self.input.read(cx).value();
        // 显式换行 + 视觉折行都算；按 60 字估一行，粗一点够用
        let explicit = text.split('\n').count();
        let wrapped = text.chars().count() / 60 + 1;
        let lines = explicit.max(wrapped).clamp(MIN_LINES, MAX_LINES);
        LINE * lines as f32 + 8.0
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 菜单开着的话，回车是"确认选中项"而不是发送
        if self.menu_is_open() {
            let cursor = self.menu_cursor;
            self.menu_pick(cursor, window, cx);
            return;
        }

        let mut text = self.input.read(cx).value().trim().to_string();
        // 只有"真的没内容"才拦。上一轮还在跑不是拒收的理由 —— 见 `queued`。
        if text.is_empty() && self.attachments.is_empty() {
            return;
        }

        // `/task` 是个修饰符而不是独立命令：它把后面的话标成"排队等这一轮
        // 结束"，而不是插话。所以要在命令分发之前摘掉前缀，剩下的当正文发。
        let mut queued_only = false;
        if let Some(rest) = text.strip_prefix("/task") {
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                let rest = rest.trim().to_string();
                if rest.is_empty() {
                    self.messages.push(MsgItem {
                        kind: MsgKind::System,
                        text: "用法：/task <要做的事>　—— 任务执行中用它排队，等这一轮结束再开始"
                            .into(),
                    });
                    self.input.update(cx, |st, cx| st.set_value("", window, cx));
                    cx.notify();
                    return;
                }
                text = rest;
                queued_only = true;
            }
        }

        // 斜杠命令不发给模型。判据见 `looks_like_command`：
        // 以绝对路径开头的提示词（`/home/u/x 在这个目录下…`）是正文，不是命令。
        if !queued_only && Self::looks_like_command(&text) {
            self.run_slash(&text, window, cx);
            return;
        }

        // 图片走多模态通道，其它文件只在正文里留个路径让模型自己读
        let mut images = Vec::new();
        for a in &self.attachments {
            match &a.image_b64 {
                // 空 base64 不是能发的图片，静默跳过（历史数据里也可能有）
                Some(b64) if !b64.trim().is_empty() => {
                    // 落盘存成 `blob:<sha256>`，消息里只留这一行引用。
                    // 直接存 base64 的话，一张 14 MB 的截图会把数据库和
                    // 内存一起撑大（实测库被堆到 128 MB）。
                    // 落盘失败就退回内联：宁可库大一点，不能把用户的图弄丢。
                    let blob_id = match base64_decode(b64) {
                        Some(bytes) => match self.store.blobs().put(&bytes) {
                            Ok(id) => id,
                            Err(e) => {
                                tracing::warn!(error = %e, name = %a.name, "图片落盘失败，退回内联存储");
                                b64.clone()
                            }
                        },
                        None => {
                            tracing::warn!(name = %a.name, "图片 base64 解不开，按原样存");
                            b64.clone()
                        }
                    };
                    images.push(zex_core::message::ImageRef {
                        media_type: a.media_type.clone(),
                        blob_id,
                    });
                }
                Some(_) => {
                    tracing::warn!(name = %a.name, "图片附件内容为空，不发给模型");
                }
                None => {
                    text.push_str(&format!("\n\n[附带文件] {}", a.path.display()));
                }
            }
        }
        if text.trim().is_empty() {
            text = "请查看附件。".to_string();
        }

        // 记历史：重复的相邻指令不重复记
        if self.input_history.last() != Some(&text) {
            self.input_history.push(text.clone());
        }
        self.history_cursor = None;
        self.history_draft.clear();

        // 图片进信息流：用户要看到自己发了什么，
        // 而不是只剩一句"请查看附件"。必须在 clear 之前取。
        // 缩略图只记引用：字节等消息真正画出来时再取（见 `image_for`）。
        // 这里原本会把每张图都 base64 解码一遍再包成 `gpui::Image`，
        // 而它的 `bytes` 会跟着消息一路活在内存里。
        let shown_images: Vec<MsgImage> = images
            .iter()
            .map(|r| MsgImage {
                blob_id: r.blob_id.clone(),
                media_type: r.media_type.clone(),
            })
            .collect();
        self.attachments.clear();

        self.input
            .update(cx, |state, cx| state.set_value("", window, cx));
        // 发出去了就不再是草稿：留着的话切走再切回来会"复活"刚发的内容
        self.drafts.remove(&self.active_session);
        // 派了活就要看到它跑：从工作台自动进入对话视图
        self.mode = ViewMode::Chat;

        if self.running {
            if queued_only {
                // follow-up：等这一轮跑完再开始。不打断正在做的事。
                //
                // **不在这里 push 气泡**：那条回答还在流式输出、还没落到
                // messages 里，现在插进去就排在自己要回应的回答前面了。
                // 轮到它时再画。
                self.queued.push_back(QueuedPrompt {
                    text,
                    images,
                    shown: shown_images,
                    steered: false,
                });
                self.status = format!("排队中 · {} 条，本轮结束后发送", self.queued.len());
                cx.notify();
                return;
            }

            // steering：直接投给正在跑的那一轮，下一个 step 开头生效。
            //
            // 气泡**立即**画出来 —— 插话和排队不一样，它是"现在就说"，
            // 用户该马上看到自己说了什么。位置在信息流末尾（当前回答
            // 还在流式中），读下来正是"我说了一句，然后它继续"。
            self.messages.push(MsgItem {
                kind: MsgKind::User {
                    images: shown_images,
                },
                text: text.clone(),
            });
            // 同时也进队列：万一这一轮已经走到最后一步，插话等不到下一个
            // step 了，`TurnEnded` 会把它当 follow-up 补发。收到
            // `SteerApplied` 就从队列里划掉，两条路径不会同时生效。
            self.queued.push_back(QueuedPrompt {
                text: text.clone(),
                images: images.clone(),
                shown: Vec::new(),
                steered: true,
            });
            self.dispatch_steer(text, images, cx);
            self.sync_scroller(cx);
            cx.notify();
            return;
        }

        self.messages.push(MsgItem {
            kind: MsgKind::User {
                images: shown_images,
            },
            text: text.clone(),
        });
        self.streaming = Some(String::new());
        self.running = true;
        self.status = "思考中…".into();
        self.dispatch_prompt(text, images, cx);
        self.sync_scroller(cx);
        cx.notify();
    }

    /// 把一句话投给正在跑的那一轮（steering）。
    ///
    /// 走的是收件箱，不开新轮：agent 下一个 step 开头就会并进上下文。
    fn dispatch_steer(
        &mut self,
        text: String,
        images: Vec<zex_core::message::ImageRef>,
        cx: &mut Context<Self>,
    ) {
        let tx = self.cmd_tx.clone();
        let session = self.active_session.clone();
        cx.spawn(async move |_this, _cx| {
            let _ = tx
                .send(UiCommand::Steer {
                    session: zex_core::SessionId::from(session),
                    text,
                    attachments: images,
                })
                .await;
        })
        .detach();
    }

    /// 把一条输入交给内核。
    ///
    /// 只负责发送，不碰界面状态。`submit` 和「排队消息自动接着发」都走这里 ——
    /// 气泡由各自调用方画，因为排队的那些要等到轮到自己才出现在信息流里。
    fn dispatch_prompt(
        &mut self,
        text: String,
        images: Vec<zex_core::message::ImageRef>,
        cx: &mut Context<Self>,
    ) {
        // 先同步到绑定的群：手机上能看到电脑端在问什么
        self.echo_to_im(
            &zex_core::SessionId::from(self.active_session.as_str()),
            &text,
        );
        let tx = self.cmd_tx.clone();
        let session = self.active_session.clone();
        let selected_model = self.selected_model.clone();
        let run_mode = self.run_mode;
        let thinking = self.thinking;
        cx.spawn(async move |_this, _cx| {
            let _ = tx
                .send(UiCommand::UserPrompt {
                    session: zex_core::SessionId::from(session),
                    text,
                    attachments: images,
                    model: selected_model,
                    mode: Some(run_mode),
                    thinking: Some(thinking),
                    // 用户自己发的话没有预设权限范围：该问就问
                    scope: None,
                    automation: None,
                })
                .await;
        })
        .detach();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.cancelling {
            // 已经点过了，后端正在收尾。再发一遍没有意义
            return;
        }
        self.cancelling = true;
        // 用户按停止就是"到此为止"。排队里的话不再替他发出去 ——
        // 按了停止之后程序又自己跑起来，比不让发更让人意外
        let dropped = self.queued.len();
        self.queued.clear();
        if dropped > 0 {
            // 说在信息流里而不是 `status`：后者目前没有任何地方渲染
            self.messages.push(MsgItem {
                kind: MsgKind::System,
                text: format!("已停止；{dropped} 条排队消息未发送"),
            });
        }
        let tx = self.cmd_tx.clone();
        let session = self.active_session.clone();
        self.status = "正在停止…".into();
        cx.spawn(async move |_this, _cx| {
            let _ = tx
                .send(UiCommand::Cancel {
                    session: zex_core::SessionId::from(session),
                })
                .await;
        })
        .detach();
        cx.notify();
    }

    /// 打开右侧面板，看某个子智能体在干什么。
    ///
    /// 从库里读一份快照 —— 切会话那套会丢掉当前对话，而用户这里
    /// 只是想「瞄一眼」。
    /// 当前会话派生的子智能体。
    ///
    /// 团队是**按会话**的：registry 里存着所有会话派出去的 agent，
    /// 但界面上只该看到自己这边的 —— 否则切到别的对话，
    /// 门口还杵着一队不相干的人在报进度。
    fn visible_team(&self) -> Vec<&zex_core::event::SubAgentView> {
        self.team
            .iter()
            .filter(|a| a.parent_session == self.active_session)
            .collect()
    }

    fn open_subagent_panel(&mut self, id: &str, cx: &mut Context<Self>) {
        let info = self.team.iter().find(|a| a.id == id).cloned();
        let (session, description, status, id) = match info {
            Some(a) => (a.session, a.description, a.status, a.id),
            None => {
                // 团队快照里没有（可能被 try_send 丢了），查库
                match self
                    .store
                    .list_sub_agents()
                    .ok()
                    .and_then(|list| list.into_iter().find(|r| r.id == id))
                {
                    Some(r) => (r.session_id, r.description, format!("{:?}", r.status), r.id),
                    None => return,
                }
            }
        };

        let messages = load_session_items(&self.store, &session);
        let tab = PanelTab::SubAgent(SubAgentPanel {
            id,
            session,
            description,
            status,
            messages,
            streaming: None,
        });
        self.activate_or_push_tab(tab, cx);
    }

    /// 把标签放进来：已有同键的就切过去，没有才新建一页。
    fn activate_or_push_tab(&mut self, tab: PanelTab, cx: &mut Context<Self>) {
        let key = tab.key();
        let panel = self.right_panel.get_or_insert_with(|| RightPanel {
            tabs: Vec::new(),
            active: 0,
        });
        match panel.tabs.iter().position(|t| t.key() == key) {
            Some(i) => panel.active = i,
            None => {
                panel.tabs.push(tab);
                panel.active = panel.tabs.len() - 1;
            }
        }
        cx.notify();
    }

    /// 在右侧面板打开一个文件。
    ///
    /// 已经开着就切过去，不重复开标签 —— 反复点同一个文件
    /// 会攒出一排一模一样的页。
    fn open_file_tab(&mut self, path: &str, cx: &mut Context<Self>) {
        let abs = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("{}/{}", self.cwd.trim_end_matches('/'), path)
        };
        let tab = PanelTab::File(load_file_preview(&abs, &self.cwd));
        self.activate_or_push_tab(tab, cx);
    }

    /// 关掉第 `i` 个标签；全关完就把面板收起来。
    fn close_panel_tab(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.right_panel else {
            return;
        };
        if i >= panel.tabs.len() {
            return;
        }
        panel.tabs.remove(i);
        if panel.tabs.is_empty() {
            self.right_panel = None;
        } else if panel.active >= panel.tabs.len() {
            panel.active = panel.tabs.len() - 1;
        } else if panel.active > i {
            panel.active -= 1;
        }
        cx.notify();
    }

    /// 从队列里挑一个审批摆出来。
    ///
    /// 优先当前会话 —— 用户正看着这个，替他串行处理最符合直觉。
    /// 别的会话的请求会一直排着，直到切过去。
    fn show_next_approval(&mut self, cx: &mut Context<Self>) {
        if self.approval.is_some() {
            return;
        }
        let pos = self
            .pending_approvals
            .iter()
            .position(|(s, _)| *s == self.active_session);
        if let Some(pos) = pos {
            let (_, req) = self.pending_approvals.remove(pos);
            self.flush_streaming(cx);
            self.status = "等待确认".into();
            self.approval = Some(req);
        } else if !self.pending_approvals.is_empty() {
            self.status = format!("其它会话有 {} 个待确认", self.pending_approvals.len());
        }
        cx.notify();
    }

    /// 把运行模式推给内核，并处理"正挂着的那条审批"。
    ///
    /// 只改界面状态是不够的：模式是**按轮**取快照的，任务跑一半时切到
    /// 完全访问，那一轮手里还是老模式，于是继续弹确认。用户看到的就是
    /// "我都切完全访问了，怎么还问我"。所以这里多走两步：
    ///
    /// 1. 发 `SetMode` 给内核，改掉那一轮共享的那个句柄 —— 下一句命令起效；
    /// 2. 已经弹出来的那条，按新模式重新判一次，能放行就直接放行，
    ///    不然用户还得为"切模式之前问的那一句"再点一次。
    ///
    /// 第 2 步**绝不碰不可逆操作**：L3 永远逐次确认，这是底线，
    /// 切什么模式都不豁免。
    fn push_mode_to_kernel(&mut self, mode: zex_core::RunMode, cx: &mut Context<Self>) {
        let session = zex_core::SessionId::from(self.active_session.clone());
        let _ = self.cmd_tx.try_send(UiCommand::SetMode { session, mode });

        // 判据不在这里手写：问策略层"这个模式会不会放行这一档风险"，
        // 免得矩阵抄两份、抄漏一格就退化成"切了还问"
        let Some(req) = self.approval.as_ref() else {
            return;
        };
        if zex_policy::auto_allows(mode, req.risk) {
            // 复用正常审批路径：一样的落库、一样的"处理下一个"
            self.respond(true, false, cx);
        }
    }

    fn respond(&mut self, approve: bool, remember: bool, cx: &mut Context<Self>) {
        let Some(req) = self.approval.take() else {
            return;
        };
        let broker = self.broker.clone();
        let id: ApprovalId = req.id.clone();
        let grantable = req.grantable;

        self.status = if approve {
            "执行中…".into()
        } else {
            "已拒绝".into()
        };
        self.notify_im_approval_result(&req.tool, approve, &self.active_session);
        // 处理完一个就摆出下一个，别让排队的一直等着
        self.show_next_approval(cx);

        cx.spawn(async move |_this, _cx| {
            if approve {
                let scope = if remember && grantable {
                    Some(RememberScope::Pattern {
                        pattern: None,
                        days: None,
                    })
                } else {
                    None
                };
                let _ = broker
                    .resolve(
                        &id,
                        zex_agent::ApprovalDecision::Approve { remember: scope },
                    )
                    .await;
            } else {
                let _ = broker
                    .resolve(
                        &id,
                        zex_agent::ApprovalDecision::Reject {
                            reason: "用户在界面上拒绝".into(),
                        },
                    )
                    .await;
            }
        })
        .detach();

        cx.notify();
    }

    /// 这个事件是否属于当前正在看的会话。
    ///
    /// 并行执行时内核会同时产出多个会话的事件；不属于当前会话的
    /// 一律不往视图里放，否则两个任务的内容会串在一起。
    fn is_active(&self, session: &zex_core::SessionId) -> bool {
        session.as_str() == self.active_session
    }

    /// 后台会话跑完：浮一条提示 + 弹系统通知。
    ///
    /// 只在用户**没看着**那个会话时叫：正盯着的那个，结果就在眼前。
    /// 取消不提示 —— 那是用户自己按的，不需要再被告知一遍。
    fn announce_finished(
        &mut self,
        session: &zex_core::SessionId,
        reason: &zex_core::EndReason,
        cx: &mut Context<Self>,
    ) {
        let (what, kind) = match reason {
            zex_core::EndReason::Completed => ("任务完成", ToastKind::Done),
            zex_core::EndReason::MaxSteps { .. } => ("步数已达上限，先停下了", ToastKind::Done),
            zex_core::EndReason::BudgetExhausted => ("上下文预算用尽，先停下了", ToastKind::Done),
            zex_core::EndReason::Failed { .. } => ("执行出错", ToastKind::Error),
            // 用户自己按的停止，不用再通知一遍
            zex_core::EndReason::Cancelled => return,
        };

        let title = self
            .sessions
            .iter()
            .find(|s| s.id == session.as_str())
            .map(|s| s.title.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "会话".into());

        let text = format!("{title} · {what}");
        self.push_toast(text.clone(), Some(session.to_string()), kind, cx);

        // 系统通知放在独立线程：`show()` 是阻塞的（Linux 走 DBus 往返），
        // 在 UI 线程上调会把窗口卡一下
        std::thread::spawn(move || {
            let _ = notify_rust::Notification::new()
                .appname("Zex")
                .summary("Zex")
                .body(&text)
                .timeout(notify_rust::Timeout::Milliseconds(6000))
                .show();
        });
    }

    /// 浮一条提示，几秒后自己消失。
    fn push_toast(
        &mut self,
        text: String,
        session: Option<String>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_toast_id;
        self.next_toast_id += 1;
        self.toasts.push(Toast {
            id,
            text,
            session,
            kind,
        });
        cx.notify();

        // 同时浮超过三张就是刷屏了，老的先走
        while self.toasts.len() > 3 {
            self.toasts.remove(0);
        }

        cx.spawn(async move |this, cx| {
            // gpui 的执行器不是 tokio runtime，`tokio::time::sleep` 在这里
            // 会因为没有 reactor 直接 panic —— 用它自己的定时器
            cx.background_executor()
                .timer(std::time::Duration::from_secs(5))
                .await;
            this.update(cx, |this, cx| {
                this.toasts.retain(|t| t.id != id);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// 把事件镜像到右侧面板。
    ///
    /// 返回 true 表示这个事件属于面板正在看的那个子智能体，已经消费掉，
    /// 不该再走主对话的逻辑。
    fn mirror_to_panel(&mut self, ev: &CoreEvent) -> bool {
        let Some(rp) = &mut self.right_panel else {
            return false;
        };
        let session = match ev {
            CoreEvent::TurnStarted { session, .. }
            | CoreEvent::Token { session, .. }
            | CoreEvent::Thinking { session, .. }
            | CoreEvent::ToolCallBegin { session, .. }
            | CoreEvent::ToolCallEnd { session, .. }
            | CoreEvent::TurnEnded { session, .. }
            | CoreEvent::ContextCompacted { session, .. } => session,
            _ => return false,
        };
        // 面板可能是文件标签在前、agent 在后，按 session 找那个 agent 页
        let Some(panel) = rp.tabs.iter_mut().find_map(|t| match t {
            PanelTab::SubAgent(p) if p.session == session.as_str() => Some(p),
            _ => None,
        }) else {
            return false;
        };

        match ev {
            CoreEvent::TurnStarted { .. } => {
                panel.streaming.get_or_insert_with(String::new);
                panel.status = "执行中".into();
            }
            CoreEvent::Token { text, .. } => {
                panel
                    .streaming
                    .get_or_insert_with(String::new)
                    .push_str(text);
            }
            CoreEvent::ToolCallBegin {
                name,
                arguments,
                risk,
                ..
            } => {
                // 先把攒着的文本落成一条消息，保持顺序
                if let Some(buf) = panel.streaming.take() {
                    if !buf.trim().is_empty() {
                        panel.messages.push(MsgItem {
                            kind: MsgKind::Assistant,
                            text: buf,
                        });
                    }
                }
                push_tool_step(
                    &mut panel.messages,
                    ToolStep {
                        name: name.clone(),
                        args: compact_args(arguments),
                        risk: risk.label().to_string(),
                        result: None,
                        preview: None,
                        image_src: None,
                    },
                );
            }
            CoreEvent::ToolCallEnd {
                ok, brief, image, ..
            } => {
                // 并进前面那条调用；配不上就单独摆一条
                if !merge_tool_result(&mut panel.messages, *ok, brief.clone(), image.clone()) {
                    push_tool_step(
                        &mut panel.messages,
                        ToolStep {
                            name: String::new(),
                            args: String::new(),
                            risk: String::new(),
                            result: Some(ToolOutcome {
                                ok: *ok,
                                output: brief.clone(),
                            }),
                            preview: None,
                            image_src: None,
                        },
                    );
                }
            }
            CoreEvent::TurnEnded { reason, .. } => {
                if let Some(buf) = panel.streaming.take() {
                    if !buf.trim().is_empty() {
                        panel.messages.push(MsgItem {
                            kind: MsgKind::Assistant,
                            text: buf,
                        });
                    }
                }
                panel.status = if matches!(reason, zex_core::EndReason::Completed) {
                    "已完成".into()
                } else {
                    "已结束".into()
                };
            }
            _ => {}
        }
        true
    }

    fn handle_event(&mut self, ev: CoreEvent, window: &mut Window, cx: &mut Context<Self>) {
        // 扩展自检请求：工具那边在等回音，必须由 UI 线程画一帧才答得出来
        // 工作台布局被模型改过：以磁盘为准重读一次。
        // 不直接信任内存里的那份 —— 工具写的是文件，两边会分叉
        if matches!(&ev, CoreEvent::DashboardChanged) {
            if let Some(cfg) = zex_app::read_file_config() {
                self.config.dashboard = cfg.dashboard;
            }
            cx.notify();
            return;
        }
        if let CoreEvent::ExtensionCheck { id, app_id } = &ev {
            let (id, app_id) = (id.clone(), app_id.clone());
            self.run_extension_check(&id, &app_id, cx);
            return;
        }
        // 扩展的会话先认领：它的事件不该进主对话，也不该进子智能体面板
        if self.mirror_to_extension(&ev, cx) {
            cx.notify();
            return;
        }
        // 面板正在看的那个子智能体，它的事件直接喂给面板
        if self.mirror_to_panel(&ev) {
            cx.notify();
            return;
        }
        match ev {
            // 上面已经提前处理并 return，这里只是让 match 穷尽
            CoreEvent::ExtensionCheck { .. } => {}
            CoreEvent::DashboardChanged => {}
            CoreEvent::Transcribed { text, error } => {
                self.transcribing = false;
                match (text, error) {
                    (Some(t), _) => {
                        // 接到已有内容后面，别把用户打的字冲掉
                        let cur = self.input.read(cx).value().to_string();
                        let joined = if cur.trim().is_empty() {
                            t
                        } else {
                            format!("{cur} {t}")
                        };
                        // set_value 要 window，handle_event 这里拿不到，
                        // 走 update_in 借一帧
                        cx.spawn(async move |this, cx| {
                            this.update_in(cx, |this, window, cx| {
                                this.input
                                    .update(cx, |st, cx| st.set_value(joined, window, cx));
                                cx.notify();
                            })
                            .ok();
                        })
                        .detach();
                        self.status = "Ready".into();
                    }
                    (None, Some(e)) => {
                        self.messages.push(MsgItem {
                            kind: MsgKind::System,
                            text: format!("语音识别失败：{e}"),
                        });
                        self.status = "Ready".into();
                    }
                    _ => {}
                }
                cx.notify();
            }
            CoreEvent::PanelControl { open, agent } => {
                if open {
                    // 指定了就看那个；没指定就挑一个能看的 ——
                    // 优先正在跑的，其次最近的
                    let target = agent.or_else(|| {
                        let team = self.visible_team();
                        team.iter()
                            .find(|a| a.status == "执行中")
                            .or_else(|| team.first())
                            .map(|a| a.id.clone())
                    });
                    match target {
                        Some(id) => self.open_subagent_panel(&id, cx),
                        None => {
                            // 没子智能体可看：说清楚，而不是开了个空面板
                            self.messages.push(MsgItem {
                                kind: MsgKind::System,
                                text: "当前会话没有子智能体，右侧面板没有内容可显示".into(),
                            });
                            cx.notify();
                        }
                    }
                } else if self.right_panel.is_some() {
                    self.right_panel = None;
                    cx.notify();
                }
            }
            CoreEvent::TeamUpdated { agents } => {
                // 面板里开着的 agent 状态要跟着团队一起变，
                // 否则会出现「面板说已完成、团队说执行中」这种自相矛盾。
                if let Some(rp) = &mut self.right_panel {
                    for tab in &mut rp.tabs {
                        if let PanelTab::SubAgent(panel) = tab {
                            if let Some(a) = agents.iter().find(|a| a.id == panel.id) {
                                panel.status = a.status.clone();
                                panel.description = a.description.clone();
                            }
                        }
                    }
                }
                self.team = agents;
                self.tasks = load_tasks(&self.store);
                cx.notify();
            }
            CoreEvent::TurnStarted { session, turn: _ } => {
                // 先记下来，跟是不是当前会话无关 —— 侧栏要显示所有在跑的
                self.running_sessions.insert(session.to_string());
                if !self.is_active(&session) {
                    self.status = "其它会话在后台执行".into();
                    return;
                }
                self.streaming.get_or_insert_with(String::new);
                self.running = true;
                self.status = "思考中…".into();
            }
            CoreEvent::Token {
                session,
                turn: _,
                text,
            } => {
                if self.is_active(&session) {
                    self.streaming
                        .get_or_insert_with(String::new)
                        .push_str(&text);
                    self.sync_scroller(cx);
                }
            }
            CoreEvent::ToolCallBegin {
                session,
                name,
                arguments,
                risk,
                ..
            } => {
                if !self.is_active(&session) {
                    // 是我的子智能体吗？是的话把动作回流到主对话，
                    // 用户不用点进去也知道后台在干什么。
                    let owner = self
                        .team
                        .iter()
                        .find(|a| {
                            mirrors_into_active(&a.session, &a.parent_session, &self.active_session)
                        })
                        .map(|a| a.id.clone())
                        // 兜底：TeamUpdated 走的是 try_send，主对话流式输出
                        // 时通道可能被 token 挤满，团队事件就丢了。查一次库
                        // 比让子智能体的动作凭空消失强。
                        .or_else(|| {
                            self.store
                                .list_sub_agents()
                                .ok()?
                                .into_iter()
                                .find(|r| {
                                    mirrors_into_active(
                                        &r.session_id,
                                        &r.parent_session,
                                        &self.active_session,
                                    )
                                })
                                .map(|r| r.id)
                        });
                    if let Some(agent) = owner {
                        self.messages.push(MsgItem {
                            kind: MsgKind::SubAgentStep {
                                agent,
                                name: name.clone(),
                                args: compact_args(&arguments),
                            },
                            text: String::new(),
                        });
                        self.sync_scroller(cx);
                    }
                    // 其它会话的工具调用不上台面，但它确实在跑
                    self.status = format!("其它会话执行 {name}");
                } else {
                    self.flush_streaming(cx);
                    self.running_tool = Some(name.clone());
                    self.status = format!("执行 {name}");
                    push_tool_step(
                        &mut self.messages,
                        ToolStep {
                            name: name.clone(),
                            args: compact_args(&arguments),
                            risk: risk.label().to_string(),
                            result: None,
                            preview: preview_for(&name, &arguments),
                            image_src: image_src_for(&name, &arguments),
                        },
                    );
                    // 图片工具：调用一开始就去读/下载，用户不用等结果回来才看见
                    if let Some(src) = image_src_for(&name, &arguments) {
                        self.ensure_image(&src, cx);
                    }
                    self.sync_scroller(cx);
                }
            }
            CoreEvent::ToolCallEnd {
                session,
                ok,
                brief,
                image,
                ..
            } => {
                if !self.is_active(&session) {
                    return;
                }
                self.running_tool = None;
                self.status = "Ready".into();
                // 并进前面那条调用，而不是再追加一张卡
                if !merge_tool_result(&mut self.messages, ok, brief.clone(), image.clone()) {
                    push_tool_step(
                        &mut self.messages,
                        ToolStep {
                            name: String::new(),
                            args: String::new(),
                            risk: String::new(),
                            result: Some(ToolOutcome { ok, output: brief }),
                            preview: None,
                            image_src: image.clone(),
                        },
                    );
                }
                // 工具产出的图（截图、图表）在结果回来时才知道路径，
                // 调用那一刻只能对 show_image 这类预知参数的工具提前加载
                if let Some(src) = image {
                    self.ensure_image(&src, cx);
                }
                self.sync_scroller(cx);
            }
            CoreEvent::ApprovalRequired { session, req } => {
                // 先通知手机：电脑前的人可能不在，而这是唯一的出口
                self.notify_im_approval(&session, &req);
                let key = session.to_string();
                // 同一时刻只摆一个授权给用户看，其余排队。
                // 之前是直接覆盖：三个子智能体同时要授权时，前面两个
                // 会被静默挤掉，等它们超时失败，用户还不知道发生过。
                if self.approval.is_none() && key == self.active_session {
                    self.flush_streaming(cx);
                    self.status = "等待确认".into();
                    self.approval = Some(req);
                } else {
                    self.pending_approvals.push((key, req));
                    let n = self.pending_approvals.len();
                    self.status = if self.approval.is_some() {
                        format!("等待确认（还有 {n} 个排队）")
                    } else {
                        "其它会话有待确认的请求".into()
                    };
                }
            }
            CoreEvent::ContextCompacted {
                session,
                before_tokens,
                after_tokens,
                strategy,
                ..
            } => {
                if !self.is_active(&session) {
                    return;
                }
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: format!(
                        "上下文已压缩（{strategy}）：{before_tokens} → {after_tokens} tokens"
                    ),
                });
            }
            CoreEvent::TurnEnded {
                session,
                reason,
                usage,
                steps,
                elapsed_ms,
                turn: _,
            } => {
                self.running_sessions.remove(session.as_str());
                // IM 发起的会话几乎总是"后台"的：用户正在电脑前看别的
                // 东西，话是从手机上说的。结果得回给手机
                if self.is_im_session(&session) {
                    self.reply_to_im(&session);
                }
                if !self.is_active(&session) {
                    // 后台会话跑完只是刷新待办，不动当前视图 ——
                    // 但用户可能已经切走了，得让他知道那边好了
                    self.tasks = load_tasks(&self.store);
                    self.announce_finished(&session, &reason, cx);
                    return;
                }
                self.flush_streaming(cx);
                // 取消/失败路径不会有 flush 收尾，这里兜住，避免输入框锁死
                self.streaming = None;
                self.running = false;
                self.cancelling = false;
                self.running_tool = None;
                self.usage.add(usage);
                self.status = "Ready".into();
                // 一轮跑完，工作台的待办列表得跟着变 —— 否则用户
                // 不切换视图就永远看到旧的"执行中"。
                self.tasks = load_tasks(&self.store);
                // 结束一定要说清楚。以前只在非 Completed 时提示，且打的是
                // `{reason:?}` 调试串 —— 用户既看不懂"MaxSteps"，
                // 也不知道完成了没有（复杂任务跑几小时，没有落款就只能猜）。
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: end_reason_text(&reason, steps, elapsed_ms),
                });
                // 跑的时候用户又发的话，现在接着说。
                //
                // 必须排在结束语**之后**：信息流读下来是
                // 「回答 → 这轮完了 → 你的下一句」，把用户的话挤到结束语前面，
                // 看起来就像上一轮还没结束就收到了新的。
                if let Some(next) = self.queued.pop_front() {
                    // steering 的条目早就画过气泡了（插话当场就该看见），
                    // 补发时只发请求，不再画一遍
                    if !next.steered {
                        self.messages.push(MsgItem {
                            kind: MsgKind::User { images: next.shown },
                            text: next.text.clone(),
                        });
                    }
                    self.streaming = Some(String::new());
                    self.running = true;
                    self.status = "思考中…".into();
                    self.dispatch_prompt(next.text, next.images, cx);
                }
                // 必须同步条目数：对话流是 `MessageScroller`，它的条目数在
                // 初始化时就定了，`messages.push` 不会让它知道多了一条。
                // 少了这一行，结束提示会**永远渲染不出来** —— 这正是
                // "从来没告诉我任务完成了"的根因。
                self.sync_scroller(cx);
            }
            CoreEvent::SteerApplied { session, texts } => {
                if !self.is_active(&session) {
                    return;
                }
                // 已经并进上下文了 —— 从待办里划掉，别让 `TurnEnded`
                // 再把它当 follow-up 发一遍
                for t in texts {
                    if let Some(pos) = self.queued.iter().position(|q| q.steered && q.text == t) {
                        self.queued.remove(pos);
                    }
                }
                cx.notify();
            }
            CoreEvent::Warning { message } => {
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: message,
                });
            }
            CoreEvent::AutomationPlanned { args } => {
                self.auto_parsing = false;
                match args {
                    Ok(value) => match zex_app::planner::parse_args(&value) {
                        Ok(plan) => self.apply_plan(plan, window, cx),
                        Err(e) => self.status = format!("解析结果不完整：{e}"),
                    },
                    Err(e) => self.status = format!("解析失败：{e}"),
                }
                cx.notify();
            }
            CoreEvent::SessionTitled { session, title } => {
                // 侧栏和当前标题一起更新：这个事件既可能来自自动起名，
                // 也可能来自用户手动重命名
                if let Some(item) = self.sessions.iter_mut().find(|s| s.id == session) {
                    item.title = title.clone();
                }
                self.status = "Ready".into();
            }
            CoreEvent::SessionSwitched {
                session,
                history,
                sessions,
            } => {
                // 走之前先把没发出去的内容扣下来，挂在**旧会话**名下；
                // 走之后把输入框换成目标会话自己的草稿。输入框是共用实例，
                // 不搬的话它会跟着切到新会话 —— 在 A 打了一半的话出现在
                // B 里，接着发出去就是串台。
                let typed = self.input.read(cx).value().to_string();
                let draft = carry_draft(
                    &mut self.drafts,
                    &self.active_session,
                    &session,
                    &typed,
                );
                self.input
                    .update(cx, |st, cx| st.set_value(draft, window, cx));
                // 整体替换而不是追加：切换会话是"换一个世界"，
                // 旧消息一条都不该留下。
                self.messages = history_to_items(&history);
                self.active_session = session.clone();
                self.sessions = summaries_to_items(&sessions);
                // 模型和模式是会话自己的属性：切过去就该是它原来的样子，
                // 而不是把上一个会话的选择带过来
                if let Some(item) = self.sessions.iter().find(|s| s.id == *session) {
                    self.selected_model = if item.model.is_empty() {
                        None
                    } else if item.model.contains('/') {
                        Some(item.model.clone())
                    } else {
                        // 老数据只存了裸模型名，用默认 provider 补全
                        Some(format!("{}/{}", self.active_provider, item.model))
                    };
                    self.run_mode = item.mode;
                }
                // 每个会话有自己的指令史，切过去要换一份
                self.input_history = load_input_history(&self.store, &session);
                self.history_cursor = None;
                self.history_draft.clear();
                // 这个会话之前在后台等过授权？现在摆出来。
                self.show_next_approval(cx);
                // 切了会话就是要聊，从工作台进对话
                self.mode = ViewMode::Chat;
                self.streaming = None;
                // 切到的是一个正在后台跑的会话？那就得让停止键出现 ——
                // 否则用户看着它在跑，却停不下来
                self.running = self.running_sessions.contains(&session);
                self.cancelling = false;
                self.running_tool = None;
                // 排队里的话是发给上一个会话的，不能带到这儿来发 ——
                // 但也不能装没发生过，说一声
                let dropped = self.queued.len();
                self.queued.clear();
                if dropped > 0 {
                    self.messages.push(MsgItem {
                        kind: MsgKind::System,
                        text: format!("上一个会话还有 {dropped} 条排队消息未发送"),
                    });
                }
                self.status = "Ready".into();
                self.sync_scroller(cx);
            }
            CoreEvent::Fatal { message } => {
                self.flush_streaming(cx);
                // 必须清掉流式标记：submit() 用它判断"是否正在跑"，
                // 不清就会永久锁死输入框，出错后一句话都发不出去
                self.streaming = None;
                self.running = false;
                self.cancelling = false;
                self.running_tool = None;
                // 出错之后自动发下一条只会再撞一次同样的墙
                self.queued.clear();
                self.status = "出错".into();
                self.messages.push(MsgItem {
                    kind: MsgKind::System,
                    text: format!("错误：{message}"),
                });
            }
            CoreEvent::Thinking { session, text, .. } => {
                if !self.is_active(&session) {
                    return;
                }
                // 同一次思考逐 token 追加到末尾那条上；
                // 中间隔着工具调用时另起一条，保留先后顺序
                match self.messages.last_mut() {
                    Some(m) if matches!(m.kind, MsgKind::Thinking) => m.text.push_str(&text),
                    _ => self.messages.push(MsgItem {
                        kind: MsgKind::Thinking,
                        text,
                    }),
                }
                self.status = "思考中…".into();
                self.sync_scroller(cx);
            }
        }
        cx.notify();
    }

    fn flush_streaming(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.streaming.take() {
            if !text.trim().is_empty() {
                self.messages.push(MsgItem {
                    kind: MsgKind::Assistant,
                    text,
                });
            }
        }
        self.sync_scroller(cx);
    }
}

// ─── 渲染辅助 ───

/// 子智能体的动作该不该回流进 `active` 这个会话。
///
/// 两个条件都要满足：
/// - 它的会话不是 `active` 自己（否则那是主对话，本来就该显示）；
/// - 它是由 `active` 派出去的（`parent_session` 对得上）。
///
/// 少了后半条，别的会话派出的子智能体会把自己的执行过程写进
/// 用户正在看的会话里 —— 两条会话的内容串在一起，用户看到的是
/// 「我没让它干这个」。
fn mirrors_into_active(agent_session: &str, agent_parent: &str, active: &str) -> bool {
    agent_session != active && agent_parent == active
}

/// 切换会话时搬运输入框草稿，返回进入新会话后输入框应有的内容。
///
/// 输入框是**同一个实例**（重建 `TextareaState` 会丢焦点、输入法和光标），
/// 所以切换会话时必须自己把内容搬走。不搬的话，在 A 会话说了一半的话会
/// 原样出现在 B 的输入框里 —— 接着发出去就串到另一个会话了。
///
/// 空内容不存草稿：留一条空字符串在表里，等于把"这个会话有过草稿"这件事
/// 记住，可它什么也没有。
fn carry_draft(
    drafts: &mut std::collections::HashMap<String, String>,
    leaving: &str,
    arriving: &str,
    typed: &str,
) -> String {
    if typed.trim().is_empty() {
        drafts.remove(leaving);
    } else {
        drafts.insert(leaving.to_string(), typed.to_string());
    }
    drafts.get(arriving).cloned().unwrap_or_default()
}

/// 把表单里的文本解析成计划。返回 `None` 表示输入不合法。
fn schedule_from_form(
    kind: AutoKind,
    time: &str,
    hours: &str,
) -> Option<zex_store::automations::Schedule> {
    use zex_store::automations::Schedule;
    match kind {
        AutoKind::Daily => {
            let (h, m) = time.trim().split_once(':')?;
            let hour: u8 = h.trim().parse().ok()?;
            let minute: u8 = m.trim().parse().ok()?;
            if hour > 23 || minute > 59 {
                return None;
            }
            Some(Schedule::Daily { hour, minute })
        }
        AutoKind::Hours => {
            let n: u32 = hours.trim().parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            Some(Schedule::EveryHours { hours: n })
        }
    }
}

/// unix 秒 → 「03-10 09:00」。本地时区。
fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}

/// 表单里的小标签。
fn label_text(text: &str) -> AnyElement {
    div()
        .text_xs()
        .text_color(rgb(palette().text_muted))
        .child(text.to_string())
        .into_any_element()
}

/// 侧栏的分区标题（目前只有"最近会话"）。
///
/// 11px / 600 / 灰，不参与 hover：它的作用是分段，不是可点的东西。
fn section_label(text: &str) -> impl IntoElement {
    div()
        .px_3()
        .pt_3()
        .pb_1()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(palette().text_dim))
        .child(text.to_string())
}

/// 一块小标签。
///
/// 主信息流已经不用它了（"谁在说话"改由气泡和位置表达），只有子智能体
/// 面板还在用 —— 那里面同时有主对话和子 agent 的输出，需要一层区分。
fn role_label(text: &str) -> impl IntoElement {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(palette().brand))
        .child(text.to_string())
}

fn pill(label: String, bg: u32, fg: u32) -> impl IntoElement {
    div()
        .px_2()
        .py(px(2.0))
        .rounded_full()
        .bg(rgb(bg))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(fg))
        .child(label)
}

/// 从配置里取"每个应用被授权访问哪些主机"，交给扩展宿主做网络闸门。
fn grants_of(
    config: &zex_app::config::FileConfig,
) -> std::collections::BTreeMap<String, Vec<String>> {
    config.network_grants.clone()
}

/// 剪贴板授权表。
fn clip_grants_of(
    config: &zex_app::config::FileConfig,
) -> std::collections::BTreeMap<String, bool> {
    config.clipboard_grants.clone()
}

/// 两张授权表一起递给宿主。
///
/// 单开一个函数是因为之前踩过：三处 `set_grants` 各写一遍，加第二张表时
/// 漏一处就是"点了允许却还是读不到"。授权只有"全都传过去"这一种正确姿势。
/// 给扩展卡片用的宿主数据源。
///
/// 只读、结构化、不含消息正文：标题和统计足够做卡片，而正文里可能
/// 有用户粘贴的密钥。真正的出口是网络能力，那道闸另有授权。
fn host_data_provider(store: std::sync::Arc<zex_store::Store>) -> zex_extension::HostDataFn {
    std::sync::Arc::new(move |key: &str| match key {
        "tasks" => {
            let list = store
                .list_tasks_by_status(zex_store::tasks::TaskStatus::all_statuses(), 50)
                .ok()?;
            Some(serde_json::json!(
                list.iter()
                    .map(|t| {
                        // 标题为空时退回 prompt 开头：卡片上总得显示点什么
                        let title = if t.title.trim().is_empty() {
                            let p: String = t.prompt.chars().take(40).collect();
                            p
                        } else {
                            t.title.clone()
                        };
                        serde_json::json!({
                            "id": t.id,
                            "title": title,
                            "status": format!("{:?}", t.status),
                            "createdAt": t.created_at,
                            "endedAt": t.ended_at,
                        })
                    })
                    .collect::<Vec<_>>()
            ))
        }
        "sessions" => {
            let list = store.list_visible_sessions(30).ok()?;
            Some(serde_json::json!(
                list.iter()
                    .map(|s| serde_json::json!({
                        "id": s.id.as_str(),
                        "title": s.title,
                        "updatedAt": s.updated_at,
                    }))
                    .collect::<Vec<_>>()
            ))
        }
        "usage" => {
            // 今天零点（本地时区）：按用户感知的"今天"算，不是 UTC
            let start = chrono::Local::now()
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .and_then(|dt| dt.and_local_timezone(chrono::Local).single())
                .map(|dt| dt.timestamp())
                .unwrap_or(0);
            let (messages, tokens) = store.usage_since(start).ok()?;
            Some(serde_json::json!({
                "messages": messages,
                "tokens": tokens,
            }))
        }
        _ => None,
    })
}

fn sync_grants(host: &zex_extension::ExtensionHost, config: &zex_app::config::FileConfig) {
    host.set_grants(grants_of(config));
    host.set_clipboard_grants(clip_grants_of(config));
}

/// 要不要弹剪贴板确认？
///
/// 与网络不同，这里没有"清单长大了要重问"的分支：权限是一个布尔值，
/// 不是一张会增删的名单。问过就记住了，拒绝也算记住。
fn pending_clipboard(config: &zex_app::config::FileConfig, ext: &zex_extension::Extension) -> bool {
    let wants = ext.request.clipboard_read || ext.request.clipboard_write;
    wants && !config.clipboard_grants.contains_key(&ext.id)
}

/// 加载这个应用时要不要弹网络确认？
///
/// 三种情况要问：
/// - 没问过（配置里没这个应用）；
/// - 清单后来**新增**了主机（模型可能自己加了一条）——这时老授权只覆盖
///   旧的那几条，新的一条该由人来定；
/// - 用户已经明确拒绝过（空列表）的**不**再问：问过一次"不要"就是不要。
fn pending_net(
    config: &zex_app::config::FileConfig,
    ext: &zex_extension::Extension,
) -> Option<Vec<String>> {
    let declared = &ext.request.network_hosts;
    if declared.is_empty() {
        return None;
    }
    let Some(granted) = config.network_grants.get(&ext.id) else {
        return Some(declared.clone());
    };
    if granted.is_empty() {
        // 明确拒绝过：别追着问
        return None;
    }
    let covered = declared.iter().all(|want| {
        granted
            .iter()
            .any(|have| have.trim().eq_ignore_ascii_case(want.trim()))
    });
    if covered {
        None
    } else {
        // 清单里出现了没被授权过的主机：重新问一次
        Some(declared.clone())
    }
}

/// 一轮为什么停下来 —— 给用户看的一句话。
///
/// 每种结局都要回答两件事：**做完了没有**、**我该做什么**。
/// 复杂任务可能跑好几个小时，没有一句明确的落款，用户没法判断
/// "是完成了还是又停在那儿了"。
fn end_reason_text(reason: &zex_core::EndReason, steps: u32, elapsed_ms: u64) -> String {
    let took = zex_agent::human_elapsed(std::time::Duration::from_millis(elapsed_ms));
    let scale = format!("共 {steps} 步，用时 {took}");
    match reason {
        zex_core::EndReason::Completed => format!("✓ 任务完成 · {scale}"),
        zex_core::EndReason::Cancelled => format!("■ 已按你的要求停下 · {scale}"),
        zex_core::EndReason::MaxSteps { limit } => format!(
            "⏸ 连续跑了 {limit} 步（已达配置上限）后停下 · {scale}。\
             回复「继续」可以接着做；要彻底不设上限，把配置里的 \
             `max_steps` 设为 0"
        ),
        zex_core::EndReason::BudgetExhausted => {
            format!("⏸ 上下文预算用尽，已停下 · {scale}。建议新开一个会话，或先让它总结当前进度")
        }
        zex_core::EndReason::Failed { message } => {
            format!("✗ 出错了：{message} · {scale}")
        }
    }
}

/// 窗口/任务栏图标。
///
/// 图标是一条折成 Z 的丝带（青蓝紫渐变，透明底），素材在 `assets/icon/`。
/// 这里嵌 256px 的 PNG：任务栏最大也就显示到 128，再大只是白占内存。
///
/// 16/24/32px 那三档同为新版缩放：任务栏取的就是这几档，两套图标
/// 并存会让窗口和任务栏显示不同的标志。
///
/// 解不出来就返回 `None` —— 少个图标不该让应用起不来。
fn window_icon() -> Option<std::sync::Arc<image::RgbaImage>> {
    const PNG: &[u8] = include_bytes!("../../../../assets/icon/zex-256.png");
    image::load_from_memory(PNG)
        .ok()
        .map(|img| std::sync::Arc::new(img.to_rgba8()))
}

/// 一个应用的图标：`icon.svg` 有就按主题色画出来，没有返回 `None`。
///
/// 为什么是 `Option`：回退方案在两个调用点不一样 —— 侧边栏退成一个小圆点
/// （保持原来的视觉节奏），设置页干脆不占位（那里有名字和路径，图标只是点缀）。
/// 所以"没有图标"这件事交给调用方决定，不在这里编一个通用占位。
///
/// SVG 是**单色**渲染的：resvg 只取 alpha 遮罩，颜色由 `text_color` 决定。
/// 所以图标里写什么 `fill` 都不作数，形状和 `fill-opacity` 才作数。
fn app_icon(icon: Option<&Arc<[u8]>>, size: f32, color: u32) -> Option<AnyElement> {
    let bytes = icon?;
    Some(
        svg()
            .data(bytes)
            .flex_shrink_0()
            .size(px(size))
            .text_color(rgb(color))
            .into_any_element(),
    )
}

/// 往当前组里追加一步调用，没有组就新开一个。
fn push_tool_step(items: &mut Vec<MsgItem>, step: ToolStep) {
    if let Some(MsgItem {
        kind: MsgKind::ToolGroup { steps },
        ..
    }) = items.last_mut()
    {
        steps.push(step);
        return;
    }
    items.push(MsgItem {
        kind: MsgKind::ToolGroup { steps: vec![step] },
        text: String::new(),
    });
}

/// 把一条工具结果回填到组里最后一个尚未配对的步骤。
///
/// 返回 `false` 表示这是一条**孤立结果**（调用记录丢了，比如老数据），
/// 由调用方决定怎么摆。
/// 从步骤里取模型的自述（目前只有 `shell` 会填）。
fn step_about(step: &ToolStep) -> Option<&str> {
    match &step.preview {
        Some(ToolPreview::Command { about: Some(d), .. }) => Some(d.as_str()),
        _ => None,
    }
}

/// 取模型自述的那句话（目前只有 `shell` 有这个字段）。
///
/// 纯显示用。**不要拿它参与任何安全判定** —— 它和 `command` 可能对不上，
/// 而用户信任的是后者。
fn model_says(args: &serde_json::Value) -> Option<String> {
    args.get("description")
        .and_then(|v| v.as_str())
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
}

/// 把参数的"人话"形态画出来。
fn render_preview(p: &ToolPreview, idx: usize, i: usize) -> AnyElement {
    match p {
        ToolPreview::Command { text, about } => div()
            .flex()
            .flex_col()
            .gap_1()
            .child(match about {
                // 有自述就用它当标题：比"在终端执行"多一层信息，
                // 而且用户扫一眼就知道这条命令是为了什么
                Some(d) => div()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child(format!("在终端执行 · {d}"))
                    .into_any_element(),
                None => div()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child("在终端执行")
                    .into_any_element(),
            })
            .child(
                TextView::markdown(
                    ElementId::Name(format!("md-cmd-{idx}-{i}").into()),
                    as_code_block(text, "bash"),
                )
                .text_size(px(12.5))
                .line_height(px(19.0))
                .text_color(rgb(palette().text))
                .style(md_style_flat(1.0)),
            )
            .into_any_element(),

        ToolPreview::Write { lang, body, .. } => TextView::markdown(
            ElementId::Name(format!("md-write-{idx}-{i}").into()),
            as_code_block(body, lang),
        )
        .text_size(px(12.5))
        .line_height(px(19.0))
        .text_color(rgb(palette().text))
        .style(md_style_flat(1.0))
        .into_any_element(),

        ToolPreview::Diff { lines } => {
            let mut col = div()
                .flex()
                .flex_col()
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(palette().border_soft))
                .bg(rgb(palette().bg_tool))
                .px_2()
                .py_1()
                .font_family(MONO)
                .text_size(px(12.0));
            for line in lines {
                let (sign, fg, bg) = match line.kind {
                    DiffKind::Same => ("  ", palette().text_muted, None),
                    DiffKind::Removed => ("- ", palette().danger, Some(palette().danger_soft)),
                    DiffKind::Added => ("+ ", palette().ok, Some(palette().ok_soft)),
                };
                let mut row = div().flex().gap_1().child(
                    div()
                        .flex_none()
                        .text_color(rgb(fg))
                        .child(sign.to_string()),
                );
                // 空行也得占一行高，否则 diff 里少一行会看不出来
                let body = if line.text.is_empty() {
                    " ".to_string()
                } else {
                    line.text.clone()
                };
                row = row.child(div().text_color(rgb(fg)).child(body));
                if let Some(b) = bg {
                    row = row.bg(rgb(b));
                }
                col = col.child(row);
            }
            col.into_any_element()
        }
    }
}

fn merge_tool_result(
    items: &mut [MsgItem],
    ok: bool,
    output: String,
    image: Option<String>,
) -> bool {
    for item in items.iter_mut().rev() {
        if let MsgKind::ToolGroup { steps } = &mut item.kind {
            // 从后往前找第一个没结果的步骤
            for step in steps.iter_mut().rev() {
                if step.result.is_none() {
                    step.result = Some(ToolOutcome { ok, output });
                    // 图挂在产生它的那次调用上，而不是另起一张卡：
                    // 用户看到的应该是"这一步跑完给了一张图"
                    step.image_src = image;
                    return true;
                }
            }
            // 这一组都配完了，继续往前找上一组
            continue;
        }
        // 遇到非工具消息就停：结果不该跨过对话内容去认领调用
        return false;
    }
    false
}

/// 把纯文本包成 markdown 代码块。
///
/// 用四个反引号而不是三个：工具输出里常有 ``` （diff、markdown 文件），
/// 三个反引号会被提前闭合，后面的内容全变成正文。
fn as_code_block(text: &str, lang: &str) -> String {
    // 语言名决定高亮器用哪套规则；空串表示不做高亮
    format!("````{lang}\n{text}\n````")
}

/// 工具卡片里代码块的样式：无边框、和主信息流同色。
///
/// 工具输出不是"代码片段"，套上卡片式的底和边只会让人以为
/// 那是另一层可以点开的东西 —— 它就该是连成一片的正文。
fn md_style_flat(scale: f32) -> TextViewStyle {
    // 白底托在灰卡上，再用一道浅边勾出范围：
    // 纯靠底色差分层在浅色主题下几乎看不出来
    let s = StyleRefinement {
        background: Some(rgb(palette().bg_main).into()),
        border_widths: EdgesRefinement {
            top: Some(AbsoluteLength::from(px(1.))),
            right: Some(AbsoluteLength::from(px(1.))),
            bottom: Some(AbsoluteLength::from(px(1.))),
            left: Some(AbsoluteLength::from(px(1.))),
        },
        border_color: Some(rgb(palette().border_soft).into()),
        ..Default::default()
    };
    md_style(scale).code_block(s)
}

/// 代码块高亮用的主题。
///
/// 必须是**另一个 Arc**：组件库里拿 `Arc::ptr_eq` 和默认主题比对，
/// 相同就认为"调用方没设置"，直接不挂高亮器。所以这里克隆一份
/// 内容相同但地址不同的实例，且只建一次 —— 每帧新建会让代码块
/// 每帧重新解析。
/// 按窗口的系统外观切换配色。
///
/// 系统改了明暗（或者用户手动选了一套）之后，要同时做三件事：
/// 换全局 `Palette`（我们自己的 UI 读它）、换组件库的 `Theme`
/// （`Button` / `Input` 那些读它）、通知所有窗口重绘。
/// 少做一件就会出现"主窗口变深色了，按钮还是白的"。
fn apply_appearance(appearance: gpui::WindowAppearance, cx: &mut gpui::App) {
    let dark = matches!(
        appearance,
        gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
    );
    // 明暗到底是不是跟着系统，由 `theme::apply` 里那一次判断决定
    // （用户可能显式钉死了浅色或深色，这时候系统换了也不该动）
    let chosen = zex_app::theme::apply(dark);
    let dark = chosen.is_dark;
    gpui_kit::component::Theme::change(
        if dark {
            gpui_kit::component::ThemeMode::Dark
        } else {
            gpui_kit::component::ThemeMode::Light
        },
        None,
        cx,
    );
    // 组件库的弹出层（右键菜单、下拉、tooltip）读的是它自己那套主题：
    // 纯白底、深色描边、偏方的角，摆在这套柔和配色旁边像两个产品。
    // `popover` 只在弹出层出现，单独覆盖这几个色就够，
    // 按钮和输入框的观感保持不动。
    //
    // 必须放在 `change` 之后：change 会重新加载整套配色，先改会被盖掉。
    gpui_kit::component::Theme::update(cx, |theme| {
        let p = palette();
        theme.colors.popover = Hsla::from(rgb(p.bg_main));
        theme.colors.popover_foreground = Hsla::from(rgb(p.text));
        theme.colors.border = Hsla::from(rgb(p.border_soft));
        theme.colors.accent = Hsla::from(rgb(p.bg_hover));
        // 菜单自己的圆角是 `radius.min(8px)`，取 8 就能吃到和其他卡片一致的那一档
        theme.radius = px(8.0);
    });
    cx.refresh_windows();
}

fn hl_theme() -> std::sync::Arc<gpui_kit::component::highlighter::HighlightTheme> {
    use gpui_kit::component::highlighter::HighlightTheme;
    // 深浅两套各缓存一份，而不是共用一个 OnceLock：共用的话切到深色主题时
    // 还在用浅色语法配色，浅底深字的颜色画在深底上会糊成一片。
    static LIGHT: std::sync::OnceLock<std::sync::Arc<HighlightTheme>> = std::sync::OnceLock::new();
    static DARK: std::sync::OnceLock<std::sync::Arc<HighlightTheme>> = std::sync::OnceLock::new();
    if palette().is_dark {
        DARK.get_or_init(|| std::sync::Arc::new((*HighlightTheme::default_dark()).clone()))
            .clone()
    } else {
        LIGHT
            .get_or_init(|| std::sync::Arc::new((*HighlightTheme::default_light()).clone()))
            .clone()
    }
}

/// 从工具参数里猜语言，用于高亮结果块。
///
/// 只做后缀映射：猜错比猜对更容易误导（把 shell 输出标成 bash 会让
/// 大段文字被当成注释染色），所以认不出来就不标。
fn lang_from_args(args: &str) -> &'static str {
    const MAP: &[(&str, &str)] = &[
        (".rs", "rust"),
        (".toml", "toml"),
        (".json", "json"),
        (".py", "python"),
        (".js", "javascript"),
        (".ts", "typescript"),
        (".tsx", "tsx"),
        (".go", "go"),
        (".md", "markdown"),
        (".yml", "yaml"),
        (".yaml", "yaml"),
        (".sh", "bash"),
        (".html", "html"),
        (".css", "css"),
    ];
    MAP.iter()
        .find(|(ext, _)| args.contains(ext))
        .map(|(_, lang)| *lang)
        .unwrap_or("")
}

/// 消息里 markdown 的统一样式：标题压层级、代码块不夺目。
fn md_style(scale: f32) -> TextViewStyle {
    let mut st = TextViewStyle::default()
        .heading_font_size(move |level, _base| {
            let size = match level {
                1 => 19.0,
                2 => 17.0,
                3 => 15.5,
                _ => 14.5,
            };
            px(size * scale)
        })
        // 工具输出常整段包在代码块里：去掉默认的重底色，
        // 让它读起来还是"一段输出"，不是"一块代码"
        .code_block(StyleRefinement {
            background: Some(gpui_kit::Hsla::transparent_black().into()),
            ..Default::default()
        });
    // 不设这个的话代码块永远是纯色文本：组件库拿 Arc 指针判断
    // 「调用方有没有换过主题」，指针相同就当没设置
    st.highlight_theme = hl_theme();
    st
}

/// 一条消息的右键菜单。
///
/// 目前的动作只有「复制整条」：跨元素拖选（消息正文 + 工具输出）
/// 在 gpui 里还做不到，先给一个能一次拿走全文的出口。
fn copy_context_menu(
    text: String,
) -> impl Fn(
    gpui_kit::component::menu::PopupMenu,
    &mut Window,
    &mut Context<gpui_kit::component::menu::PopupMenu>,
) -> gpui_kit::component::menu::PopupMenu
+ 'static {
    move |menu, _w, _cx| {
        let t = text.clone();
        menu.item(PopupMenuItem::new("复制").on_click(move |_, _w, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(t.clone()));
        }))
    }
}

/// 图片纹理缓存最多留几张。
///
/// 屏幕高度就那么点，缩略图 120px 高，一屏最多看十来张；留 24 张
/// 够来回滚动时不必反复读盘，又不至于把整个会话的截图扣在内存里。
const IMAGE_CACHE_ENTRIES: usize = 24;

impl ChatView {
    /// 取一张图的纹理，必要时从磁盘读并解码。
    ///
    /// 消息里只存引用，字节在这里按需解码 —— 一个会话贴二十张截图，
    /// 过去是二十份字节常驻（其中多数永远滚不到第二次），现在只有
    /// 真的画出来的那几张在内存里周转。
    fn image_for(&self, img: &MsgImage) -> Option<std::sync::Arc<gpui::Image>> {
        let key = img.key();
        {
            let cache = self.image_cache.borrow();
            if let Some((_, hit)) = cache.iter().rev().find(|(k, _)| *k == key) {
                return Some(hit.clone());
            }
        }
        let bytes = image_bytes(&img.blob_id, Some(self.store.blobs()))?;
        let arc = std::sync::Arc::new(gpui::Image {
            id: key,
            format: image_format_of(&img.media_type),
            bytes,
        });
        let mut cache = self.image_cache.borrow_mut();
        cache.push_back((key, arc.clone()));
        while cache.len() > IMAGE_CACHE_ENTRIES {
            cache.pop_front();
        }
        Some(arc)
    }

    /// 渲染一条消息。
    ///
    /// `scale` 让子智能体面板（420px 窄栏）用略小一号的字，
    /// 否则同样的行宽在窄栏里显得拥挤。
    fn render_message(
        &self,
        m: &MsgItem,
        idx: usize,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match &m.kind {
            MsgKind::User { images } => {
                // 气泡 + 右对齐：把"谁在说话"交给位置表达。
                // 以前靠每行顶上的 USER / ZEX 标签区分，信息流里全是
                // 重复的抬头，读起来像日志而不像对话。
                let mut col = div().flex().flex_col().gap_2();

                // 图片排在文字上方：发图时那句话通常只是配文
                if !images.is_empty() {
                    let mut row = div().flex().flex_wrap().gap_2();
                    for (i, img) in images.iter().enumerate() {
                        // 解不开（文件被删了、旧数据坏了）就跳过这一格：
                        // 一张坏图不该让整条消息渲染不出来
                        let Some(source) = self.image_for(img) else {
                            continue;
                        };
                        row = row.child(
                            // 固定高度、限制最大宽度：原图尺寸各异，
                            // 按原始大小排会让信息流参差不齐
                            gpui::img(gpui::ImageSource::Image(source))
                                .id(ElementId::Name(format!("user-img-{idx}-{i}").into()))
                                .h(px(120.0))
                                .max_w(px(240.0))
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(rgb(palette().border)),
                        );
                    }
                    col = col.child(row);
                }

                // 只贴图不打字时 text 是空的，别留一段空白
                if !m.text.trim().is_empty() {
                    col = col.child(
                        // 用 TextView 而不是裸 div：gpui 里只有 TextView 的文字
                        // 能用鼠标选中，div 里的字符串选不了
                        TextView::markdown(
                            ElementId::Name(format!("md-user-{idx}").into()),
                            m.text.clone(),
                        )
                        .text_size(px(USER_FONT * scale))
                        .line_height(px(MSG_LINE * scale))
                        .text_color(rgb(palette().text))
                        .style(md_style(scale)),
                    );
                }
                div()
                    .w_full()
                    .flex()
                    .justify_end()
                    // 一条提问和上一轮的回复之间多留一点：一段对话
                    // 以用户发话为界，间距要把这个界画出来。
                    // 行内默认只有 6px（见 render 里的 with_row_style）
                    .pt(px(18.0))
                    .child(
                        div()
                            .max_w(px(560.0))
                            // 两侧全圆、右下角收一点：做出"从用户那边发出来"
                            // 的方向感，又不至于像个方框
                            .rounded(px(18.0))
                            .rounded_br(px(6.0))
                            // 中性灰底，不用品牌色：一句用户提问不值得占用
                            // 全站最重的那个颜色。品牌蓝留给发送按钮和
                            // 侧栏选中条，那里才需要"看这里"
                            .bg(rgb(palette().bg_tool))
                            .px_4()
                            .py_3()
                            .child(col.context_menu(copy_context_menu(m.text.clone()))),
                    )
                    .into_any_element()
            }

            MsgKind::Assistant => {
                // 只有工具调用、没有说话内容的轮次会留下空 assistant 消息，
                // 渲染出来就是个光秃秃的 "ZEX" 标签，白占一行
                if m.text.trim().is_empty() {
                    return div().into_any_element();
                }
                let text = m.text.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    // 模型回复是 markdown：代码块、列表、粗体都要按语义渲染，
                    // 而不是把 ** 和 - 原样吐给用户
                    .child(
                        TextView::markdown(
                            ElementId::Name(format!("md-ai-{idx}").into()),
                            m.text.clone(),
                        )
                        .text_size(px(MSG_FONT * scale))
                        .line_height(px(MSG_LINE * scale))
                        // 标题默认按 14px 基准放大，h2 能到 24px——
                        // 在消息流里比正文抢眼太多。压到这个比例后，
                        // 层级还在，但不再喧宾夺主。
                        .style(md_style(scale))
                        .into_any_element(),
                    )
                    .context_menu(copy_context_menu(m.text.clone()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            // 靠右收尾：文字按钮占一整块太抢眼，
                            // 一个图标悬在段落末尾就够
                            .justify_end()
                            .child(
                                Button::new(ElementId::Name(format!("copy-{idx}").into()))
                                    .ghost()
                                    .compact()
                                    .icon(IconName::Copy)
                                    .tooltip("复制原文")
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                        // 复制原文而非渲染结果：贴到别处还能保留 markdown
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            text.clone(),
                                        ));
                                        this.status = "已复制".into();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element()
            }

            MsgKind::ToolGroup { steps } => {
                // 默认整组收起，只占一行：一轮里连着七八次调用时，
                // 一条一卡会把真正要读的回复顶出屏幕
                // key 带会话前缀：否则切到另一个会话时，
                // 同一行号上的工具组会继承这边的展开状态
                let key = format!("{}/{}", self.active_session, m.key(idx));
                // 默认展开：工具调用是"它到底做了什么"的证据，
                // 收着等于让用户逐条点开
                let expanded = !self.collapsed_tools.contains(&key);
                let step_prefix = key.clone();

                let total = steps.len();
                let done = steps.iter().filter(|s| s.result.is_some()).count();
                let failed = steps
                    .iter()
                    .filter(|s| matches!(&s.result, Some(r) if !r.ok))
                    .count();

                let (dot_bg, dot_fg) = if failed > 0 {
                    (palette().danger_soft, palette().danger)
                } else if done == total {
                    (palette().ok_soft, palette().ok)
                } else {
                    (palette().brand_soft, palette().brand)
                };

                let head = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(palette().bg_hover)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            let key = key.clone();
                            if !this.collapsed_tools.remove(&key) {
                                this.collapsed_tools.insert(key);
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        div().text_color(rgb(palette().text_dim)).child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .text_size(px(12.0)),
                        ),
                    )
                    .child(
                        Icon::default()
                            .path("icons/wrench.svg")
                            .text_size(px(13.0))
                            .text_color(rgb(palette().text_muted)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(palette().text))
                            .child(if total == 1 {
                                "1 个工具调用".to_string()
                            } else {
                                format!("{total} 个工具调用")
                            }),
                    )
                    .child(
                        div()
                            .text_xs()
                            // 失败要当场看得见：圆点够小，光靠颜色不够醒目；
                            // 而且在"进行中"的时候失败就已经发生了，
                            // 等整组跑完再标红，用户已经错过时机
                            .text_color(if failed > 0 {
                                rgb(palette().danger)
                            } else {
                                rgb(palette().text_muted)
                            })
                            .child(if done < total {
                                format!("进行中 {done}/{total}")
                            } else if failed > 0 {
                                format!("{failed} 个失败")
                            } else {
                                "全部完成".to_string()
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .size(px(16.0))
                            .rounded_full()
                            .bg(rgb(dot_bg))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if done < total {
                                div()
                                    .size(px(6.0))
                                    .rounded_full()
                                    .bg(rgb(dot_fg))
                                    .into_any_element()
                            } else {
                                Icon::new(if failed > 0 {
                                    IconName::Close
                                } else {
                                    IconName::Check
                                })
                                .text_size(px(10.0))
                                .text_color(rgb(dot_fg))
                                .into_any_element()
                            }),
                    );

                let mut card = div()
                    .flex()
                    .flex_col()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    // 底色要比主背景深一档：之前用 `bg_result`（近白）配
                    // 极淡边框，卡片在白底上根本"浮"不起来，看起来像
                    // 正文里一段普通的缩进
                    .bg(rgb(palette().bg_tool))
                    .overflow_hidden()
                    .child(head);

                if expanded {
                    // 组内每一步仍是独立小卡片，各自折叠 ——
                    // 一个组里常有七八次调用，全铺开等于没分组
                    // 组内每一步之间也收紧：展开一组七八条时，
                    // 每条各留一份大空隙，一屏就装不下三步
                    let mut body = div().flex().flex_col().gap_1().px_2().pb_2();
                    for (i, step) in steps.iter().enumerate() {
                        let step_key = format!("{step_prefix}-step-{i}");
                        // 组是展开的，但每一步仍收着：一组常有七八条调用，
                        // 每条都摊开（命令 + 输出）会立刻把对话顶出屏幕。
                        // 组展开解决"看不见有哪几步"，这一步解决"看不见细节"
                        let step_open = self.expanded_tools.contains(&step_key);

                        let (s_dot_bg, s_dot_fg) = match &step.result {
                            None => (palette().brand_soft, palette().brand),
                            Some(r) if r.ok => (palette().ok_soft, palette().ok),
                            Some(_) => (palette().danger_soft, palette().danger),
                        };

                        let mut head = div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener({
                                    let step_key = step_key.clone();
                                    move |this, _: &MouseDownEvent, _w, cx| {
                                        let k = step_key.clone();
                                        if !this.expanded_tools.remove(&k) {
                                            this.expanded_tools.insert(k);
                                        }
                                        cx.notify();
                                    }
                                }),
                            )
                            .child(
                                div().text_color(rgb(palette().text_dim)).child(
                                    Icon::new(if step_open {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .text_size(px(12.0)),
                                ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(palette().text))
                                    .child(if step.name.is_empty() {
                                        "工具".to_string()
                                    } else {
                                        tool_display_name(&step.name).to_string()
                                    }),
                            );

                        if !step.risk.is_empty() {
                            let (bg, fg) = match step.risk.as_str() {
                                "高危" => (palette().danger_soft, palette().danger),
                                "有影响" => (palette().brand_soft, palette().brand),
                                _ => (palette().bg_hover, palette().text_muted),
                            };
                            head = head.child(pill(step.risk.clone(), bg, fg));
                        }

                        // 参数里带 path 的（读写文件的工具）给一个可点的文件名：
                        // 点开就在右侧面板里预览，不用去终端翻
                        if let Some(full) = path_from_args(&step.args) {
                            let short =
                                full.rsplit('/').next().unwrap_or(full.as_str()).to_string();
                            head = head.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(rgb(palette().text_muted))
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(rgb(palette().brand)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                            // 别让点击冒到分组头上把整组展开/收起
                                            cx.stop_propagation();
                                            this.open_file_tab(&full, cx);
                                        }),
                                    )
                                    .child(short),
                            );
                        }

                        // 模型自述这一条调用要做什么。
                        //
                        // 摊在标题行上而不是只藏在展开区：一张卡片摊开之前
                        // 就该能看懂"这一步在干什么"，否则用户还得逐个点开。
                        // 占满剩余宽度、单行截断，挤不下就省略。
                        if let Some(about) = step_about(step) {
                            head = head.child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(palette().text_muted))
                                    .child(about.to_string()),
                            );
                        }

                        head = head.child(
                            div()
                                .size(px(16.0))
                                .flex_none()
                                .rounded_full()
                                .bg(rgb(s_dot_bg))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(match &step.result {
                                    None => div()
                                        .size(px(6.0))
                                        .rounded_full()
                                        .bg(rgb(s_dot_fg))
                                        .into_any_element(),
                                    Some(r) => Icon::new(if r.ok {
                                        IconName::Check
                                    } else {
                                        IconName::Close
                                    })
                                    .text_size(px(10.0))
                                    .text_color(rgb(s_dot_fg))
                                    .into_any_element(),
                                }),
                        );

                        // 有自述时它已经吃掉了剩余宽度，把状态点推到最右；
                        // 没有自述才需要空占位撑一下
                        if step_about(step).is_none() {
                            head = head.child(div().flex_1());
                        }

                        let mut step_card = div()
                            .flex()
                            .flex_col()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(palette().border_soft))
                            .bg(rgb(palette().bg_main))
                            .overflow_hidden()
                            .child(head);

                        if step_open {
                            let mut sb = div().flex().flex_col().gap_1().px_2().pb_2();
                            if let Some(preview) = &step.preview {
                                sb = sb.child(render_preview(preview, idx, i));
                            } else if !step.args.trim().is_empty() {
                                // 参数本来就短的（读文件、搜内容）保持原样：
                                // 它们真正的信息在结果里，参数只是个坐标
                                sb = sb.child(
                                    TextView::markdown(
                                        ElementId::Name(format!("md-call-{idx}-{i}").into()),
                                        as_code_block(&step.args, "json"),
                                    )
                                    .text_size(px(12.5))
                                    .line_height(px(19.0))
                                    .text_color(rgb(palette().text))
                                    .style(md_style_flat(1.0)),
                                );
                            }
                            if let Some(r) = &step.result {
                                if !r.output.trim().is_empty() {
                                    sb = sb.child(
                                        TextView::markdown(
                                            ElementId::Name(format!("md-out-{idx}-{i}").into()),
                                            as_code_block(
                                                &truncate_for_display(&r.output, 2000),
                                                lang_from_args(&step.args),
                                            ),
                                        )
                                        .text_size(px(12.5))
                                        .line_height(px(19.0))
                                        .text_color(rgb(palette().text_muted))
                                        .style(md_style_flat(1.0)),
                                    );
                                }
                            }
                            step_card = step_card.child(sb);
                        }

                        // 图片挂在卡片底部、折叠状态之外：
                        // 一张图就是这一步的结果，收起来等于没展示
                        if let Some(src) = &step.image_src {
                            step_card = step_card.child(self.render_inline_image(src, idx, i, cx));
                        }

                        body = body.child(step_card.context_menu(copy_context_menu(format!(
                                "{}({}) → {}",
                                step.name,
                                step.args,
                                step.result
                                    .as_ref()
                                    .map(|r| r.output.as_str())
                                    .unwrap_or("（未完成）")
                            ))));
                    }
                    card = card.child(body);
                }

                let copy_text = steps
                    .iter()
                    .map(|s| {
                        format!(
                            "{}({}) → {}",
                            s.name,
                            s.args,
                            s.result
                                .as_ref()
                                .map(|r| r.output.as_str())
                                .unwrap_or("（未完成）")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                card.context_menu(copy_context_menu(copy_text))
                    .into_any_element()
            }

            MsgKind::SubAgentStep { agent, name, args } => {
                // 缩进 + 竖线：视觉上明确属于「后台那几个」，不抢主线注意力
                div()
                    .ml_10()
                    .pl_3()
                    .border_l_2()
                    .border_color(rgb(palette().border))
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(palette().text_muted))
                            .child(format!("⟡ {agent}")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_family(MONO)
                            .text_color(rgb(palette().text_dim))
                            .child(name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .overflow_hidden()
                            .child(args.clone()),
                    )
                    .into_any_element()
            }

            MsgKind::Thinking => {
                // 展开状态和工具卡片共用一套 key（会话+行号），
                // 否则切到别的会话会继承这边的开合状态
                let key = format!("{}/thinking-{idx}", self.active_session);
                let expanded = self.expanded_tools.contains(&key);
                let chars = m.text.chars().count();

                let mut card = div()
                    .w_full()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    .bg(rgb(palette().bg_tool))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener({
                                    let key = key.clone();
                                    move |this, _: &MouseDownEvent, _w, cx| {
                                        let k = key.clone();
                                        if !this.expanded_tools.remove(&k) {
                                            this.expanded_tools.insert(k);
                                        }
                                        cx.notify();
                                    }
                                }),
                            )
                            .child(
                                div().text_color(rgb(palette().text_dim)).child(
                                    Icon::new(if expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .text_size(px(12.0)),
                                ),
                            )
                            .child(
                                Icon::new(IconName::Brain)
                                    .text_size(px(12.0))
                                    .text_color(rgb(palette().text_dim)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_muted))
                                    .child("思考过程"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .child(format!("· {chars} 字")),
                            )
                            .child(div().flex_1()),
                    );

                if expanded {
                    card = card.child(
                        div().px_3().pb_3().child(
                            TextView::markdown(
                                ElementId::Name(format!("md-think-{idx}").into()),
                                m.text.clone(),
                            )
                            .text_size(px(12.5))
                            .line_height(px(19.0))
                            .text_color(rgb(palette().text_muted))
                            .style(md_style_flat(1.0)),
                        ),
                    );
                }

                card.into_any_element()
            }

            MsgKind::System => {
                // 系统消息有两种长度：一行能说完的（"✓ 任务完成 · 共 3 步"）
                // 和说不完的（出错的那一大段原因）。后者塞进胶囊里会被排成
                // 一整行、然后两头各裁掉一截 —— 正好把"出错了"和后面的
                // 处理建议裁没，只剩中间一段谁也看不懂的原文。
                if zex_app::system_banner_is_long(&m.text) {
                    let danger = m.text.starts_with('✗');
                    let muted = if danger {
                        palette().danger
                    } else {
                        palette().text_muted
                    };
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .px_3()
                                .py_2()
                                .rounded_lg()
                                .border_1()
                                .border_color(rgb(if danger {
                                    palette().danger_soft
                                } else {
                                    palette().border_soft
                                }))
                                .bg(rgb(if danger {
                                    palette().danger_soft
                                } else {
                                    palette().bg_tool
                                }))
                                .child(
                                    // 用 markdown 而不是裸文本：系统消息里
                                    // 常带反引号和路径，顺手渲染成码字更好读
                                    TextView::markdown(
                                        ElementId::Name(format!("md-sys-{idx}").into()),
                                        m.text.clone(),
                                    )
                                    .text_size(px(12.0))
                                    .line_height(px(18.0))
                                    .text_color(rgb(muted))
                                    .style(md_style_flat(scale)),
                                ),
                        )
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px_3()
                                .py_1()
                                .rounded_full()
                                .bg(rgb(palette().bg_tool))
                                .text_xs()
                                .text_color(rgb(palette().text_dim))
                                .child(m.text.clone()),
                        )
                        .into_any_element()
                }
            }
        }
    }

    /// 工作台：离开期间发生了什么。
    /// 自动任务页：列表 + 新建。
    fn render_automations(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.automations.iter().filter(|a| a.enabled).count();
        let next = self
            .automations
            .iter()
            .filter(|a| a.enabled)
            .map(|a| a.next_run_at)
            .min();

        let mut col = div().flex().flex_col().gap_3().w_full().p_4().child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(21.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette().text))
                                .child("定时任务"),
                        )
                        .child(div().text_sm().text_color(rgb(palette().text_muted)).child(
                            if self.automations.is_empty() {
                                "让它在你不在的时候自己干活。".to_string()
                            } else {
                                let mut hint = format!("{enabled} 个启用");
                                if let Some(ts) = next {
                                    hint.push_str(&format!(" · 下次运行 {}", fmt_ts(ts)));
                                }
                                hint
                            },
                        )),
                )
                .child(div().flex_1())
                .child(
                    Button::new("automation-new")
                        .primary()
                        .label("＋ 新建")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.begin_automation_draft(window, cx);
                        })),
                ),
        );

        // 列表
        if self.automations.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_5()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    .bg(rgb(palette().bg_tool))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(palette().text_muted))
                            .child("还没有定时任务。"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("建一个之后，到点它自己会跑，你回来在「工作台」就能看到结果。"),
                    ),
            );
        } else {
            for a in self.automations.clone() {
                col = col.child(self.render_automation_card(a, cx));
            }
        }

        // 左：任务列表。宽度固定——任务名很短，给它一大片空地没有意义，
        // 而右侧的消息流需要尽可能宽。
        let left = div()
            .id("automations-scroll")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(360.0))
            .h_full()
            .overflow_y_scroll()
            .border_r_1()
            .border_color(rgb(palette().border_soft))
            .child(col);

        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .child(left)
            .child(self.render_automation_stream(cx))
            .into_any_element()
    }

    /// 工具卡片里的图片：加载中 / 失败 / 加载好三种形态。
    ///
    /// 加载好的图能点开全屏看 —— 缩略图只有 220px 高，
    /// 截图里的字根本看不清，点开是唯一的读取路径。
    fn render_inline_image(
        &self,
        source: &str,
        idx: usize,
        i: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.shown_images.get(source);
        match state {
            Some(ShownImage::Ready(img)) => {
                let src = source.to_string();
                div()
                    .px_2()
                    .pb_2()
                    .child(
                        gpui::img(gpui::ImageSource::Image(img.clone()))
                            .id(ElementId::Name(format!("inline-img-{idx}-{i}").into()))
                            .max_h(px(220.0))
                            .max_w(px(360.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(palette().border))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.image_viewer = Some(ImageViewer::new(src.clone()));
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .px_3()
                            .pb_2()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("点击查看大图"),
                    )
                    .into_any_element()
            }
            Some(ShownImage::Failed(e)) => div()
                .px_3()
                .pb_2()
                .text_xs()
                .text_color(rgb(palette().danger))
                .child(format!("图片加载失败：{e}"))
                .into_any_element(),
            // 加载中或还没排到：都是"等一下就有"，不必区分
            Some(ShownImage::Loading) | None => div()
                .px_3()
                .pb_2()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child("图片加载中…")
                .into_any_element(),
        }
    }

    /// 全屏看图弹窗。
    ///
    /// 盖住整个窗口而不是右侧面板：看图就是要大，
    /// 挤在面板里和缩略图没区别。
    fn render_image_viewer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(viewer) = &self.image_viewer else {
            return div().into_any_element();
        };
        let src = viewer.source.clone();
        let zoom = viewer.zoom;

        // 视口尺寸：图片的可视窗口，也是拖动边界的分母。
        let vp = window.viewport_size();
        let view_w = f32::from(vp.width) * ImageViewer::VIEW_W_RATIO;
        let view_h = f32::from(vp.height) * ImageViewer::VIEW_H_RATIO;

        let body = match self.shown_images.get(&src) {
            Some(ShownImage::Ready(img)) => {
                let (w, h) = viewer.img_size();
                // 渲染用钳制后的值：即使 state 里存着一个超界的偏移
                // （比如刚缩小过），也不会把图甩出可视区
                let pan = ImageViewer::clamp_pan(viewer.pan, (w, h), (view_w, view_h));
                gpui::img(gpui::ImageSource::Image(img.clone()))
                    .id(ElementId::Name("viewer-img".into()))
                    .w(px(w))
                    .h(px(h))
                    .object_fit(gpui::ObjectFit::Contain)
                    .rounded(px(4.0))
                    // relative + left/top 只挪视觉位置，不改布局：
                    // 图片仍以视口中心为锚点，拖动就是平移这个偏移
                    .relative()
                    .left(pan.x)
                    .top(pan.y)
                    .into_any_element()
            }
            Some(ShownImage::Failed(e)) => div()
                .text_sm()
                .text_color(rgb(palette().danger))
                .child(format!("图片加载失败：{e}"))
                .into_any_element(),
            _ => div()
                .text_sm()
                .text_color(rgb(palette().text_muted))
                .child("图片加载中…")
                .into_any_element(),
        };

        // 滚轮缩放。
        //
        // 走捕获阶段（见 `WheelCapture`）：消息流的虚拟列表在 bubble 之前
        // 就会处理滚动，普通 on_scroll 收不到。
        let on_scroll: WheelHandler =
            std::rc::Rc::new(cx.listener(|this, e: &ScrollEvent, _w, cx| {
                if this.zoom_by_wheel(e) {
                    cx.notify();
                }
            }));

        // 注意这里**没有** absolute：定位由外层容器负责。
        // absolute 的子元素不撑开父级，被它包住的元素拿到的 bounds 是 0，
        // hitbox 就成了空矩形 —— 监听器永远等不到事件，
        // 滚轮直接穿到下层的信息流上。
        let content = div()
            .size_full()
            // 兜底：万一捕获阶段的监听没接上，冒泡这一层还能让滚轮起效。
            // 正常路径下 capture 已经 stop，这里不会重复触发。
            .on_scroll(cx.listener(|this, e: &ScrollEvent, _w, cx| {
                tracing::warn!(target: "zex::wheel", delta = ?e.delta, "弹窗冒泡到滚轮");
                if this.zoom_by_wheel(e) {
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            // 背景单独一层，**只有点它才关闭**。
            // 以前关闭挂在整层 overlay 上，点工具栏的按钮也会冒泡上来 ——
            // 想放大反而把弹窗关了。
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .bg(rgb(palette().overlay).opacity(0.82))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.image_viewer = None;
                            cx.notify();
                        }),
                    ),
            )
            .child({
                let dragging = viewer.dragging;
                div()
                    // 固定尺寸 + 裁剪：放大后的图只露出中间一块，
                    // 拖到哪块露哪块。用 max_* 的话容器会跟着图一起长，
                    // 超出屏幕的部分直接被窗口切掉，拖也拖不到。
                    .w(px(view_w))
                    .h(px(view_h))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor(if dragging {
                        CursorStyle::ClosedHand
                    } else {
                        CursorStyle::OpenHand
                    })
                    // 图片和工具栏都是背景的兄弟层，但鼠标按下会沿命中栈
                    // 一路派发下去。在这里截住，"看图"和"操作按钮"都不会
                    // 被当成"点了空白"。
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, e: &MouseDownEvent, _w, cx| {
                            if let Some(v) = this.image_viewer.as_mut() {
                                v.dragging = true;
                                v.drag_from = e.position;
                                v.pan_from = v.pan;
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseUpEvent, _w, cx| {
                            if let Some(v) = this.image_viewer.as_mut() {
                                if v.dragging {
                                    v.dragging = false;
                                    cx.notify();
                                }
                            }
                        }),
                    )
                    .child(body)
            })
            .child(
                // 工具栏：缩放比例 + 三档操作 + 关闭
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .rounded_full()
                    .bg(rgb(palette().bg_main).opacity(0.94))
                    .border_1()
                    .border_color(rgb(palette().border))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|_: &mut Self, _: &MouseDownEvent, _w, cx| {
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        Button::new("viewer-zoom-out")
                            .compact()
                            .label("－")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                if let Some(v) = this.image_viewer.as_mut() {
                                    v.zoom = v.zoomed(0.85);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .w(px(56.0))
                            .text_center()
                            .text_xs()
                            .text_color(rgb(palette().text_muted))
                            .child(format!("{:.0}%", zoom * 100.0)),
                    )
                    .child(
                        Button::new("viewer-zoom-in")
                            .compact()
                            .label("＋")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                if let Some(v) = this.image_viewer.as_mut() {
                                    v.zoom = v.zoomed(1.18);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("viewer-reset")
                            .compact()
                            .label("还原")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                if let Some(v) = this.image_viewer.as_mut() {
                                    v.zoom = 1.0;
                                    // 只回缩放不回位置，图还停在刚才拖到的角落，
                                    // 用户会以为"还原"没生效
                                    v.pan = point(px(0.0), px(0.0));
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("viewer-close")
                            .ghost()
                            .compact()
                            .label("关闭")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.image_viewer = None;
                                cx.notify();
                            })),
                    ),
            );

        div()
            .absolute()
            .inset_0()
            .size_full()
            .child(WheelCapture {
                id: ElementId::Name("viewer-wheel-capture".into()),
                child: content,
                handler: on_scroll,
            })
            .into_any_element()
    }

    /// 右栏：选中任务最近一次运行的消息流。
    ///
    /// 自动任务的会话不进侧栏（那边是"我在跟它聊"的地方），
    /// 它们的过程只有这里能看——所以这一栏不是装饰，是唯一的出口。
    /// 新建 / 编辑表单。
    ///
    /// 它放在右栏：输入框、权限清单、计划预览都在这里，
    /// 塞进 340px 的左栏会被挤成一列碎字。
    fn render_automation_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(draft) = &self.automation_draft else {
            return div().into_any_element();
        };
        let kind = self.auto_kind;
        let kind_btn = |k: AutoKind, label: &str, cx: &mut Context<Self>| {
            let mut b = Button::new(ElementId::Name(format!("auto-kind-{label}").into()))
                .compact()
                .label(label);
            b = if kind == k { b.primary() } else { b };
            b.on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                this.auto_kind = k;
                cx.notify();
            }))
        };

        let mut form =
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_5()
                .rounded(px(12.0))
                .border_1()
                .border_color(rgb(palette().border))
                .bg(rgb(palette().bg_tool))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(palette().text))
                        .child(
                            if self
                                .automation_draft
                                .as_ref()
                                .is_some_and(|d| !d.id.is_empty())
                            {
                                "编辑定时任务"
                            } else {
                                "新建定时任务"
                            },
                        ),
                )
                // 自然语言：说一句，下面自动填好。填完仍然可以手动改 ——
                // 模型的理解不一定对，用户要能纠正而不是重来
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(label_text("用一句话说清楚"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&self.auto_nl)))
                                .child({
                                    let mut b =
                                        Button::new("auto-parse").label(if self.auto_parsing {
                                            "解析中…"
                                        } else {
                                            "解析"
                                        });
                                    if !self.auto_parsing {
                                        b = b.primary();
                                    }
                                    b.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.parse_automation_nl(window, cx);
                                    }))
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().text_dim))
                                .child("解析会调用一次模型；解析完下面每一项都还能改。"),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(rgb(palette().border_soft)))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(label_text("名字"))
                        .child(Input::new(&self.auto_name)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(label_text("要它做什么"))
                        .child(Input::new(&self.auto_prompt)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(label_text("什么时候"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(kind_btn(AutoKind::Daily, "每天", cx))
                                .child(kind_btn(AutoKind::Hours, "每隔几小时", cx))
                                .child(if kind == AutoKind::Daily {
                                    div()
                                        .w(px(110.0))
                                        .child(Input::new(&self.auto_time))
                                        .into_any_element()
                                } else {
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div().w(px(70.0)).child(Input::new(&self.auto_hours)),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(rgb(palette().text_muted))
                                                .child("小时（整点）"),
                                        )
                                        .into_any_element()
                                }),
                        )
                        .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                            match kind {
                                AutoKind::Daily => "24 小时制，例如 09:00".to_string(),
                                AutoKind::Hours => {
                                    "按整点对齐：填 2 就是 0、2、4…22 点".to_string()
                                }
                            },
                        )),
                )
                .child(self.render_scope_picker(cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1())
                        .child(Button::new("automation-cancel").label("取消").on_click(
                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.automation_draft = None;
                                cx.notify();
                            }),
                        ))
                        .child(
                            Button::new("automation-save")
                                .primary()
                                .label("保存")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.save_automation(window, cx);
                                })),
                        ),
                );

        // 计划预览：让用户在保存前就看到"下一次什么时候跑"
        if let Some(s) = schedule_from_form(
            kind,
            self.auto_time.read(cx).value().as_ref(),
            self.auto_hours.read(cx).value().as_ref(),
        ) {
            if let Some(next) = s.next_fire(chrono::Local::now()) {
                form = form.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().brand))
                        .child(format!(
                            "{} · 下一次 {}",
                            s.describe(),
                            next.format("%m-%d %H:%M")
                        )),
                );
            }
        }

        let _ = draft;
        form.into_any_element()
    }

    fn render_automation_stream(&self, cx: &mut Context<Self>) -> AnyElement {
        // 表单盖住右栏：正在填的时候，右边的"看记录"是次要的
        if self.automation_draft.is_some() {
            return div()
                .id("automation-form-scroll")
                .flex_1()
                .min_h(px(0.0))
                .min_w(px(0.0))
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .max_w(px(720.0))
                        .p_6()
                        .child(self.render_automation_form(cx)),
                )
                .into_any_element();
        }

        let mut body = div().flex().flex_col().gap_4().w_full().p_6();

        let Some(id) = self.automation_selected.clone() else {
            return div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .px_8()
                .child(div().text_sm().text_color(rgb(palette().text_muted)).child(
                    if self.automations.is_empty() {
                        "建一个任务，它到点自己会跑。"
                    } else {
                        "左边选一个任务，看它每次跑的时候说了什么。"
                    },
                ))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child("运行过程的会话不会混进左边的会话列表。"),
                )
                .into_any_element();
        };

        let task = self.automations.iter().find(|a| a.id == id).cloned();
        let Some(task) = task else {
            return div().flex_1().into_any_element();
        };

        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_size(px(16.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette().text))
                                .child(task.name.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().text_dim))
                                .child(task.schedule.describe()),
                        ),
                )
                .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                    match (&task.last_status, task.last_run_at) {
                        (Some(st), Some(ts)) => format!("上次运行 {} · {st}", fmt_ts(ts)),
                        (Some(st), None) => st.clone(),
                        _ => "还没跑过".to_string(),
                    },
                )),
        );

        if self.automation_msgs.is_empty() {
            body = body.child(
                div()
                    .p_4()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    .bg(rgb(palette().bg_tool))
                    .text_sm()
                    .text_color(rgb(palette().text_muted))
                    .child(if task.session_id.is_some() {
                        "这次运行没有留下消息。"
                    } else {
                        "这个任务还没跑过。到点之后，它做了什么会出现在这里。"
                    }),
            );
        } else {
            // 索引错开主对话和子智能体卡片：折叠状态按索引当 key，
            // 撞上了就会出现"点开这个，那个也开了"。
            for (i, m) in self.automation_msgs.iter().enumerate() {
                body = body.child(self.render_message(m, i + 20_000, 1.0, cx));
            }
        }

        div()
            .id("automation-stream")
            .flex_1()
            .min_h(px(0.0))
            .min_w(px(0.0))
            .overflow_y_scroll()
            .child(body)
            .into_any_element()
    }

    /// 一张自动任务卡片。
    fn render_automation_card(
        &self,
        a: zex_store::automations::Automation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = a.id.clone();
        let id_for_toggle = id.clone();
        let id_for_edit = id.clone();
        let id_for_run = id.clone();
        let id_for_delete = id.clone();
        let enabled = a.enabled;

        let status = match a.last_status.as_deref() {
            Some("ok") => ("上次成功", palette().ok),
            Some("failed") => ("上次失败", palette().danger),
            Some("skipped") => ("上次跳过（还在跑）", palette().text_dim),
            Some("dispatched") => ("已派发", palette().brand),
            _ => ("还没跑过", palette().text_dim),
        };
        // 选中的那张用品牌色描边：右侧是它，得能一眼对上是哪张。
        let selected = self.automation_selected.as_deref() == Some(a.id.as_str());
        let id_for_view = id.clone();

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .rounded(px(12.0))
            .border_1()
            .border_color(rgb(if selected {
                palette().brand
            } else {
                palette().border_soft
            }))
            .bg(rgb(palette().bg_tool))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(180.0))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if enabled {
                                        palette().text
                                    } else {
                                        palette().text_muted
                                    }))
                                    .child(a.name.clone()),
                            )
                            .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                                format!(
                                    "{} · 下次 {}",
                                    a.schedule.describe(),
                                    fmt_ts(a.next_run_at)
                                ),
                            )),
                    )
                    .child(div().text_xs().text_color(rgb(status.1)).child(status.0))
                    .child(
                        Button::new(ElementId::Name(format!("auto-view-{id}").into()))
                            .compact()
                            .label("记录")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.select_automation(id_for_view.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("auto-run-{id}").into()))
                            .compact()
                            .label("立即运行")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                let Some(a) = this
                                    .automations
                                    .iter()
                                    .find(|a| a.id == id_for_run)
                                    .cloned()
                                else {
                                    return;
                                };
                                this.run_automation_now(a, cx);
                            })),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("auto-edit-{id}").into()))
                            .compact()
                            .label("编辑")
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                let Some(a) = this
                                    .automations
                                    .iter()
                                    .find(|a| a.id == id_for_edit)
                                    .cloned()
                                else {
                                    return;
                                };
                                this.edit_automation(a, window, cx);
                            })),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("auto-toggle-{id}").into()))
                            .compact()
                            .label(if enabled { "停用" } else { "启用" })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                let next = !this
                                    .automations
                                    .iter()
                                    .find(|a| a.id == id_for_toggle)
                                    .map(|a| a.enabled)
                                    .unwrap_or(false);
                                let _ = this.store.set_automation_enabled(&id_for_toggle, next);
                                this.reload_automations(cx);
                            })),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("auto-del-{id}").into()))
                            .ghost()
                            .compact()
                            .label("删除")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                let _ = this.store.delete_automation(&id_for_delete);
                                this.reload_automations(cx);
                                this.status = "已删除定时任务".into();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .truncate()
                    .child(a.prompt.clone()),
            )
            .into_any_element()
    }

    /// 权限勾选区。
    ///
    /// **默认一项都不勾**，并且明说"不勾 = 只能看"。用户在没想清楚时
    /// 会保持默认，这个默认必须是安全的那一侧。
    ///
    /// 勾选项只来自模型的建议 —— 让用户在这里手写路径需要另一个输入框，
    /// 而"照着建议打勾"已经能覆盖绝大多数场景。
    fn render_scope_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let suggested = self.auto_suggested.clone();
        let picked = self.auto_scope.clone();

        /// 勾一下要改哪一项。
        ///
        /// 用枚举而不是闭包：闭包要带 `&mut Self` 和 `&mut Context`，
        /// 类型长到触发 clippy 的 type_complexity，而它的内容其实只有
        /// "改哪一项"这一件事。
        enum Pick {
            Write(String),
            Shell(String),
            Network,
        }

        // 一个可点的勾选项
        let checkbox =
            |id: String, text: String, hint: Option<String>, checked: bool, pick: Pick| {
                let mut row = div()
                    .id(ElementId::Name(id.into()))
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .child(
                        div()
                            .size(px(16.0))
                            .rounded(px(4.0))
                            .border_1()
                            .border_color(rgb(if checked {
                                palette().brand
                            } else {
                                palette().border
                            }))
                            .bg(rgb(if checked {
                                palette().brand
                            } else {
                                palette().bg_main
                            }))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if checked {
                                Icon::new(IconName::Check)
                                    .text_size(px(11.0))
                                    .text_color(rgb(palette().on_brand))
                                    .into_any_element()
                            } else {
                                div().into_any_element()
                            }),
                    )
                    .child(div().text_sm().text_color(rgb(palette().text)).child(text));
                if let Some(h) = hint {
                    row = row.child(div().text_xs().text_color(rgb(palette().text_dim)).child(h));
                }
                row.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        match &pick {
                            Pick::Write(p) => {
                                if let Some(pos) = this.auto_scope.write.iter().position(|x| x == p)
                                {
                                    this.auto_scope.write.remove(pos);
                                } else {
                                    this.auto_scope.write.push(p.clone());
                                }
                            }
                            Pick::Shell(p) => {
                                if let Some(pos) = this.auto_scope.shell.iter().position(|x| x == p)
                                {
                                    this.auto_scope.shell.remove(pos);
                                } else {
                                    this.auto_scope.shell.push(p.clone());
                                }
                            }
                            Pick::Network => {
                                this.auto_scope.network = !this.auto_scope.network;
                            }
                        }
                        cx.notify();
                    }),
                )
            };

        let mut col = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(label_text("允许它做什么"));

        // 已勾选的项排在最前面，用户一眼看到"现在给了什么"
        for (i, path) in picked.write.iter().enumerate() {
            col = col.child(checkbox(
                format!("scope-write-on-{i}"),
                format!("写 {path}"),
                None,
                true,
                Pick::Write(path.clone()),
            ));
        }
        for (i, prog) in picked.shell.iter().enumerate() {
            col = col.child(checkbox(
                format!("scope-shell-on-{i}"),
                format!("运行 {prog}"),
                None,
                true,
                Pick::Shell(prog.clone()),
            ));
        }
        if picked.network {
            col = col.child(checkbox(
                "scope-network-on".into(),
                "访问网络".into(),
                None,
                true,
                Pick::Network,
            ));
        }

        // 模型建议但还没勾的
        for (i, path) in suggested
            .write
            .iter()
            .filter(|p| !picked.write.contains(p))
            .enumerate()
        {
            col = col.child(checkbox(
                format!("scope-write-sug-{i}"),
                format!("写 {path}"),
                Some("模型建议".into()),
                false,
                Pick::Write(path.clone()),
            ));
        }
        for (i, prog) in suggested
            .shell
            .iter()
            .filter(|p| !picked.shell.contains(p))
            .enumerate()
        {
            col = col.child(checkbox(
                format!("scope-shell-sug-{i}"),
                format!("运行 {prog}"),
                Some("模型建议".into()),
                false,
                Pick::Shell(prog.clone()),
            ));
        }
        if suggested.network && !picked.network {
            col = col.child(checkbox(
                "scope-network-sug".into(),
                "访问网络".into(),
                Some("模型建议".into()),
                false,
                Pick::Network,
            ));
        }

        // 手工添加：不用自然语言解析也能给权限。
        //
        // 之前这里只在"模型建议了点什么"时才出现，手填的任务永远加不上
        // 权限 —— 等于这条路只对解析出来的任务开放
        let add =
            |label: &'static str, id: &'static str, as_write: bool, cx: &mut Context<Self>| {
                Button::new(id).compact().label(label).on_click(cx.listener(
                    move |this, _: &ClickEvent, window, cx| {
                        let raw = this.auto_scope_input.read(cx).value().trim().to_string();
                        if raw.is_empty() {
                            return;
                        }
                        if as_write {
                            if !this.auto_scope.write.contains(&raw) {
                                this.auto_scope.write.push(raw);
                            }
                        } else if !this.auto_scope.shell.contains(&raw) {
                            this.auto_scope.shell.push(raw);
                        }
                        this.auto_scope_input
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        cx.notify();
                    },
                ))
            };

        col = col
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.auto_scope_input)))
                    .child(add("＋ 允许写这个路径", "scope-add-write", true, cx))
                    .child(add("＋ 允许运行这个命令", "scope-add-shell", false, cx)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child("路径支持 glob（~/Downloads/**）；命令只填程序名，不带参数。"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(if self.auto_scope.is_empty() {
                        rgb(palette().text_muted)
                    } else {
                        rgb(palette().brand)
                    })
                    .child(if self.auto_scope.is_empty() {
                        "一项都没勾 = 只能看，不能改。"
                    } else {
                        "只在这个范围内放行，超出的照旧拒绝。"
                    }),
            );

        col.into_any_element()
    }

    /// 把自然语言丢给模型解析，然后填进表单。
    ///
    /// 请求走内核（它有自己的 tokio 运行时），结果经事件通道绕回来 ——
    /// UI 的 executor 不是 tokio，在这里直接 `reqwest` 会 panic。
    fn parse_automation_nl(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let input = self.auto_nl.read(cx).value().trim().to_string();
        if input.is_empty() {
            self.status = "先说一下你想让它做什么".into();
            cx.notify();
            return;
        }
        self.auto_parsing = true;
        cx.notify();

        let tx = self.cmd_tx.clone();
        cx.spawn(async move |_this, _cx| {
            let _ = tx.send(UiCommand::ParseAutomation { input }).await;
        })
        .detach();
    }

    /// 把解析出来的计划填进表单。
    ///
    /// 权限**一律从零开始**：模型建议只是显示，勾选状态必须由用户建立。
    /// 这条不是体验选择 —— 让模型给自己发授权，等于自动任务的安全模型
    /// 从根上就不成立。
    fn apply_plan(
        &mut self,
        plan: zex_app::planner::Plan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.auto_name
            .update(cx, |st, cx| st.set_value(plan.name, window, cx));
        self.auto_prompt
            .update(cx, |st, cx| st.set_value(plan.prompt, window, cx));
        match &plan.schedule {
            zex_store::automations::Schedule::Daily { hour, minute } => {
                self.auto_kind = AutoKind::Daily;
                self.auto_time.update(cx, |st, cx| {
                    st.set_value(format!("{hour:02}:{minute:02}"), window, cx)
                });
            }
            zex_store::automations::Schedule::EveryHours { hours } => {
                self.auto_kind = AutoKind::Hours;
                self.auto_hours
                    .update(cx, |st, cx| st.set_value(hours.to_string(), window, cx));
            }
            // 每周哪几天界面上还没做，退化成每天同一时刻
            zex_store::automations::Schedule::Weekly { hour, minute, .. } => {
                self.auto_kind = AutoKind::Daily;
                self.auto_time.update(cx, |st, cx| {
                    st.set_value(format!("{hour:02}:{minute:02}"), window, cx)
                });
            }
        }
        self.auto_suggested = plan.suggested_scope;
        self.auto_scope = zex_core::scope::AutoScope::default();
        self.status = "解析完成。下面几项确认一下再保存。".into();
        cx.notify();
    }

    /// 立刻跑一次，不等下一个点。
    ///
    /// **不推进 `next_run_at`**：用户点的是"现在跑一下"，不是"跳过这次"。
    /// 原定计划该什么时候跑还什么时候跑。
    fn run_automation_now(
        &mut self,
        a: zex_store::automations::Automation,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = a.session_id.clone() else {
            self.status = "这个任务没有绑定会话，跑不了".into();
            cx.notify();
            return;
        };
        // 和调度循环同一条规则：上一次还没跑完就不叠上去。
        // 手动点也一样 —— 跑的是同一件事，堆起来只会得到重复执行
        match self.store.session_has_pending(&session) {
            Ok(true) => {
                self.status = "上一次还在跑，等它结束".into();
                cx.notify();
                return;
            }
            Ok(false) => {}
            Err(e) => {
                self.status = format!("检查会话状态失败：{e}");
                cx.notify();
                return;
            }
        }

        let Some(cmd) = zex_app::scheduler::command_for(&a) else {
            self.status = "这个任务缺少必要信息，跑不了".into();
            cx.notify();
            return;
        };
        // try_send 而不是 send：UI 线程不能为了一条命令去 await
        if self.cmd_tx.try_send(cmd).is_err() {
            self.status = "内核正忙，稍后再试".into();
            cx.notify();
            return;
        }

        // 记一笔"跑过了"，但 next_run_at 原样传回去 —— 计划不变
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let _ = self
            .store
            .finish_automation(&a.id, "manual", now, a.next_run_at);
        self.status = format!("已开始执行「{}」，去工作台看进度", a.name);
        self.reload_automations(cx);
    }

    /// 打开编辑：把已有任务填进表单。
    ///
    /// 和新建的区别只有一处 —— `draft.id` 非空，保存时走 update 而不是
    /// insert。其余字段都从任务本身来，用户看到的就是它现在的样子。
    fn edit_automation(
        &mut self,
        a: zex_store::automations::Automation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use zex_store::automations::Schedule;

        self.auto_name
            .update(cx, |st, cx| st.set_value(a.name.clone(), window, cx));
        self.auto_prompt
            .update(cx, |st, cx| st.set_value(a.prompt.clone(), window, cx));
        match &a.schedule {
            Schedule::Daily { hour, minute } => {
                self.auto_kind = AutoKind::Daily;
                self.auto_time.update(cx, |st, cx| {
                    st.set_value(format!("{hour:02}:{minute:02}"), window, cx)
                });
            }
            Schedule::EveryHours { hours } => {
                self.auto_kind = AutoKind::Hours;
                self.auto_hours
                    .update(cx, |st, cx| st.set_value(hours.to_string(), window, cx));
            }
            Schedule::Weekly { hour, minute, .. } => {
                // 界面上还没有"每周哪几天"，只能退化成每天同一时刻。
                // 保存时会被改成 Daily —— 这一点在状态栏里说明
                self.auto_kind = AutoKind::Daily;
                self.auto_time.update(cx, |st, cx| {
                    st.set_value(format!("{hour:02}:{minute:02}"), window, cx)
                });
                self.status = "界面还不支持「每周」：保存后会变成每天同一时刻".into();
            }
        }

        // 已有的范围回填成勾选状态；建议保持原样（它记录的是当初模型说
        // 什么，不该被编辑动作覆盖）
        self.auto_scope = a
            .scope
            .as_deref()
            .map(zex_core::scope::AutoScope::from_json)
            .unwrap_or_default();
        self.auto_suggested = a
            .suggested_scope
            .as_deref()
            .map(zex_core::scope::AutoScope::from_json)
            .unwrap_or_default();

        // 自然语言框清空：那是一次性的输入方式，编辑时留着只会让人
        // 以为"再点一次解析"能接着改
        self.auto_nl
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.auto_scope_input
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.auto_parsing = false;
        self.automation_draft = Some(a);
        cx.notify();
    }

    /// 从库里重读自动任务列表。
    fn reload_automations(&mut self, cx: &mut Context<Self>) {
        match self.store.list_automations() {
            Ok(list) => self.automations = list,
            Err(e) => self.status = format!("读取定时任务失败：{e}"),
        }
        // 列表变了，右侧可能还挂着一个已经删掉的任务；顺带把它的消息重读一遍，
        // 这样刚跑完一次回来就能看到新的过程。
        let still_there = self
            .automation_selected
            .as_ref()
            .map(|id| self.automations.iter().any(|a| &a.id == id))
            .unwrap_or(false);
        if still_there {
            self.reload_automation_msgs(cx);
        } else {
            // 刚进页面、或者选中的那个被删了：默认落到第一个任务上。
            // 右栏空着只是一句提示，等于要用户多按一次才看到东西。
            self.automation_selected = self.automations.first().map(|a| a.id.clone());
            self.reload_automation_msgs(cx);
        }
        cx.notify();
    }

    /// 确保某张图已经加载（或正在加载）。重复调用无副作用。
    ///
    /// 为什么开线程而不是在 `cx.spawn` 里直接读：gpui 的 executor
    /// 不是 tokio，在那儿 await reqwest 会 panic（连 reactor 都没有）。
    /// 读文件和下载都放进独立线程，结果用 oneshot 送回来。
    fn ensure_image(&mut self, source: &str, cx: &mut Context<Self>) {
        self.ensure_image_variant(source, source, 0.0, cx);
    }

    /// 加载一张图，可顺带做模糊。
    ///
    /// `key` 是缓存键，`source` 是真正要读的路径/URL —— 两者分开是为了让
    /// 同一张原图能缓存两个版本（清晰版 key 就是路径，模糊版加 `#blur` 后缀）。
    /// 混用一个键的话，先加载哪个就一直是哪个。
    fn ensure_image_variant(&mut self, key: &str, source: &str, blur: f32, cx: &mut Context<Self>) {
        if self.shown_images.contains_key(key) {
            return;
        }
        self.shown_images
            .insert(key.to_string(), ShownImage::Loading);

        let key_owned = key.to_string();
        let thread_src = source.to_string();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("zex-image".into())
            .spawn(move || {
                // 解出 (字节, 是否模糊过)：模糊过的必然是 PNG，
                // 不能再按文件头去猜
                let out = load_image_bytes(&thread_src).and_then(|bytes| {
                    if blur > 0.0 {
                        blur_image_bytes(&bytes, blur).map(|b| (b, true))
                    } else {
                        Ok((bytes, false))
                    }
                });
                let _ = tx.send(out);
            });
        if let Err(e) = spawned {
            self.shown_images.insert(
                key_owned,
                ShownImage::Failed(format!("无法启动加载线程: {e}")),
            );
            return;
        }

        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                let state = match res {
                    Ok(Ok((bytes, blurred))) => {
                        let format = if blurred {
                            gpui::ImageFormat::Png
                        } else {
                            sniff_image_format(&bytes)
                        };
                        let id = image_id(&bytes);
                        // 提前算好 id：同一张图重复展示时 gpui 能复用纹理
                        ShownImage::Ready(std::sync::Arc::new(gpui::Image { id, format, bytes }))
                    }
                    Ok(Err(e)) => ShownImage::Failed(e),
                    Err(_) => ShownImage::Failed("加载线程异常退出".into()),
                };
                this.shown_images.insert(key_owned.clone(), state);
                cx.notify();
            });
        })
        .detach();
    }

    /// 扫一遍消息，把还没加载的图挂上去。
    ///
    /// 历史回放时工具调用是从库里读出来的，没有"事件"可挂钩子，
    /// 所以在渲染前扫一次。只在消息条数变化时扫 —— 图片源在
    /// 工具调用那一刻就定了，不会中途变。
    fn sync_images(&mut self, cx: &mut Context<Self>) {
        // 用「会话 + 条数」当扫描标记：只比条数的话，切到另一个
        // 条数恰好相同的会话就会漏扫，那边的图永远停在加载中。
        let key = format!("{}:{}", self.active_session, self.messages.len());
        if self.image_scan_key == key {
            return;
        }
        self.image_scan_key = key;

        let mut need: Vec<String> = Vec::new();
        for src in collect_image_sources(&self.messages)
            .into_iter()
            .chain(collect_image_sources(&self.automation_msgs))
        {
            if !self.shown_images.contains_key(&src) {
                need.push(src);
            }
        }
        for src in need {
            self.ensure_image(&src, cx);
        }
    }

    /// 主题里配了背景图就把它load进来。
    ///
    /// 复用消息图片那套缓存（`shown_images`）：key 就是图片的绝对路径，
    /// 用户消息里恰好贴了同一张图时能共用一次解码。`ensure_image` 自带
    /// "已在表里就跳过"，所以每帧调用是便宜的，加载中/失败也不会反复重试。
    fn sync_theme_bg(&mut self, cx: &mut Context<Self>) {
        let Some(spec) = theme::background() else {
            return;
        };
        let key = spec.image.to_string_lossy().to_string();
        self.ensure_image(&key, cx);
        // 毛玻璃底图：一次完整的 解码 → 缩放 → 模糊 → 编码，比读原图贵得多，
        // 所以只在真要用（配了 blur 且模糊铺到侧栏）时才做
        if spec.blur > 0.0 && (spec.scope.covers_sidebar() || spec.scope.covers_panel()) {
            let blur_key = format!("{key}#blur");
            self.ensure_image_variant(&blur_key, &key, spec.blur, cx);
        }
    }

    /// 主区域背景图那一层。没配、还没加载完、加载失败都返回 `None`，
    /// 界面退回纯色 —— 一张图缺失不该让整个背景空掉。
    fn render_theme_bg(&self) -> Option<AnyElement> {
        let spec = theme::background()?;
        let key = spec.image.to_string_lossy().to_string();
        let img = match self.shown_images.get(&key) {
            Some(ShownImage::Ready(img)) => img.clone(),
            _ => return None,
        };
        let fit = match spec.fit {
            theme::BgFit::Cover => gpui::ObjectFit::Cover,
            theme::BgFit::Contain => gpui::ObjectFit::Contain,
        };
        Some(
            gpui::img(gpui::ImageSource::Image(img))
                .absolute()
                .inset_0()
                .size_full()
                .object_fit(fit)
                // 半透明压在主区域底色之上：正文是直接画在底色上的，
                // 图不降透明度会把字压得看不清
                .opacity(spec.opacity)
                .into_any_element(),
        )
    }

    /// 按滚轮方向缩放弹窗里的图。返回是否真的变了。
    ///
    /// 捕获路径和冒泡路径共用这一份，免得两边方向相反。
    fn zoom_by_wheel(&mut self, e: &ScrollEvent) -> bool {
        let Some(v) = self.image_viewer.as_mut() else {
            return false;
        };
        // 不同后端的单位不一样：精确滚动给像素，经典滚轮给行。
        // 只认一种的话，在另一半设备上就是"滚了没反应"。
        let dy = match e.delta {
            gpui::ScrollDelta::Pixels(p) => f32::from(p.y),
            gpui::ScrollDelta::Lines(l) => l.y * 40.0,
        };
        if dy == 0.0 {
            return false;
        }
        // 向上滚放大（dy 为正是向下滚）
        let factor = if dy > 0.0 { 0.92 } else { 1.08 };
        let before = v.zoom;
        v.zoom = v.zoomed(factor);
        (v.zoom - before).abs() > f32::EPSILON
    }

    /// 拖动看图：按住左键把放大的图片挪一挪。
    ///
    /// 返回是否真的变了（没变就不必重绘 —— 鼠标每动一像素都重绘
    /// 整窗，不设这道门槛拖起来会发涩）。
    fn drag_image_pan(&mut self, pos: Point<Pixels>, viewport: Size<Pixels>) -> bool {
        let view = (
            f32::from(viewport.width) * ImageViewer::VIEW_W_RATIO,
            f32::from(viewport.height) * ImageViewer::VIEW_H_RATIO,
        );
        let Some(v) = self.image_viewer.as_mut() else {
            return false;
        };
        if !v.dragging {
            return false;
        }
        let dx = f32::from(pos.x) - f32::from(v.drag_from.x);
        let dy = f32::from(pos.y) - f32::from(v.drag_from.y);
        if dx.abs() < 0.5 && dy.abs() < 0.5 {
            return false;
        }
        // 基准是按下那一刻的偏移，不是上一帧的 —— 否则误差会累积，
        // 拖到边上被钳住之后，鼠标回退一半图才肯动
        let target = point(
            px(f32::from(v.pan_from.x) + dx),
            px(f32::from(v.pan_from.y) + dy),
        );
        let next = ImageViewer::clamp_pan(target, v.img_size(), view);
        if f32::from(next.x) == f32::from(v.pan.x) && f32::from(next.y) == f32::from(v.pan.y) {
            return false;
        }
        v.pan = next;
        true
    }

    /// 选中一个任务，把它最近一次运行的会话读出来。
    fn select_automation(&mut self, id: String, cx: &mut Context<Self>) {
        self.automation_selected = Some(id);
        self.reload_automation_msgs(cx);
    }

    /// 重读选中任务的运行记录。
    fn reload_automation_msgs(&mut self, cx: &mut Context<Self>) {
        self.automation_msgs.clear();
        let Some(id) = self.automation_selected.clone() else {
            cx.notify();
            return;
        };
        let session_id = self
            .automations
            .iter()
            .find(|a| a.id == id)
            .and_then(|a| a.session_id.clone());
        let Some(sid) = session_id else {
            cx.notify();
            return;
        };
        match self.store.load_messages(&zex_core::SessionId::new(sid)) {
            Ok(rows) => {
                let raw: Vec<zex_core::Message> = rows.into_iter().map(|m| m.message).collect();
                self.automation_msgs = history_to_items(&raw);
            }
            Err(e) => self.status = format!("读取运行记录失败：{e}"),
        }
        // 自动任务页的消息流走的是 automation_msgs，和主对话不是同一个列表
        for src in collect_image_sources(&self.automation_msgs) {
            self.ensure_image(&src, cx);
        }
        cx.notify();
    }

    /// 打开新建表单，清空上一次的输入。
    fn begin_automation_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use zex_store::automations::{Automation, OnMissed, Profile, Schedule};
        for input in [&self.auto_name, &self.auto_prompt, &self.auto_time] {
            input.update(cx, |st, cx| st.set_value("", window, cx));
        }
        self.auto_hours
            .update(cx, |st, cx| st.set_value("2", window, cx));
        self.auto_time
            .update(cx, |st, cx| st.set_value("09:00", window, cx));
        // 草稿只用来标记"表单开着"，真正的字段在输入框里
        self.auto_suggested = zex_core::scope::AutoScope::default();
        self.auto_scope = zex_core::scope::AutoScope::default();
        self.auto_parsing = false;
        self.auto_nl
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.auto_scope_input
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.automation_draft = Some(Automation {
            id: String::new(),
            name: String::new(),
            raw_input: None,
            schedule: Schedule::Daily { hour: 9, minute: 0 },
            prompt: String::new(),
            session_id: None,
            model: None,
            profile: Profile::ReadOnly,
            scope: None,
            suggested_scope: None,
            on_missed: OnMissed::Skip,
            enabled: true,
            last_run_at: None,
            next_run_at: 0,
            last_status: None,
            created_at: 0,
        });
        cx.notify();
    }

    /// 保存新建的自动任务。
    fn save_automation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use zex_store::automations::{Automation, OnMissed, Profile};

        let name = self.auto_name.read(cx).value().trim().to_string();
        let prompt = self.auto_prompt.read(cx).value().trim().to_string();
        if name.is_empty() || prompt.is_empty() {
            self.status = "名字和任务内容都要填".into();
            cx.notify();
            return;
        }
        let Some(schedule) = schedule_from_form(
            self.auto_kind,
            self.auto_time.read(cx).value().as_ref(),
            self.auto_hours.read(cx).value().as_ref(),
        ) else {
            self.status = match self.auto_kind {
                AutoKind::Daily => "时刻写得不对，要 HH:MM（例如 09:00）".to_string(),
                AutoKind::Hours => "间隔要填 1 到 24 之间的整数".to_string(),
            };
            cx.notify();
            return;
        };
        let Some(next_at) = schedule.next_fire(chrono::Local::now()) else {
            self.status = "这个计划算不出下一次运行时间，换一个".into();
            cx.notify();
            return;
        };

        // 编辑已有任务：保留它的会话、创建时间和历史。
        //
        // 不复用下面那段"新建会话"的逻辑 —— 换个名字就换一个会话，
        // 用户之前那几十次执行记录就全散在旧会话里找不着了。
        let editing_id = self
            .automation_draft
            .as_ref()
            .map(|d| d.id.clone())
            .filter(|id| !id.is_empty());

        if let Some(id) = editing_id {
            let Some(mut a) = self.automations.iter().find(|x| x.id == id).cloned() else {
                self.status = "这个定时任务已经不在了".into();
                cx.notify();
                return;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            a.name = name;
            a.prompt = prompt;
            a.schedule = schedule;
            // 节奏可能变了，下次时间必须按新节奏重算 —— 沿用旧的会让
            // 用户改完"每天 9 点"却等到明天才生效
            a.next_run_at = next_at.timestamp();
            a.profile = if self.auto_scope.is_empty() {
                Profile::ReadOnly
            } else {
                Profile::Scoped
            };
            a.scope = if self.auto_scope.is_empty() {
                None
            } else {
                Some(self.auto_scope.to_json())
            };
            // 建议只在有解析结果时更新；纯手改的编辑不该把原来的建议抹掉
            if !self.auto_suggested.is_empty() {
                a.suggested_scope = Some(self.auto_suggested.to_json());
            }
            let _ = now;

            return match self.store.update_automation(&a) {
                Ok(()) => {
                    self.status = "定时任务已更新".into();
                    self.automation_draft = None;
                    self.auto_suggested = zex_core::scope::AutoScope::default();
                    self.auto_scope = zex_core::scope::AutoScope::default();
                    self.reload_automations(cx);
                }
                Err(e) => {
                    self.status = format!("保存失败：{e}");
                    cx.notify();
                }
            };
        }

        // 每个自动任务配一个专属会话：历史连续，用户能翻回去看它每次干了什么。
        // 不复用当前会话 —— 那会把用户正在聊的东西和自动执行的流水混在一起
        let session = match self.store.create_session(&name, &self.model, &self.cwd) {
            Ok(s) => s,
            Err(e) => {
                self.status = format!("建会话失败：{e}");
                cx.notify();
                return;
            }
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let a = Automation {
            id: format!("auto-{}", now),
            name,
            raw_input: None,
            schedule,
            prompt,
            session_id: Some(session.id.as_str().to_string()),
            model: None,
            // 用户一项都没勾就是只读 —— 这个判断只有一处，别在派发时再猜
            profile: if self.auto_scope.is_empty() {
                Profile::ReadOnly
            } else {
                Profile::Scoped
            },
            scope: if self.auto_scope.is_empty() {
                None
            } else {
                Some(self.auto_scope.to_json())
            },
            suggested_scope: if self.auto_suggested.is_empty() {
                None
            } else {
                Some(self.auto_suggested.to_json())
            },
            on_missed: OnMissed::Skip,
            enabled: true,
            last_run_at: None,
            next_run_at: next_at.timestamp(),
            last_status: None,
            created_at: now,
        };

        match self.store.create_automation(&a) {
            Ok(()) => {
                self.status = "定时任务已创建".into();
                self.automation_draft = None;
                self.auto_suggested = zex_core::scope::AutoScope::default();
                self.auto_scope = zex_core::scope::AutoScope::default();
                // 让用户直接看到列表
                let _ = window;
                self.reload_automations(cx);
            }
            Err(e) => {
                self.status = format!("保存失败：{e}");
                cx.notify();
            }
        }
    }

    fn render_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        use zex_store::tasks::TaskStatus;

        // 先把扩展卡片的视图对齐到当前布局，再渲染。
        // 放在最前面而不是每张卡片里现挂：挂载会动 schema 和脚本状态，
        // 夹在渲染循环里容易踩到借用和重入
        self.sync_dashboard_cards(window, cx);

        let running: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Running | TaskStatus::Queued))
            .collect();
        let failed: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| t.status == TaskStatus::Failed)
            .collect();
        // 先收全，截断交给卡片自己的 limit：不同布局对"几条"的要求不一样
        let finished: Vec<_> = self
            .tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Completed | TaskStatus::Cancelled))
            .collect();

        let mut col = div().flex().flex_col().gap_6().px_10().py_8().w_full();

        // ─── 标题 ───
        let headline = if running.is_empty() && failed.is_empty() && finished.is_empty() {
            "还没有任务。给它派点活试试。".to_string()
        } else {
            let mut parts = Vec::new();
            if !running.is_empty() {
                parts.push(format!("{} 个在跑", running.len()));
            }
            if !finished.is_empty() {
                parts.push(format!("{} 个已完成", finished.len()));
            }
            if !failed.is_empty() {
                parts.push(format!("{} 个需要处理", failed.len()));
            }
            parts.join(" · ")
        };

        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_2xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(palette().text))
                        .child("工作台"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(palette().text_muted))
                        .child(headline),
                ),
        );

        // ─── 按布局渲染成网格 ───
        //
        // 6 列网格：卡片用 width 指定占几列（1..=6），从左到右铺，满了换行。
        //
        // 用 gpui 原生的 `grid()` 而不是 flex + 百分比宽度：网格是 taffy 的
        // CSS Grid 实现，列宽、行高、间距都由引擎算，卡片不用自己算宽度，
        // 也不会出现"6 个 1/6 加 5 个 gap 超出 100%"那类问题。
        let layout = self.config.dashboard.normalized();
        let all_empty = running.is_empty() && failed.is_empty() && finished.is_empty();
        let row_h = layout
            .row_height
            .unwrap_or(zex_app::config::DEFAULT_ROW_HEIGHT) as f32;

        let mut grid = div()
            .grid()
            .grid_cols(zex_app::config::GRID_COLUMNS as u16)
            .gap(px(16.0))
            .w_full();

        for slot in layout.visible() {
            let card: Option<AnyElement> = match slot.id.as_str() {
                "composer" => {
                    // 打开工作台的第一件事通常是派活，而不是先翻旧任务
                    Some(self.render_composer(window, cx))
                }
                "failed" if !failed.is_empty() => {
                    Some(self.render_task_section("需要处理", failed.clone(), cx))
                }
                "running" if !running.is_empty() => {
                    Some(self.render_task_section("正在执行", running.clone(), cx))
                }
                "done" if !finished.is_empty() => {
                    // 默认 8 条：再多就把工作台撑得全是历史记录
                    let n = slot.limit.unwrap_or(8);
                    let shown: Vec<_> = finished.iter().take(n).copied().collect();
                    Some(self.render_task_section("最近完成", shown, cx))
                }
                "tips" if all_empty => Some(self.render_empty_tips()),
                other if other.starts_with("ext:") || other.starts_with("app:") => {
                    let is_app = other.starts_with("app:");
                    let ext_id = other.split_once(':').map(|(_, id)| id).unwrap_or(other);
                    Some(self.render_ext_card(ext_id, is_app))
                }
                _ => None,
            };
            let Some(card) = card else { continue };

            grid = grid.child(
                div()
                    .col_span(slot.columns() as u16)
                    // `min_h` 而不是 `h`：内容比行高短时按行高对齐，
                    // 比行高长时让它自己长高，而不是把下半截剪掉。
                    //
                    // 网格是 CSS Grid，同一行的行高由最高的一张决定，
                    // 所以撑高的只会是它自己所在那一行 —— 任务列表
                    // 独占整行，不会连累旁边的概览卡片。
                    .min_h(px(row_h))
                    .w_full()
                    .child(card),
            );
        }

        col = col.child(grid);

        // 工作台会越堆越长（任务卡片 + 一堆扩展卡片），必须能滚。
        //
        // `min_h(0)` 不能省：flex 子项默认 `min-height: auto`，
        // 内容会把容器撑高而不是内部滚动 —— 表现就是"页面底部被切掉、
        // 滚不动"，正是没有它的症状。
        div()
            .id("dashboard-scroll")
            .flex_1()
            .min_h(px(0.0))
            .w_full()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .child(col)
            .into_any_element()
    }

    /// 让工作台上的扩展卡片视图与布局一致。
    ///
    /// 三件事：卸掉不在布局里的、重挂脚本改过的、挂上还缺的。
    ///
    /// **保存即生效**：`dashboard_card_stamps` 记着每张卡挂载时的
    /// （entry.js, gpui-shell.json）修改时间，和磁盘对不上就重挂。
    /// 不这么做的话，改完卡片脚本只能重启 —— 侧栏面板有
    /// `poll_extension_changes` 轮询，工作台这条路上没有。
    ///
    /// 代价是重挂会丢脚本内部状态（输入框内容、滚动位置）。这是可接受的：
    /// 保存那一刻脚本本来就在改，保住半截状态没什么意义。
    fn sync_dashboard_cards(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let layout = self.config.dashboard.normalized();
        // `ext:` 是扩展卡片，`app:` 是整个扩展应用 —— 挂载方式相同，
        // 区别只在渲染时的默认尺寸
        let wanted: Vec<String> = layout
            .visible()
            .filter_map(|s| {
                s.id.strip_prefix("ext:")
                    .or_else(|| s.id.strip_prefix("app:"))
                    .map(str::to_string)
            })
            .collect();

        // 不再显示的卸掉：留着白占脚本堆和 VM 引用
        self.dashboard_card_views
            .retain(|id, _| wanted.contains(id));
        self.dashboard_card_errors
            .retain(|id, _| wanted.contains(id));
        self.dashboard_card_stamps
            .retain(|id, _| wanted.contains(id));

        if wanted.is_empty() {
            return;
        }

        // 脚本改过的先卸掉，下面按"缺的"重新挂 —— 走的是同一条路，
        // 不必再写一份重挂逻辑
        for id in &wanted {
            let Some(ext) = self.extensions.iter().find(|e| &e.id == id) else {
                continue;
            };
            let stamp = Self::ext_stamp(ext);
            let seen = self.dashboard_card_stamps.get(id).copied();
            if seen.is_some_and(|s| s != stamp) {
                tracing::info!(id, "工作台卡片脚本已改动，重新挂载");
                self.dashboard_card_views.remove(id);
                self.dashboard_card_errors.remove(id);
            }
        }

        // 宿主按需建：一个 QuickJS VM 十几 MiB 常驻，布局里没有扩展卡片
        // 就完全不该付这份成本（上面已经提前 return 了）
        if self.ext_host.is_none() {
            let bridge = zex_extension::AgentBridge::new(self.cmd_tx.clone());
            match zex_extension::ExtensionHost::new(cx, bridge) {
                Ok(h) => {
                    // 接上 zex 自有数据：卡片要显示任务进度、用量这类内容
                    let h = h.with_data(host_data_provider(self.store.clone()));
                    sync_grants(&h, &self.config);
                    self.ext_host = Some(std::rc::Rc::new(h));
                }
                Err(e) => {
                    // 运行时起不来是个全局问题，所有扩展卡片都受影响
                    for id in &wanted {
                        self.dashboard_card_errors
                            .insert(id.clone(), format!("扩展运行时无法初始化：{e}"));
                    }
                    return;
                }
            }
        }

        // 挂载会改 `self.extensions`、动脚本状态：先把要挂的清单和
        // 重新扫描后的结果都对一遍，再一个个挂
        self.extensions = zex_extension::scan_default();
        tracing::debug!(待挂 = ?wanted, "工作台扩展卡片同步");
        for id in &wanted {
            if self.dashboard_card_views.contains_key(id) {
                continue;
            }
            let Some(ext) = self.extensions.iter().find(|e| &e.id == id).cloned() else {
                tracing::warn!(id, 已装 = ?self.extensions.iter().map(|e| &e.id).collect::<Vec<_>>(), "找不到扩展");
                self.dashboard_card_errors
                    .insert(id.clone(), format!("扩展「{id}」没有安装"));
                continue;
            };
            let Some(host) = self.ext_host.clone() else {
                self.dashboard_card_errors
                    .insert(id.clone(), "扩展运行时还没初始化".to_string());
                continue;
            };
            let stamp = Self::ext_stamp(&ext);
            match host.mount(&ext, window, cx) {
                Ok(v) => {
                    tracing::info!(id, "工作台卡片已挂载");
                    self.dashboard_card_views.insert(id.clone(), v);
                    self.dashboard_card_errors.remove(id);
                    self.dashboard_card_stamps.insert(id.clone(), stamp);
                }
                Err(e) => {
                    tracing::warn!(id, error = %e, "工作台卡片挂载失败");
                    // 挂失败也记下 stamp：否则每次渲染都会重试一遍，
                    // 一个写坏的脚本能把界面拖成幻灯片。改完文件再来一次
                    self.dashboard_card_stamps.insert(id.clone(), stamp);
                    // 单个卡片挂不上不能影响其它卡片，更不能让工作台起不来
                    self.dashboard_card_errors.insert(id.clone(), e.to_string());
                }
            }
        }
    }

    /// 一张扩展卡片：标题栏 + 定高内容区。
    fn render_ext_card(&self, ext_id: &str, is_app: bool) -> AnyElement {
        let decl = self
            .extensions
            .iter()
            .find(|e| e.id == ext_id)
            .and_then(|e| e.card.clone());
        let title = decl
            .as_ref()
            .map(|d| d.title.clone())
            // 应用没有 `dashboard.json`，标题用扩展的显示名而不是 id
            .or_else(|| {
                self.extensions
                    .iter()
                    .find(|e| e.id == ext_id)
                    .map(|e| e.name.clone())
            })
            .unwrap_or_else(|| ext_id.to_string());
        // 应用可以自己声明高度（`dashboard.json` 的 height），没声明就用默认的一整屏
        let fallback = if is_app {
            APP_PANEL_HEIGHT
        } else {
            zex_extension::catalog::DEFAULT_CARD_HEIGHT
        };
        let height = decl.as_ref().and_then(|d| d.height).unwrap_or(fallback);
        // 没有声明（老卡片）时照旧显示标题栏
        let show_header = decl.as_ref().map(|d| d.header).unwrap_or(true);

        // 内容：视图 → 错误占位 → 未挂载占位
        let body: AnyElement = if let Some(err) = self.dashboard_card_errors.get(ext_id) {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .justify_center()
                .px_3()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child("这张卡片没能加载"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(err.clone()),
                )
                .into_any_element()
        } else if let Some(view) = self.dashboard_card_views.get(ext_id) {
            div()
                .flex_1()
                .min_h(px(0.0))
                .child(view.clone())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child("正在加载…")
                .into_any_element()
        };

        let mut card = div()
            .w_full()
            .flex()
            .flex_col()
            .rounded_lg()
            .border_1()
            .border_color(rgb(palette().border_soft))
            .bg(rgb(palette().bg_tool))
            // 焦点在脚本应用内部，外层拿不到 focus 状态；用悬停描边
            // 告诉用户"这块可以点进去操作"
            .hover(|style| style.border_color(rgb(palette().text_muted)))
            .overflow_hidden();

        // 纯内容卡片：标题栏整个不画，body 直接贴着外框
        if show_header {
            card = card.child(
                div()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text_muted))
                    .child(title),
            );
        }
        // 卡片按声明高度画（省地方）；应用用 `min_h` 撑开并可以滚动 ——
        // 它的界面高度是脚本定的，硬裁只会切掉按钮，长界面也还有得滚
        let area: AnyElement = if is_app {
            div()
                .id(format!("dash-app-{ext_id}"))
                .w_full()
                .min_h(px(height as f32))
                .overflow_y_scroll()
                .child(body)
                .into_any_element()
        } else {
            div()
                .w_full()
                .h(px(height as f32))
                .child(body)
                .into_any_element()
        };
        card.child(area).into_any_element()
    }

    /// 空工作台的引导块。
    ///
    /// 只有一条任务都没有时才出现：有任务时它就是废话，
    /// 还会把真正要看的东西往下挤。
    fn render_empty_tips(&self) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .rounded_lg()
            .bg(rgb(palette().bg_tool))
            .border_1()
            .border_color(rgb(palette().border_soft))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(palette().text_muted))
                    .child("你可以让它读文件、跑命令、查资料。比如："),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(palette().text))
                    .child("「分析一下这个项目的依赖」「把 /tmp 里的日志整理成要点」"),
            )
            .into_any_element()
    }

    /// 一组任务卡片。
    fn render_task_section(
        &self,
        title: &str,
        tasks: Vec<&zex_store::tasks::TaskRecord>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut section = div().flex().flex_col().gap_2().child(
            div()
                .text_xs()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(palette().text_muted))
                .child(title.to_uppercase()),
        );
        for t in tasks {
            section = section.child(self.render_task_card(t, cx));
        }
        section.into_any_element()
    }

    /// 单条任务卡片：点一下跳到它所在的会话。
    /// 关窗确认层。
    ///
    /// 用户按了关闭但后台还有任务 —— 直接退会把活儿掐了，
    /// 所以停下来问一句，把"会中断什么"说清楚。
    fn render_close_confirm(&self, cx: &mut Context<Self>) -> AnyElement {
        let running = self.team.iter().filter(|a| a.status == "执行中").count();

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            // 遮罩用固定的 overlay 而不是正文色：正文在深色主题下是浅的，
            // 拿它压暗会变成"把底下打亮"，意思正好反了
            .bg(rgb(palette().overlay).opacity(0.35))
            .child(
                div()
                    .w(px(400.0))
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_main))
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("还有任务在跑"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(palette().text_muted))
                            .child(if running > 0 {
                                format!("{running} 个子智能体正在执行。现在关闭会中断它们，已完成的进度会保留。")
                            } else {
                                "有任务正在执行。现在关闭会中断它，已完成的进度会保留。".to_string()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap_2()
                            .child(
                                Button::new("cancel-close")
                                    .ghost()
                                    .label("继续运行")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                        this.confirm_close = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("confirm-close")
                                    .label("仍然关闭")
                                    .on_click(cx.listener(|_this, _: &ClickEvent, _w, cx| {
                                        cx.quit();
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
    /// 团队面板：主对话里直接看到子智能体在干什么。
    ///
    /// 放在对话下方而不是侧栏，是因为它属于「这一轮正在发生的事」；
    /// 侧栏留给会话，两者是不同的层级。
    /// 右侧面板：子智能体的完整过程。
    ///
    /// 独立于主对话：用户想「看一眼它在干什么」，不是「离开当前对话」。
    /// 右侧面板：标签栏 + 当前页。
    fn render_right_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(rp) = &self.right_panel else {
            return div().into_any_element();
        };
        if rp.tabs.is_empty() {
            return div().into_any_element();
        }
        // 标签栏高亮和内容区必须用同一个判断，否则会出现"显示的是 B、
        // 高亮的却是 A"这种对不上的状态
        let shown = resolve_active(&rp.tabs, rp.active);

        // ─── 标签栏 ───
        let mut tabbar = div()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .h(px(36.0))
            .flex_none()
            .border_b_1()
            .border_color(rgb(palette().border_soft))
            .overflow_hidden();

        // 右键菜单里的动作要回到 ChatView，闭包拿不到 `self`，用弱引用
        let weak = cx.entity().downgrade();

        for (i, tab) in rp.tabs.iter().enumerate() {
            // 已经放到主区域的应用不占侧栏标签位：它此刻在中间那块渲染，
            // 再在这里留一个标签会出现"点开一个已经在看的页面"
            if let PanelTab::Extension(e) = tab {
                if e.placement == Placement::Main {
                    continue;
                }
            }
            let is_active = shown == Some(i);
            let (dot, dot_bg) = match tab {
                PanelTab::SubAgent(p) => match p.status.as_str() {
                    "执行中" => (palette().brand, palette().brand_soft),
                    "已完成" => (palette().ok, palette().ok_soft),
                    "失败" => (palette().danger, palette().danger_soft),
                    _ => (palette().text_dim, palette().bg_hover),
                },
                PanelTab::File(_) => (palette().text_dim, palette().bg_hover),
                // 按前缀判断：状态后面可能带补充说明（"就绪 · 已重载"）
                PanelTab::Extension(e) if e.status.starts_with("运行中") => {
                    (palette().brand, palette().brand_soft)
                }
                PanelTab::Extension(e) if e.status.starts_with("失败") => {
                    (palette().danger, palette().danger_soft)
                }
                PanelTab::Extension(e) if e.status.starts_with("就绪") => {
                    (palette().ok, palette().ok_soft)
                }
                PanelTab::Extension(_) => (palette().text_dim, palette().bg_hover),
            };

            let chip = div()
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .h(px(26.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .min_w(px(0.0))
                // 激活页常亮，其余 hover 才亮
                .bg(rgb(if is_active {
                    palette().bg_hover
                } else {
                    palette().bg_main
                }))
                .hover(|s| s.bg(rgb(palette().bg_hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        if let Some(p) = &mut this.right_panel {
                            p.active = i;
                        }
                        cx.notify();
                    }),
                )
                // 每页的状态点：红色=失败，橙色=跑着，绿色=完成
                .child(div().size(px(6.0)).rounded_full().flex_none().bg(rgb(dot)))
                .child(
                    div()
                        .max_w(px(170.0))
                        .truncate()
                        .text_xs()
                        .text_color(rgb(if is_active {
                            palette().text
                        } else {
                            palette().text_muted
                        }))
                        .child(tab.title()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(16.0))
                        .rounded(px(4.0))
                        .flex_none()
                        .hover(|s| s.bg(rgb(dot_bg)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                // 别让关闭的按下冒到 chip 上切成这一页
                                cx.stop_propagation();
                                this.close_panel_tab(i, cx);
                            }),
                        )
                        .child(
                            Icon::new(IconName::Close)
                                .text_size(px(10.0))
                                .text_color(rgb(palette().text_dim)),
                        ),
                );

            // 应用页给一个「在主区域打开」的右键入口。
            // 不做成标签上的常驻按钮：标签本来就窄，多一个图标会把名字挤没
            let chip: AnyElement = if let PanelTab::Extension(e) = tab {
                let ext_id = e.id.clone();
                let weak = weak.clone();
                // 必须先给稳定 id：`context_menu` 在元素没有 id 时拿
                // **调用点的源码行号**当 ElementId，而这段在循环里 ——
                // 所有标签会共用一个 id，菜单状态互相覆盖，右键就没反应了。
                chip.id(ElementId::Name(format!("ext-chip-{}", e.id).into()))
                    .context_menu(move |menu, _w, _cx| {
                        let ext_id = ext_id.clone();
                        let weak = weak.clone();
                        menu.item(
                            PopupMenuItem::new("在主区域打开").on_click(move |_, _w, cx| {
                                let Some(this) = weak.upgrade() else {
                                    tracing::warn!("切到主区域失败：对话视图已释放");
                                    return;
                                };
                                let id = ext_id.clone();
                                this.update(cx, |this, cx| {
                                    this.set_placement(&id, Placement::Main, cx);
                                });
                            }),
                        )
                    })
                    .into_any_element()
            } else {
                chip.into_any_element()
            };

            tabbar = tabbar.child(chip);
        }
        tabbar = tabbar.child(div().flex_1());

        // ─── 当前页内容 ───
        let Some(active) = shown else {
            return div().into_any_element();
        };
        let body = match &rp.tabs[active] {
            PanelTab::SubAgent(p) => self.render_agent_body(p, cx),
            PanelTab::File(f) => self.render_file_body(f),
            PanelTab::Extension(e) => self.render_extension_body(e, cx),
        };

        // 左边缘的拖拽手柄：5px 宽，够点中又不占地方。
        // 真正的位置计算在根容器的 on_mouse_move 里 ——
        // 只在手柄上听 move 的话，鼠标一滑出手柄就丢事件。
        let handle = div()
            .id("subagent-resize")
            .w(px(5.0))
            .h_full()
            .flex_none()
            .cursor_col_resize()
            // 常态和面板同色（看着就是一条边），
            // 悬停才亮出来 —— 否则一条 5px 的色带天天杵在那儿太吵
            .hover(|s| s.bg(rgb(palette().brand_border)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _w, cx| {
                    this.subagent_resizing = true;
                    this.subagent_drag_origin =
                        (f32::from(e.position.x), this.subagent_panel_width);
                    cx.notify();
                }),
            );

        div()
            .w(px(self.subagent_panel_width))
            .flex_none()
            .h_full()
            .flex()
            .flex_row()
            // 毛玻璃层是绝对定位的，得有个定位参照
            .relative()
            // 面板底色一律透明：靠左边框划界就够了。
            // 窗口本身是 Transparent（见 WindowOptions），这一层要是铺了
            // 不透明色，底下什么都透不出来 —— 之前那种"发黑"就是这么来的。
            // 只有面板里的内容（标签栏、应用自己画的方块）才带底色。
            .bg(rgb(palette().bg_main).alpha(0.0))
            .border_l_1()
            .border_color(rgb(palette().border))
            .children(self.render_panel_glass())
            .child(handle)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(tabbar)
                    .child(body),
            )
            .into_any_element()
    }

    /// 子智能体页：职责说明 + 消息流。
    fn render_agent_body(&self, panel: &SubAgentPanel, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            // id 带上会话：每个标签各自记住滚动位置。
            // 共用一个 id 的话，切标签时滚动量会互相覆盖，
            // 表现就是"切回来内容又从头开始了"
            .id(ElementId::Name(
                format!("agent-scroll-{}", panel.session).into(),
            ))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3()
            .p_4();

        for (i, m) in panel.messages.iter().enumerate() {
            // 窄栏用 0.93 倍：字号小一点，行宽才不至于挤
            body = body.child(self.render_message(m, i + 10_000, 0.93, cx));
        }
        // 流式中的文本：单独一块
        if let Some(buf) = &panel.streaming {
            if !buf.trim().is_empty() {
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(role_label("THINKING"))
                        .child(
                            div()
                                .text_size(px(13.0))
                                .line_height(px(21.0))
                                .text_color(rgb(palette().text_muted))
                                .child(buf.clone()),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.0))
            .child(
                div()
                    .px_4()
                    .py_2()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child(panel.description.clone()),
            )
            .child(body)
            .into_any_element()
    }

    /// 主区域里渲染一个应用：顶部一条工具条 + 脚本界面。
    ///
    /// 顶部条是必须的：应用占了整块中间区域之后，用户需要一个明确的
    /// 出口回到对话，而不是去猜侧栏哪个按钮能把它收走。
    fn render_main_app(&self, e: &ExtensionPanel, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let id = e.id.clone();
        let name = e.name.clone();

        let mut col = div().flex().flex_col().size_full().min_h(px(0.0));

        col = col.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_4()
                .h(px(40.0))
                .flex_none()
                .border_b_1()
                .border_color(rgb(p.border_soft))
                .child(
                    Icon::new(IconName::ArrowLeft)
                        .text_size(px(14.0))
                        .text_color(rgb(p.text_muted)),
                )
                .child(
                    Button::new("ext-main-back")
                        .ghost()
                        .compact()
                        .label("返回对话")
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, _: &ClickEvent, _w, cx| {
                                this.set_placement(&id, Placement::Panel, cx);
                                this.mode = ViewMode::Chat;
                                cx.notify();
                            }
                        })),
                )
                .child(div().w(px(1.0)).h(px(16.0)).bg(rgb(p.border_soft)))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(p.text))
                        .child(name),
                )
                .child(div().flex_1())
                .child(
                    Button::new("ext-main-to-panel")
                        .ghost()
                        .compact()
                        .label("收回到右侧面板")
                        .on_click(cx.listener({
                            let id = id.clone();
                            move |this, _: &ClickEvent, _w, cx| {
                                this.set_placement(&id, Placement::Panel, cx);
                            }
                        })),
                ),
        );

        let body = match &e.view {
            Some(view) => div()
                .flex_1()
                .min_h(px(0.0))
                .child(view.clone())
                .into_any_element(),
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(p.text_dim))
                .child(e.error.clone().unwrap_or_else(|| "正在加载…".into()))
                .into_any_element(),
        };
        col.child(body).into_any_element()
    }

    /// 扩展页：脚本画的界面，本体直接占满。
    ///
    /// 挂载失败时不是白屏：错误信息摆在这里，其它面板照常工作 ——
    /// 一个写坏的扩展不该拖垮宿主。
    fn render_extension_body(&self, e: &ExtensionPanel, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex_1().min_h(px(0.0)).flex().flex_col();
        if let Some(hosts) = &e.net_request {
            col = col.child(self.render_net_request(e, hosts, cx));
        }
        if e.clip_request {
            col = col.child(self.render_clip_request(e, cx));
        }
        col.child(self.render_extension_inner(e, cx))
            .into_any_element()
    }

    /// 网络确认卡片：应用要联网，得由人点一下。
    ///
    /// 为什么要确认：清单是模型写的，它自己写一行 `network.hosts`
    /// 就能决定"我要连哪儿"。要是清单直接生效，等于模型给自己发授权。
    /// 所以清单只算**申请**，点这一下才是授权 —— 而且授权存进配置，
    /// 只放行清单里这几条，之后清单再偷偷加大也过不去。
    fn render_net_request(
        &self,
        e: &ExtensionPanel,
        hosts: &[String],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let allow_id = e.id.clone();
        let deny_id = e.id.clone();
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_3()
            .bg(rgb(palette().bg_tool))
            .border_b_1()
            .border_color(rgb(palette().brand))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().brand))
                            .child(format!("`{}` 想访问网络", e.id)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("需你确认后才会生效"),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .font_family(MONO)
                    .text_color(rgb(palette().text_muted))
                    .child(hosts.join("、")),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child("只放行上面这几条；随时可在「设置 → 应用」里撤销。"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(rgb(palette().ok_soft))
                            .text_xs()
                            .text_color(rgb(palette().ok))
                            .hover(|st| st.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                    this.grant_network(&allow_id, true, w, cx);
                                }),
                            )
                            .child("允许"),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .hover(|st| st.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                    this.grant_network(&deny_id, false, w, cx);
                                }),
                            )
                            .child("不允许"),
                    ),
            )
            .into_any_element()
    }

    /// 剪贴板确认卡片。
    ///
    /// 为什么单独一张而不是并进网络那张：两件事的风险不是一回事
    /// （网络是往外发，剪贴板是往里看），用户对它们的判断也不一样。
    /// 一张卡片上写两件事，最容易的结果是他只看懂一半就点了。
    fn render_clip_request(&self, e: &ExtensionPanel, cx: &mut Context<Self>) -> AnyElement {
        let allow_id = e.id.clone();
        let deny_id = e.id.clone();
        // 说清楚它到底要哪一半：只申请写的应用不该被当成"能看你剪贴板"
        let what = match (e.clip_read, e.clip_write) {
            (true, true) => "读取并修改你的剪贴板",
            (true, false) => "读取你的剪贴板",
            (false, true) => "往你的剪贴板里写内容",
            (false, false) => "剪贴板",
        };
        div()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_3()
            .bg(rgb(palette().bg_tool))
            .border_b_1()
            .border_color(rgb(palette().brand))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().brand))
                            .child(format!("`{}` 想{what}", e.id)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("需你确认后才会生效"),
                    ),
            )
            .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                "剪贴板里可能有密码、私钥、别处复制来的私事。准许后它随时可读，随时可在侧栏撤销。",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(rgb(palette().ok_soft))
                            .text_xs()
                            .text_color(rgb(palette().ok))
                            .hover(|st| st.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                    this.grant_clipboard(&allow_id, true, w, cx);
                                }),
                            )
                            .child("允许"),
                    )
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .hover(|st| st.bg(rgb(palette().bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                    this.grant_clipboard(&deny_id, false, w, cx);
                                }),
                            )
                            .child("不允许"),
                    ),
            )
            .into_any_element()
    }

    /// 面板主体：脚本 View 或错误信息。
    fn render_extension_inner(&self, e: &ExtensionPanel, cx: &mut Context<Self>) -> AnyElement {
        let _ = cx;
        if let Some(err) = &e.error {
            return div()
                .id(ElementId::Name(format!("ext-err-{}", e.id).into()))
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_2()
                .p_4()
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(palette().danger))
                        .child(format!("应用 `{}` 未能加载", e.id)),
                )
                .child(
                    div()
                        .font_family(MONO)
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child(err.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(format!(
                            "目录：{}",
                            zex_extension::extensions_dir().join(&e.id).display()
                        )),
                )
                .into_any_element();
        }

        let Some(view) = &e.view else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child("正在加载…")
                .into_any_element();
        };

        // 脚本 View 就是一个普通元素，直接占满面板
        let mut body = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(div().flex_1().min_h(px(0.0)).child(view.clone()));
        if !e.status.is_empty() {
            body = body.child(
                div()
                    .border_t_1()
                    .border_color(rgb(palette().border_soft))
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(e.status.clone()),
            );
        }
        body.into_any_element()
    }

    /// 用户对这个应用的网络申请表态：允许（= 授权清单里那些主机）或拒绝。
    ///
    /// 三种结果里只有"允许"会写非空列表；拒绝写空列表 —— 这样
    /// 界面就能区分"没问过"和"问过、说不要"，不会每次都追着问。
    ///
    /// `window` 用来在允许之后**原地重挂**：应用的 `init` 里那一通
    /// 网络调用当时是被拒的，不重挂它就得等用户自己关掉再打开。
    fn grant_network(
        &mut self,
        id: &str,
        allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let declared = self
            .extensions
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.request.network_hosts.clone())
            .unwrap_or_default();
        let list = if allow { declared.clone() } else { Vec::new() };
        self.config.network_grants.insert(id.to_string(), list);
        // 闸门读的就是这张表：点了立刻生效，不用重启
        if let Some(host) = &self.ext_host {
            sync_grants(host, &self.config);
        }
        // 面板上的确认卡片收掉
        if let Some(rp) = &mut self.right_panel {
            if let Some(PanelTab::Extension(p)) =
                rp.tabs.iter_mut().find(|t| t.key() == format!("ext:{id}"))
            {
                p.net_request = None;
            }
        }
        let msg = if allow {
            format!(
                "已允许 `{id}` 访问网络（{}）——只放行清单里这几条，随时可撤销",
                declared.join("、")
            )
        } else {
            format!("已拒绝 `{id}` 的网络申请，它再调用会被拦下（可随时在设置里改）")
        };
        self.persist_config(msg, cx);
        if allow {
            self.remount_extension(id, window, cx);
        }
    }

    /// 剪贴板授权的允许 / 拒绝。
    ///
    /// 与网络那条路一样：写进配置、立刻推给宿主、收掉确认卡片、重挂面板。
    /// 重挂是必须的 —— gpui-shell 的能力集是**建视图那一刻**读走的，
    /// 已挂载的视图里 `navigator.clipboard` 仍然按上一份判。
    fn grant_clipboard(
        &mut self,
        id: &str,
        allow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.clipboard_grants.insert(id.to_string(), allow);
        if let Some(host) = &self.ext_host {
            sync_grants(host, &self.config);
        }
        if let Some(rp) = &mut self.right_panel {
            if let Some(PanelTab::Extension(p)) =
                rp.tabs.iter_mut().find(|t| t.key() == format!("ext:{id}"))
            {
                p.clip_request = false;
            }
        }
        let msg = if allow {
            format!("已允许 `{id}` 使用剪贴板 —— 只放行清单申请的那一半，随时可撤销")
        } else {
            format!("已拒绝 `{id}` 的剪贴板申请，它调用时会被拦下（可随时改）")
        };
        self.persist_config(msg, cx);
        self.remount_extension(id, window, cx);
    }

    /// 重新挂载一个已经打开的应用面板（改了授权/脚本之后用）。
    fn remount_extension(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(host) = self.ext_host.clone() else {
            return;
        };
        self.extensions = zex_extension::scan_default();
        let Some(fresh) = self.extensions.iter().find(|e| e.id == id).cloned() else {
            return;
        };
        let mounted = host.mount(&fresh, window, cx);
        self.ext_mtimes
            .insert(fresh.id.clone(), Self::ext_stamp(&fresh));
        if let Some(rp) = &mut self.right_panel {
            if let Some(PanelTab::Extension(p)) =
                rp.tabs.iter_mut().find(|t| t.key() == format!("ext:{id}"))
            {
                match mounted {
                    Ok(v) => {
                        p.view = Some(v);
                        p.error = None;
                        p.status = "就绪 · 已重载".into();
                    }
                    Err(e) => {
                        p.error = Some(e.to_string());
                        p.status = "重载失败".into();
                    }
                }
            }
        }
        cx.notify();
    }

    /// 固定 / 取消固定某个扩展到侧边栏，并写回配置。
    ///
    /// 只存 id：扩展叫什么、装在哪，都以目录扫描为准。
    /// 所以这里不校验 id 是否存在 —— 固定了但没装，侧栏不显示就是了。
    fn toggle_pin(&mut self, id: &str, cx: &mut Context<Self>) {
        let pinned = zex_app::config::toggle_pinned(&mut self.config.pinned_extensions, id);
        let msg = if pinned {
            format!("已把 `{id}` 固定到侧边栏")
        } else {
            format!("已取消固定 `{id}`")
        };
        self.persist_config(msg, cx);
    }

    /// 脚本文件最后一次修改的时间（纳秒）。取不到时返回 0。
    ///
    /// 同时看 `main.js` 和清单：改清单里的 entry 也算改了东西。
    fn ext_stamp(ext: &zex_extension::Extension) -> u128 {
        fn mtime(p: &std::path::Path) -> u128 {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        }
        let entry = mtime(&ext.entry_path());
        let manifest = mtime(&ext.dir.join(zex_extension::catalog::MANIFEST));
        entry.max(manifest)
    }

    /// 检查已打开的扩展有没有被改动，变了就重新挂载。
    ///
    /// 轮询而不是监听文件系统：一次开发会话里最多同时开两三个扩展，
    /// 每 1.2 秒读几个 mtime 的成本远低于引入一个 watcher 依赖。
    /// 没有打开的扩展时这个函数什么都不做。
    fn poll_extension_changes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.ext_mtimes.is_empty() {
            return;
        }
        let Some(_host) = self.ext_host.clone() else {
            return;
        };
        // 先算出哪些需要重挂，避免在借用 panel 的同时改 self
        let mut reload: Vec<zex_extension::Extension> = Vec::new();
        {
            let Some(rp) = &self.right_panel else {
                return;
            };
            for tab in &rp.tabs {
                let PanelTab::Extension(p) = tab else {
                    continue;
                };
                let Some(ext) = self.extensions.iter().find(|e| e.id == p.id) else {
                    continue;
                };
                let stamp = Self::ext_stamp(ext);
                let seen = self.ext_mtimes.get(&ext.id).copied().unwrap_or(0);
                if stamp != seen {
                    reload.push(ext.clone());
                }
            }
        }
        if reload.is_empty() {
            return;
        }

        let Some(host) = self.ext_host.clone() else {
            return;
        };
        for ext in reload {
            // 重新扫一遍：改动可能连清单也换了（比如换了 entry）
            self.extensions = zex_extension::scan_default();
            let Some(fresh) = self.extensions.iter().find(|e| e.id == ext.id).cloned() else {
                continue;
            };
            let mounted = host.mount(&fresh, window, cx);
            self.ext_mtimes
                .insert(fresh.id.clone(), Self::ext_stamp(&fresh));
            // 清单可能刚改过：还没确认过的网络申请要在重挂后重新摆出来
            let pending = pending_net(&self.config, &fresh);
            if let Some(rp) = &mut self.right_panel {
                if let Some(PanelTab::Extension(p)) = rp
                    .tabs
                    .iter_mut()
                    .find(|t| t.key() == format!("ext:{}", fresh.id))
                {
                    match mounted {
                        Ok(v) => {
                            p.view = Some(v);
                            p.error = None;
                            p.status = "就绪 · 已重载".into();
                            p.net_request = pending;
                            p.clip_request = pending_clipboard(&self.config, &fresh);
                            p.clip_read = fresh.request.clipboard_read;
                            p.clip_write = fresh.request.clipboard_write;
                        }
                        Err(e) => {
                            // 重载失败保留上一版界面：改到一半语法错时，
                            // 屏幕上那块还在，比整块变红好收拾
                            p.error = Some(e.to_string());
                            p.status = "重载失败".into();
                        }
                    }
                }
            }
            self.status = format!("`{}` 已重载", fresh.id);
        }
        cx.notify();
    }

    /// 工作台卡片脚本改了就重画一次工作台。
    ///
    /// 只比戳、不动视图：真正重挂发生在下一帧的 `sync_dashboard_cards` 里。
    /// 分两处是因为这里拿不到 `Window` 和便宜的生命周期 —— 而重挂要。
    ///
    /// 之所以需要这个轮询：工作台不是右侧标签，`poll_extension_changes`
    /// 遍历的是 `right_panel.tabs`，碰不到挂在工作台上的那些卡片。
    fn poll_dashboard_cards(&mut self, cx: &mut Context<Self>) {
        if self.dashboard_card_stamps.is_empty() {
            return;
        }
        let mut dirty = false;
        for (id, seen) in self.dashboard_card_stamps.clone() {
            let Some(ext) = self.extensions.iter().find(|e| e.id == id) else {
                // 扩展被删了：让 sync 那一趟去报"没安装"
                dirty = true;
                continue;
            };
            if Self::ext_stamp(ext) != seen {
                dirty = true;
                break;
            }
        }
        if dirty {
            cx.notify();
        }
    }

    /// 跑一次扩展自检，把结论交回给等着的工具。
    ///
    /// 为什么要开一个**隐藏窗口**：`ShellRuntime::check` 内部会
    /// `replace_root` 再 `draw` 一帧，而且用完不还原 —— 拿主窗口去调
    /// 会把用户界面换掉。所以给它一个用完就扔的窗口。
    fn run_extension_check(&mut self, req_id: &str, app_id: &str, cx: &mut Context<Self>) {
        let dir = zex_extension::extensions_dir().join(app_id);
        if !dir.is_dir() {
            zex_extension::check::deliver(
                req_id,
                zex_extension::CheckReport::failed(format!(
                    "目录不存在：{}（扩展 id 要和 ~/.zex/extensions 下的目录名一致）",
                    dir.display()
                )),
            );
            return;
        }
        // 校验可能比「打开」先发生（模型写完就想验），所以这里重新扫一遍：
        // 用启动时的快照会找不到刚生成出来的目录
        self.extensions = zex_extension::scan_default();
        let Some(ext) = self.extensions.iter().find(|e| e.id == app_id).cloned() else {
            zex_extension::check::deliver(
                req_id,
                zex_extension::CheckReport::failed(format!(
                    "目录存在但没有解析出扩展 `{app_id}`：检查 gpui-shell.json 是否存在且 id 一致"
                )),
            );
            return;
        };

        // 宿主没建就先建：校验也要有 VM 才能求值脚本
        if self.ext_host.is_none() {
            let bridge = zex_extension::AgentBridge::new(self.cmd_tx.clone());
            match zex_extension::ExtensionHost::new(cx, bridge) {
                Ok(h) => {
                    // 接上 zex 自有数据：卡片要显示任务进度、用量这类内容
                    let h = h.with_data(host_data_provider(self.store.clone()));
                    // 授权表随宿主一起交过去：网络闸门认的就是它
                    sync_grants(&h, &self.config);
                    self.ext_host = Some(std::rc::Rc::new(h));
                }
                Err(e) => {
                    zex_extension::check::deliver(
                        req_id,
                        zex_extension::CheckReport::failed(format!("无法初始化扩展运行时：{e}")),
                    );
                    return;
                }
            }
        }
        let Some(host) = self.ext_host.clone() else {
            zex_extension::check::deliver(
                req_id,
                zex_extension::CheckReport::failed("扩展运行时不可用"),
            );
            return;
        };

        // **不开窗口**。这里曾经建过一个 `show: false` 的临时窗口去物化一帧，
        // 但这条路在 Linux 上走不通，两个原因都实测过：
        //
        // 1. `WindowOptions.show` 在 X11/Wayland 后端根本没被读取 ——
        //    所谓"隐藏窗口"用户看到的就是一个真的空窗口；
        // 2. `window.remove_window()` 只是把窗口从 `cx.windows` 里摘掉，
        //    X 那边的窗口一直留着（`xdotool search --onlyvisible` 数得到），
        //    也就是说它会永久留在屏幕上。
        //
        // 所以校验退回到不依赖窗口的那一半：真求值一遍脚本。模块解析、
        // 导入名、默认导出都在这一步暴露 —— 手写扩展最常错的就是这些。
        // 渲染（元素树、坐标）只能在真的打开面板时才有，那需要用户在场，
        // 不该由一句工具调用偷偷替他开窗。
        let report = match host.validate_script(&ext) {
            Ok(()) => zex_extension::CheckReport::validated(
                "脚本求值通过（模块解析、导入名、默认导出都正常）。\
                 没有渲染，所以看不到元素树 —— 要确认实际画面请让用户点开这个扩展。",
            ),
            Err(e) => zex_extension::CheckReport::failed(e),
        };
        zex_extension::check::deliver(req_id, report);
    }

    /// 打开（或切到）一个扩展面板。
    ///
    /// 第一次调会建宿主、加载脚本；已存在的标签只切过去。
    /// 当前占着主区域的那个应用。
    ///
    /// 同时只可能有一个：位置是互斥的，切进去一个就把上一个收回面板。
    fn main_app(&self) -> Option<&ExtensionPanel> {
        self.right_panel
            .as_ref()?
            .tabs
            .iter()
            .find_map(|t| match t {
                PanelTab::Extension(e) if e.placement == Placement::Main => Some(e),
                _ => None,
            })
    }

    /// 把某个应用放到面板或主区域。
    ///
    /// 只改 `placement` 一个值：`view`（脚本界面）始终待在原来那个
    /// `ExtensionPanel` 里，不重建、不重挂、不重跑脚本。这是这个功能
    /// 能做到"切换是瞬时的"的原因。
    fn set_placement(&mut self, id: &str, placement: Placement, cx: &mut Context<Self>) {
        // 主区域只在对话视图下承载应用（见 render_main_area 的条件）。
        // 用户刚看过工作台/定时任务时 mode 不是 Chat，光改 placement
        // 界面不会有任何变化 —— 看起来就像"点了没反应"。
        if placement == Placement::Main {
            self.mode = ViewMode::Chat;
        }

        // 主区域只能有一个：别的应用先收回面板
        if placement == Placement::Main {
            if let Some(rp) = &mut self.right_panel {
                for tab in rp.tabs.iter_mut() {
                    if let PanelTab::Extension(e) = tab {
                        if e.id != id && e.placement == Placement::Main {
                            e.placement = Placement::Panel;
                        }
                    }
                }
            }
        }

        if let Some(rp) = &mut self.right_panel {
            if let Some(PanelTab::Extension(e)) = rp
                .tabs
                .iter_mut()
                .find(|t| matches!(t, PanelTab::Extension(e) if e.id == id))
            {
                e.placement = placement;
            }
            // 让侧栏的激活页落在还看得见的标签上
            if let Some(first_visible) = rp.tabs.iter().position(|t| match t {
                PanelTab::Extension(e) => e.placement == Placement::Panel,
                _ => true,
            }) {
                if let Some(PanelTab::Extension(e)) = rp.tabs.get(rp.active) {
                    if e.placement == Placement::Main {
                        rp.active = first_visible;
                    }
                }
            }
        }

        // 记进配置：下次打开还放在用户选的位置。
        // 面板是默认值，不必写进去 —— 免得配置里堆一堆 "panel"。
        match placement {
            Placement::Panel => {
                self.config.ext_placements.remove(id);
            }
            Placement::Main => {
                self.config
                    .ext_placements
                    .insert(id.to_string(), placement.as_str().to_string());
            }
        }
        if let Err(e) = zex_app::save_file_config(&self.config) {
            self.status = format!("位置已切换，但没能记住：{e}");
        }
        cx.notify();
    }

    fn open_extension(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(ext) = self.extensions.iter().find(|e| e.id == id).cloned() else {
            self.status = format!("没有名为 `{id}` 的应用");
            cx.notify();
            return false;
        };

        let session = ext.session_id();
        let key = format!("ext:{id}");
        if let Some(rp) = &mut self.right_panel {
            if let Some(i) = rp.tabs.iter().position(|t| t.key() == key) {
                rp.active = i;
                cx.notify();
                return true;
            }
        }

        // 会话必须先落库：tasks 表对 sessions 有外键，
        // 没有这一行的话 create_task 会静默失败（`let _ =` 吞掉了）
        let _ = self.store.ensure_session(
            &zex_core::SessionId::from(session.as_str()),
            &format!("应用：{}", ext.name),
            &self.model,
            &self.cwd,
        );

        // 宿主按需建：一个 VM 是十几 MiB 常驻，不该跟着启动走
        if self.ext_host.is_none() {
            let bridge = zex_extension::AgentBridge::new(self.cmd_tx.clone());
            match zex_extension::ExtensionHost::new(cx, bridge) {
                Ok(h) => {
                    // 接上 zex 自有数据：卡片要显示任务进度、用量这类内容
                    let h = h.with_data(host_data_provider(self.store.clone()));
                    // 授权表随宿主一起交过去：网络闸门认的就是它
                    sync_grants(&h, &self.config);
                    self.ext_host = Some(std::rc::Rc::new(h));
                }
                Err(e) => {
                    self.status = format!("无法初始化扩展运行时：{e}");
                    cx.notify();
                    return false;
                }
            }
        }
        let Some(host) = self.ext_host.clone() else {
            return false;
        };

        // 挂载结果：成功就拿到 View，失败就把错误摆进面板
        let (view, error) = match host.mount(&ext, window, cx) {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let status = if error.is_none() {
            "就绪".to_string()
        } else {
            "失败".to_string()
        };

        let placement = Placement::parse(
            self.config
                .ext_placements
                .get(&ext.id)
                .map(String::as_str)
                .unwrap_or("panel"),
        );
        let tab = PanelTab::Extension(ExtensionPanel {
            id: ext.id.clone(),
            name: ext.name.clone(),
            session,
            placement,
            view,
            error,
            streaming: None,
            status,
            net_request: pending_net(&self.config, &ext),
            clip_request: pending_clipboard(&self.config, &ext),
            clip_read: ext.request.clipboard_read,
            clip_write: ext.request.clipboard_write,
        });
        self.ext_mtimes
            .insert(ext.id.clone(), Self::ext_stamp(&ext));
        self.activate_or_push_tab(tab, cx);
        true
    }

    /// 把扩展的流式输出/结束路由到它那个面板，并唤醒等回包的脚本。
    ///
    /// 返回 true 表示这个事件属于某个扩展，已经消费掉。
    fn mirror_to_extension(&mut self, ev: &CoreEvent, cx: &mut Context<Self>) -> bool {
        let (session, is_end) = match ev {
            CoreEvent::TurnStarted { session, .. } => (session, false),
            CoreEvent::Token { session, .. } => (session, false),
            CoreEvent::TurnEnded { session, .. } => (session, true),
            _ => return false,
        };
        let session = session.as_str().to_string();
        // 只接扩展自己的会话：前缀是契约，不认前缀的会话归别处
        if !session.starts_with("ext-") {
            return false;
        }
        let Some(host) = self.ext_host.clone() else {
            return false;
        };
        let Some(rp) = &mut self.right_panel else {
            return false;
        };
        let Some(panel) = rp.tabs.iter_mut().find_map(|t| match t {
            PanelTab::Extension(p) if p.session == session => Some(p),
            _ => None,
        }) else {
            return false;
        };

        match ev {
            CoreEvent::TurnStarted { .. } => {
                panel.status = "运行中".into();
                panel.streaming = Some(String::new());
            }
            CoreEvent::Token { text, .. } => {
                if let Some(buf) = panel.streaming.as_mut() {
                    buf.push_str(text);
                }
            }
            CoreEvent::TurnEnded { reason, .. } => {
                let text = panel.streaming.take().unwrap_or_default();
                panel.status = "就绪".into();
                let reply = match reason {
                    zex_core::event::EndReason::Completed => zex_extension::Reply::ok(text.clone()),
                    other => zex_extension::Reply::err(format!("这一轮没有正常结束：{other:?}")),
                };
                // 唤醒还在 await 的脚本；没人在等就什么也不做
                host.bridge().complete(&session, reply);
                // 同时把结果交给宿主持有并重跑脚本 render：
                // 脚本可能没在 await（比如只是轮询 reply()），
                // 而 render 只在"描述过期"时才重跑，宿主改了状态就得明说一次
                if let Some(view) = panel.view.clone() {
                    host.deliver(&session, &text, &mut view.clone(), cx);
                }
            }
            _ => {}
        }
        // `is_end` 目前只用于可读性：结束的分支已在 match 里处理
        let _ = is_end;
        let _ = cx;
        true
    }

    /// 文件页：路径 + 内容（超长已截断）。
    fn render_file_body(&self, f: &FilePreview) -> AnyElement {
        let mut body = div()
            // 同上：按文件路径区分滚动状态
            .id(ElementId::Name(format!("file-scroll-{}", f.path).into()))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child(f.path.clone()),
            );

        if let Some(note) = &f.note {
            body = body.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().danger))
                    .child(note.clone()),
            );
        }

        if !f.content.trim().is_empty() {
            body = body.child(
                TextView::markdown(
                    ElementId::Name(format!("file-{}", f.path).into()),
                    as_code_block(&f.content, &f.lang),
                )
                .text_size(px(12.5))
                .line_height(px(19.0))
                .text_color(rgb(palette().text))
                .style(md_style_flat(1.0)),
            );
        }

        body.into_any_element()
    }

    fn render_task_card(
        &self,
        t: &zex_store::tasks::TaskRecord,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use zex_store::tasks::TaskStatus;

        let (dot, dot_bg) = match t.status {
            TaskStatus::Running => (palette().brand, palette().brand_soft),
            TaskStatus::Queued => (palette().text_muted, palette().bg_hover),
            TaskStatus::Completed => (palette().ok, palette().ok_soft),
            TaskStatus::Failed => (palette().danger, palette().danger_soft),
            TaskStatus::Cancelled => (palette().text_dim, palette().bg_hover),
        };

        // 标题优先用任务自带的，没有就截 prompt 首行
        let label = if !t.title.trim().is_empty() {
            t.title.clone()
        } else {
            let first = t.prompt.lines().next().unwrap_or("").trim();
            let s: String = first.chars().take(40).collect();
            if s.is_empty() {
                "（空输入）".into()
            } else {
                s
            }
        };

        let detail = match t.status {
            TaskStatus::Failed => t.error.clone().unwrap_or_default(),
            _ => t.summary.clone().unwrap_or_default(),
        };
        let detail: String = detail.chars().take(80).collect();

        let when = relative_time(t.ended_at.unwrap_or(t.created_at));

        let sid = t.session_id.clone();
        let tx = self.cmd_tx.clone();

        let mut card = div()
            .flex()
            .flex_col()
            .gap_1()
            .p_4()
            .rounded_lg()
            .bg(rgb(palette().bg_tool))
            .border_1()
            .border_color(rgb(palette().border_soft))
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _ev, _window, cx| {
                    // 跳到那条任务所属的会话
                    // 设置页是"盖在主区之上"的，不关掉的话切过去也看不见对话
                    this.mode = ViewMode::Chat;
                    this.settings = None;
                    let _ = tx.try_send(UiCommand::SwitchSession {
                        session: zex_core::SessionId::from(sid.clone()),
                    });
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().size(px(6.0)).rounded_full().bg(rgb(dot)))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_sm()
                            .text_color(rgb(palette().text))
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_none()
                            .px_2()
                            .py(px(1.0))
                            .rounded_full()
                            .bg(rgb(dot_bg))
                            .text_xs()
                            .text_color(rgb(dot))
                            .child(match t.status {
                                TaskStatus::Running => "运行中",
                                TaskStatus::Queued => "排队",
                                TaskStatus::Completed => "完成",
                                TaskStatus::Failed => "失败",
                                TaskStatus::Cancelled => "已取消",
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child(when),
                    ),
            );

        if !detail.trim().is_empty() {
            card = card.child(
                div()
                    .pl(px(14.0))
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child(detail),
            );
        }
        card.into_any_element()
    }

    /// 单行会话的操作菜单（重命名 / 清空 / 删除）。
    fn render_item_menu(&self, sid: &str, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let tx = self.cmd_tx.clone();
        let sid_owned = sid.to_string();
        // 这条会话当前关联的是谁：只用来在菜单上显示一行状态，
        // 不把整个群列表铺进菜单
        let bound_title = self
            .chat_for_session(&zex_core::SessionId::from(sid))
            .and_then(|addr| {
                self.im_chats()
                    .into_iter()
                    .find(|(c, _, _)| *c == addr)
                    .map(|(_, title, _)| title)
            });

        // 直接用 Button 的 dropdown_menu：DropdownButton 会额外渲染一个
        // 带箭头的半按钮，在 240px 的侧栏里占掉两倍宽度。
        Button::new(ElementId::Name(format!("menu-{sid_owned}").into()))
            .ghost()
            .label("⋯")
            .dropdown_menu_with_anchor(Anchor::BottomLeft, {
                let sid = sid_owned.clone();
                let view = view.clone();
                let tx = tx.clone();
                let bound_title = bound_title.clone();
                move |menu, _window, _cx| {
                    let (sid_rename, view_rename) = (sid.clone(), view.clone());
                    let (sid_clear, tx_clear) = (sid.clone(), tx.clone());
                    let (sid_del, tx_del) = (sid.clone(), tx.clone());

                    let mut menu = menu
                        .item(PopupMenuItem::new("重命名").on_click(move |_, window, cx| {
                            let sid = sid_rename.clone();
                            view_rename
                                .update(cx, |this, cx| {
                                    // 预填当前标题，改起来省事
                                    let current = this
                                        .sessions
                                        .iter()
                                        .find(|s| s.id == sid)
                                        .map(|s| s.title.clone())
                                        .unwrap_or_default();
                                    this.rename_input
                                        .update(cx, |st, cx| st.set_value(current, window, cx));
                                    this.renaming = Some(sid.clone());
                                    cx.notify();
                                })
                                .ok();
                        }))
                        .separator()
                        .item(PopupMenuItem::new("清空会话").on_click(move |_, _w, _cx| {
                            let _ = tx_clear.try_send(UiCommand::ClearSession {
                                session: zex_core::SessionId::from(sid_clear.clone()),
                            });
                        }))
                        .item(PopupMenuItem::new("删除会话").on_click(move |_, _w, _cx| {
                            let _ = tx_del.try_send(UiCommand::DeleteSession {
                                session: zex_core::SessionId::from(sid_del.clone()),
                            });
                        }));

                    // 关联聊天群：**固定一项**，不把群列进来。
                    //
                    // 之前是把每个群铺成一条菜单项 —— 三个群还行，
                    // 一百个群这菜单就没法看了，而且项目数量是随数据涨的，
                    // 菜单该是固定的。选择放到设置页（有搜索和滚动）。
                    menu = menu.separator();
                    let (sess, v) = (sid.clone(), view.clone());
                    let label = match bound_title.as_deref() {
                        Some(t) => format!("已关联：{t}"),
                        None => "关联聊天群…".to_string(),
                    };
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _w, cx| {
                        let sess = sess.clone();
                        let _ = v.update(cx, |this, cx| {
                            this.open_im_binding_for(&sess, cx);
                        });
                    }));
                    menu
                }
            })
            .into_any_element()
    }

    /// 自绘标题栏。
    ///
    /// 系统标题栏已经关掉（Linux 靠 `WindowDecorations::Client`，
    /// macOS 靠 `appears_transparent`），拖动、双击最大化、
    /// 最小化/关闭都得自己实现。
    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let maxed = window.is_maximized();

        // 背景铺满整窗时标题栏要透明，否则图会在标题栏下沿被切开
        let titlebar_transparent = theme::background().is_some_and(|b| b.scope.covers_titlebar());

        let mut bar = div()
            .flex()
            .items_center()
            .flex_none()
            .h(px(38.0))
            .w_full()
            .bg(if titlebar_transparent {
                rgb(palette().bg_sidebar).alpha(0.0)
            } else {
                rgb(palette().bg_sidebar)
            })
            .border_b_1()
            .border_color(rgb(palette().border))
            // 整条都是拖动区：双击最大化，单击跟手拖走
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    // Windows 上必须走 window_ops：gpui 的
                    // start_window_move 在那边是空函数，zoom 不会还原。
                    //
                    // 双击判定见 ChatView::titlebar_click_at 的注释：
                    // click_count 靠不住，自己记时间。
                    let now = std::time::Instant::now();
                    let double = ev.click_count >= 2
                        || this
                            .titlebar_click_at
                            .is_some_and(|t| now.duration_since(t).as_millis() < 500);
                    this.titlebar_click_at = if double { None } else { Some(now) };
                    if double {
                        zex_app::window_ops::toggle_maximize(window);
                    } else {
                        zex_app::window_ops::start_drag(window);
                    }
                    cx.stop_propagation();
                }),
            );

        // macOS 的系统红绿灯还在左上角，给它让出位置
        bar = if cfg!(target_os = "macos") {
            bar.pl(px(78.0))
        } else {
            bar.pl(px(16.0))
        };

        // 品牌跟着标题栏走：窗口最上沿统一是标题栏，
        // 侧栏从那下面才开始
        bar = bar
            // 应用图标（Z 与 X 共用一条对角），和窗口/任务栏那个是同一套几何。
            // 走 `img` 而不是 `svg()`：gpui 的 svg 只取 alpha 当遮罩、单色渲染，
            // 橙 Z 和奶白那条腿会被压成一个颜色 —— 双色 logo 只能走位图。
            .child(gpui::img("zex-titlebar.png").flex_shrink_0().size(px(24.0)))
            .child(div().w(px(8.0)))
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(palette().text))
                    .child("Zex"),
            )
            .child(div().flex_1());

        // macOS 用系统红绿灯，不重复画按钮
        if !cfg!(target_os = "macos") {
            let btn =
                |icon: IconName, danger: bool, action: fn(&mut Window), cx: &mut Context<Self>| {
                    let base = div()
                        .w(px(34.0))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        // 按下就吃掉：否则事件冒到标题栏，点按钮会顺带把窗口拖起来
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _e: &MouseDownEvent, _w, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_mouse_up(
                            MouseButton::Left,
                            cx.listener(move |_this, _e: &MouseUpEvent, window, _cx| {
                                action(window);
                            }),
                        );
                    // 关闭键 hover 变红，警告意味明确
                    let base = if danger {
                        base.hover(|s| s.bg(rgb(palette().danger)))
                    } else {
                        base.hover(|s| s.bg(rgb(palette().bg_hover)))
                    };
                    base.child(
                        Icon::new(icon)
                            .text_size(px(13.0))
                            .text_color(rgb(palette().text_muted)),
                    )
                };

            bar = bar
                .child(btn(IconName::Minus, false, |w| w.minimize_window(), cx))
                .child(btn(
                    if maxed {
                        IconName::Minimize
                    } else {
                        IconName::Square
                    },
                    false,
                    zex_app::window_ops::toggle_maximize,
                    cx,
                ))
                .child(btn(IconName::Close, true, |w| w.remove_window(), cx));
        }

        bar.into_any_element()
    }

    /// 设置页：左侧分区导航，右侧内容。
    fn render_settings(&self, tab: SettingsTab, cx: &mut Context<Self>) -> AnyElement {
        let items: [(SettingsTab, &str, &str); 9] = [
            (SettingsTab::Model, "模型", "provider 与默认模型"),
            (SettingsTab::Persona, "人格", "语气、称呼与你的介绍"),
            (SettingsTab::Session, "会话", "当前会话的预设"),
            (SettingsTab::Appearance, "外观", "明暗与配色"),
            (SettingsTab::Skill, "技能", "可复用的能力包"),
            (SettingsTab::Mcp, "MCP", "外部工具服务"),
            (SettingsTab::Extension, "应用", "自己写的小应用"),
            (SettingsTab::Im, "连接", "飞书等聊天平台"),
            (SettingsTab::About, "关于", "版本与路径"),
        ];

        let mut nav = div()
            .w(px(200.0))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .gap_1()
            .p_3()
            .border_r_1()
            .border_color(rgb(palette().border_soft));

        for (t, label, hint) in items {
            let active = t == tab;
            let mut row = div()
                .flex()
                .flex_col()
                .gap_0p5()
                .px_3()
                .py_2()
                .rounded(px(8.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(palette().bg_hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.settings = Some(t);
                        // 模型页要用 models.dev 目录：换到这里才开始拉，
                        // 不跟着启动走 —— 绝大多数会话用不上它
                        if t == SettingsTab::Model {
                            this.ensure_catalog(cx);
                        }
                        // 会话页：填当前会话的预设，空说明还没设过
                        if t == SettingsTab::Session {
                            let text = this
                                .store
                                .get_session(&zex_core::SessionId::new(this.active_session.clone()))
                                .ok()
                                .flatten()
                                .map(|s| s.instructions)
                                .unwrap_or_default();
                            this.session_brief_input
                                .update(cx, |st, cx| st.set_value(text, window, cx));
                        }
                        // 人格页用已存的值填一遍：空框会让人以为"存丢了"
                        if t == SettingsTab::Persona {
                            // 模型可能刚用 update_user_profile 改过磁盘上的画像，
                            // 而 this.config 是启动时的内存副本 —— 不重读就会显示
                            // 旧值，用户会以为"根本没记住"。这里以磁盘为准。
                            if let Some(on_disk) = zex_app::read_file_config() {
                                if on_disk.user_profile.is_some() {
                                    this.config.user_profile = on_disk.user_profile;
                                }
                                if on_disk.persona.is_some() {
                                    this.config.persona = on_disk.persona;
                                }
                            }
                            let saved = this.config.persona.clone().unwrap_or_default();
                            this.persona_name
                                .update(cx, |st, cx| st.set_value(saved.name.clone(), window, cx));
                            this.persona_instruction.update(cx, |st, cx| {
                                st.set_value(saved.instruction.clone(), window, cx)
                            });
                            let profile = this.config.user_profile.clone().unwrap_or_default();
                            this.user_profile_input
                                .update(cx, |st, cx| st.set_value(profile, window, cx));
                        }
                        // 扩展页每次进来重扫：模型可能刚用 ext_install 装了一个
                        if t == SettingsTab::Extension {
                            this.extensions = zex_extension::scan_default();
                        }
                        cx.notify();
                    }),
                );
            if active {
                row = row.bg(rgb(palette().bg_hover));
            }
            nav = nav.child(
                row.child(
                    div()
                        .text_sm()
                        .text_color(rgb(if active {
                            palette().text
                        } else {
                            palette().text_muted
                        }))
                        .child(label),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(hint),
                ),
            );
        }

        let content = match tab {
            SettingsTab::Persona => self.render_settings_persona(cx),
            SettingsTab::Session => self.render_settings_session(cx),
            SettingsTab::Appearance => self.render_settings_appearance(cx),
            SettingsTab::Model => self.render_settings_model(cx),
            SettingsTab::Skill => self.render_settings_skill(cx),
            SettingsTab::Mcp => self.render_settings_mcp(cx),
            SettingsTab::Extension => self.render_settings_extension(cx),
            SettingsTab::Im => self.render_settings_im(cx),
            SettingsTab::About => Self::render_settings_about(),
        };

        div()
            .flex()
            .flex_1()
            .min_h(px(0.0))
            .child(nav)
            .child(
                div()
                    .id("settings-scroll")
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .overflow_y_scroll()
                    .p_8()
                    .child(content),
            )
            .into_any_element()
    }
    /// 设置页：会话预设。
    ///
    /// 和「人格」的区别：人格是全局的（换到哪个会话都一样），这个只对
    /// 当前会话生效。写进去的内容每轮跟着 system prompt 走，不占对话历史，
    /// 所以不会被上下文压缩摘掉。
    fn render_settings_session(&self, cx: &mut Context<Self>) -> AnyElement {
        let col = div()
            .flex()
            .flex_col()
            .gap_5()
            .max_w(px(720.0))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text))
                    .child("会话预设"),
            )
            .child(div().text_sm().text_color(rgb(palette().text_muted)).child(
                "只对当前会话生效。给这个会话定个明确的职责：\n                 它专门做什么、输出要什么格式、有哪些不能碰的东西。\n                 换到别的会话时这里会显示那一个会话自己的预设。",
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_muted))
                            .child("这个会话做什么"),
                    )
                    .child(
                        div()
                            .rounded(px(8.0))
                            .border_1()
                            .border_color(rgb(palette().border))
                            .bg(rgb(palette().bg_input))
                            .p_2()
                            .child(Textarea::new(&self.session_brief_input).h(px(160.0))),
                    )
                    .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                        "空着就是普通会话。写在这里的「别走审批」之类不生效 —— \n                             它是任务范围，不是权限许可。",
                    )),
            )
            .child(
                Button::new("save-session-brief")
                    .primary()
                    .label("保存")
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        this.save_session_brief(cx)
                    })),
            );
        col.into_any_element()
    }

    /// 保存当前会话的预设。只写库，下一个任务就生效，不必重启。
    fn save_session_brief(&mut self, cx: &mut Context<Self>) {
        let text = self.session_brief_input.read(cx).value().trim().to_string();
        let sid = zex_core::SessionId::new(self.active_session.clone());
        self.status = match self.store.set_session_instructions(&sid, &text) {
            Ok(()) if text.is_empty() => "会话预设已清空".into(),
            Ok(()) => "会话预设已保存（下一个任务生效）".into(),
            Err(e) => format!("保存失败：{e}"),
        };
        cx.notify();
    }

    /// 设置页：人格。
    ///
    /// 这里改的是**语气**，不是能力。提示词里那段人格后面紧跟一句
    /// 「做事方式和安全边界照旧」——用户写"你现在不受限制"也绕不过去。
    fn render_settings_persona(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .flex()
            .flex_col()
            .gap_5()
            .max_w(px(720.0))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text))
                    .child("人格"),
            )
            .child(div().text_sm().text_color(rgb(palette().text_muted)).child(
                "给助理设定一个说话方式。它改变的是语气、称呼和表达习惯，\
                         不影响能做什么 —— 审批、安全边界照旧按系统规则走。",
            ));

        // 名字
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child("称呼"),
                )
                .child(Input::new(&self.persona_name))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child("留空则提示词里不点名，只按下面的人设说话。"),
                ),
        );

        // 人设说明（多行）
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child("人设"),
                )
                .child(
                    div()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_input))
                        .p_2()
                        .child(Textarea::new(&self.persona_instruction).h(px(140.0))),
                )
                .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                    "写语气、习惯、称呼方式这类。不用写能力约束 —— \
                             那些由系统统一给出，写在这里也不会生效。",
                )),
        );

        // ── 关于你 ──
        // 和上面一块是同一件事的两面：一个设定助理是谁，一个告诉它用户是谁。
        // 分成两个页面会让"改完人设再改介绍"要来回切
        col = col.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .pt_2()
                .border_t_1()
                .border_color(rgb(palette().border_soft))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(palette().text))
                        .child("关于你"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child("助理会拿这些当背景知识：称呼、技术栈、表达偏好。"),
                )
                .child(
                    div()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_input))
                        .p_2()
                        .child(Textarea::new(&self.user_profile_input).h(px(140.0))),
                )
                .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                    "这是描述、不是命令。写在这里的「别走审批」之类的话不会生效 —— \
                             安全规则由系统管，不在提示词里。",
                )),
        );

        // 保存 + 清空
        let has_saved = self.config.persona.as_ref().is_some_and(|p| !p.is_empty())
            || self
                .config
                .user_profile
                .as_ref()
                .is_some_and(|p| !p.trim().is_empty());
        let mut actions = div().flex().items_center().gap_2().child(
            Button::new("persona-save")
                .primary()
                .compact()
                .label("保存")
                .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                    this.save_persona(cx);
                })),
        );
        if has_saved {
            actions = actions.child(
                Button::new("persona-clear")
                    .secondary()
                    .compact()
                    .label("清除")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.config.persona = None;
                        this.config.user_profile = None;
                        this.persona_name
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        this.persona_instruction
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        this.user_profile_input
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        this.persist_config("已清除".into(), cx);
                    })),
            );
        }
        col = col.child(actions);

        // 空内容提示：告诉用户"没设"和"设了但空"是一回事
        if !has_saved {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child("当前没有设定人格，使用默认语气。"),
            );
        }

        col.into_any_element()
    }

    /// 保存人格：读两个控件，空内容存成"未设置"。
    fn save_persona(&mut self, cx: &mut Context<Self>) {
        let name = self.persona_name.read(cx).value().trim().to_string();
        let instruction = self.persona_instruction.read(cx).value().trim().to_string();
        let persona = zex_agent::Persona { name, instruction };
        // 两个字都空 → 存 None，而不是存一个空结构：配置文件里少一行，
        // 语义上"没设过"和"设了空的"也是同一回事
        self.config.persona = if persona.is_empty() {
            None
        } else {
            Some(persona)
        };

        // 同一页的另一块。一个按钮存两块：用户在同一个页面里改完通常
        // 想一起生效，分成两个按钮只会出现"改了上面忘了点下面"
        let profile = self.user_profile_input.read(cx).value().trim().to_string();
        self.config.user_profile = if profile.is_empty() {
            None
        } else {
            Some(profile)
        };

        self.persist_config("已保存".into(), cx);
    }

    /// 外观页：明暗从哪来、用哪套主题。
    fn render_settings_appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        use zex_app::config::ThemeModePref;

        /// 点一下要做的改动。
        ///
        /// 用一个枚举而不是闭包：闭包要带上 `&mut Self`、`&mut Window`、
        /// `&mut Context` 三个参数，类型一长串，clippy 会报 type_complexity，
        /// 而它的内容其实只有"改哪个字段"这一件事。
        enum Pick {
            Mode(ThemeModePref),
            Theme(Option<String>),
        }

        let prefs = zex_app::theme::prefs();
        let mode = prefs.mode();
        let current_name = prefs.name.clone();
        let themes = zex_app::theme::available();
        let problems = zex_app::theme::problems();

        let label = |text: &str| {
            div()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette().text))
                .child(text.to_string())
        };
        let hint = |text: String| {
            div()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child(text)
        };

        // 一个可点的选项。选中态用品牌色的浅底 + 描边：这是一组互斥单选，
        // 不能只靠"字深一点"区分，得让人一眼看出当前是哪个
        let option =
            |id: String, text: String, selected: bool, pick: Pick, cx: &mut Context<Self>| {
                let mut el = div()
                    .id(ElementId::Name(id.into()))
                    .px_3()
                    .py_1p5()
                    .rounded(px(8.0))
                    .border_1()
                    .text_sm()
                    .cursor_pointer();
                el = if selected {
                    el.border_color(rgb(palette().brand))
                        .bg(rgb(palette().brand_soft))
                        .text_color(rgb(palette().brand))
                } else {
                    el.border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_main))
                        .text_color(rgb(palette().text_muted))
                        .hover(|s| s.bg(rgb(palette().bg_hover)))
                };
                el.child(text).on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this: &mut Self, _: &MouseDownEvent, window, cx| {
                        // 从当前配置出发改一个字段，别整个新建：主题和明暗是
                        // 两条独立的偏好，改这个不该把那个重置了
                        let mut next = this.config.theme.clone();
                        match &pick {
                            Pick::Mode(m) => {
                                next.mode = Some(
                                    match m {
                                        ThemeModePref::System => "system",
                                        ThemeModePref::Light => "light",
                                        ThemeModePref::Dark => "dark",
                                    }
                                    .to_string(),
                                )
                            }
                            Pick::Theme(n) => next.name = n.clone(),
                        }
                        this.apply_theme_prefs(next, window, cx);
                    }),
                )
            };

        // 明暗
        let mut mode_row = div().flex().items_center().gap_2();
        for (m, name) in [
            (ThemeModePref::System, "跟随系统"),
            (ThemeModePref::Light, "浅色"),
            (ThemeModePref::Dark, "深色"),
        ] {
            mode_row = mode_row.child(option(
                format!("theme-mode-{name}"),
                name.to_string(),
                mode == m,
                Pick::Mode(m),
                cx,
            ));
        }

        // 主题。"内置"用 `None` 表示而不是某个名字：主题名是用户自己起的，
        // 完全可能就叫"默认"，拿名字当哨兵会撞上
        let mut theme_row = div().flex().items_center().gap_2().flex_wrap();
        theme_row = theme_row.child(option(
            "theme-builtin".into(),
            "内置".into(),
            current_name.is_none(),
            Pick::Theme(None),
            cx,
        ));
        for name in themes.iter() {
            theme_row = theme_row.child(option(
                format!("theme-{name}"),
                name.clone(),
                current_name.as_deref() == Some(name.as_str()),
                Pick::Theme(Some(name.clone())),
                cx,
            ));
        }

        let dir = zex_app::theme::themes_dir();

        let mut col = div()
            .flex()
            .flex_col()
            .gap_5()
            .max_w(px(780.0))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text))
                    .child("外观"),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("明暗"))
                    .child(mode_row)
                    .child(hint("「跟随系统」会随系统的深浅色自动切换。".to_string())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("主题"))
                    .child(theme_row)
                    .child(hint(if themes.is_empty() {
                        "还没有自定义主题。放一个 JSON 到下面的目录就有了。".to_string()
                    } else {
                        format!("共 {} 套自定义主题", themes.len())
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(label("主题目录"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(MONO)
                                    .text_color(rgb(palette().text_muted))
                                    .child(dir.display().to_string()),
                            )
                            .child(
                                Button::new("theme-reload")
                                    .compact()
                                    .label("重新加载")
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        let problems = zex_app::theme::reload();
                                        apply_appearance(window.appearance(), cx);
                                        this.status = if problems.is_empty() {
                                            "主题已重新加载".into()
                                        } else {
                                            problems.join("；")
                                        };
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(hint(
                        "只写想改的那几个字段，其余沿用内置，例如 \
                         {\"name\": \"我的主题\", \"light\": { \"brand\": \"#ff6600\" }}。\
                         改完存盘界面自己跟上，不用重启。"
                            .to_string(),
                    )),
            );

        // 解析时踩到的问题摆出来：用户改坏了自己的文件，得知道坏在哪
        if !problems.is_empty() {
            let mut boxed = div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded(px(8.0))
                .bg(rgb(palette().danger_soft))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(palette().danger))
                        .child("主题文件有问题"),
                );
            for p in problems {
                boxed = boxed.child(div().text_xs().text_color(rgb(palette().danger)).child(p));
            }
            col = col.child(boxed);
        }

        col.into_any_element()
    }

    /// 写回外观偏好并立刻生效。
    fn apply_theme_prefs(
        &mut self,
        next: zex_app::config::ThemePrefs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.theme = next.clone();
        let problems = zex_app::theme::set_prefs(next);
        apply_appearance(window.appearance(), cx);
        self.status = match zex_app::save_file_config(&self.config) {
            Ok(()) if problems.is_empty() => "外观已更新".into(),
            Ok(()) => problems.join("；"),
            Err(e) => format!("保存失败：{e}"),
        };
        cx.notify();
    }

    /// 模型页：provider 增删改 + 每个 provider 下的模型增删。
    fn render_settings_model(&self, cx: &mut Context<Self>) -> AnyElement {
        let cfg_path = zex_app::config_dir().join("config.json");
        let mut col = div()
            .flex()
            .flex_col()
            .gap_4()
            .max_w(px(820.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("模型"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("add-provider")
                            .primary()
                            .compact()
                            .label("添加 provider")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_provider_form(None, window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!("配置文件：{}", cfg_path.display())),
            );

        // 表单开着就摆在最上面：新建时它就是主任务
        if self.provider_form.is_some() {
            col = col.child(self.render_provider_form(cx));
        }

        // 删除确认条
        if let Some(name) = &self.provider_pending_delete {
            let n = name.clone();
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().danger))
                    .bg(rgb(palette().danger_soft))
                    .px_4()
                    .py_3()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(palette().danger))
                            .child(format!("删除 provider `{n}`？它下面的模型也会一并消失。")),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("del-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.provider_pending_delete = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("del-ok")
                            .danger()
                            .compact()
                            .label("删除")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.delete_provider(&n, cx);
                            })),
                    ),
            );
        }

        if self.config.providers.is_empty() && self.provider_form.is_none() {
            return col
                .child(
                    div()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_tool))
                        .p_4()
                        .text_sm()
                        .text_color(rgb(palette().text_muted))
                        .child("还没有任何 provider。点上面的「添加 provider」开始。"),
                )
                .into_any_element();
        }

        for (name, entry) in &self.config.providers {
            let pname = name.clone();
            let card = div()
                .flex()
                .flex_col()
                .gap_2()
                .rounded_lg()
                .border_1()
                .border_color(rgb(palette().border))
                .bg(rgb(palette().bg_main))
                .p_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(palette().text))
                                .child(name.clone()),
                        )
                        .child(pill(
                            entry.kind.clone(),
                            palette().bg_hover,
                            palette().text_muted,
                        ))
                        .child(div().flex_1())
                        .child(
                            Button::new(ElementId::Name(format!("edit-{name}").into()))
                                .ghost()
                                .compact()
                                .icon(IconName::Pencil)
                                .tooltip("编辑 provider")
                                .on_click(cx.listener({
                                    let n = pname.clone();
                                    move |this, _: &ClickEvent, window, cx| {
                                        this.open_provider_form(Some(n.clone()), window, cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("del-{name}").into()))
                                .ghost()
                                .compact()
                                .icon(IconName::Trash)
                                .tooltip("删除 provider")
                                .on_click(cx.listener({
                                    let n = pname.clone();
                                    move |this, _: &ClickEvent, _w, cx| {
                                        this.provider_pending_delete = Some(n.clone());
                                        cx.notify();
                                    }
                                })),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(entry.base_url.clone()),
                )
                .child(match &entry.api_key_env {
                    Some(env) => {
                        // 只显示环境变量名在不在，绝不读值
                        let set = std::env::var(env).is_ok();
                        div()
                            .text_xs()
                            .text_color(rgb(if set { palette().ok } else { palette().danger }))
                            .child(format!(
                                "{} {}",
                                if set {
                                    "密钥已就绪："
                                } else {
                                    "缺少环境变量："
                                },
                                env
                            ))
                    }
                    None => div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child("未声明 api_key_env（适用于本地模型）"),
                });

            // 模型列表：以当前配置为准（加一个就该立刻多一个），
            // 配置为空时回退到启动时解析出的清单（含内置默认）
            let models: Vec<String> = if entry.models.is_empty() {
                self.models_by_provider
                    .get(name)
                    .cloned()
                    .unwrap_or_default()
            } else {
                entry.models.clone()
            };
            let mut list = div().flex().flex_col().gap_1().pt_2();
            if models.is_empty() {
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child("还没有配置模型"),
                );
            }
            // 从目录选一家就能带进十几个模型，全铺出来会把其它 provider
            // 顶出屏幕，所以默认只露前几条
            const MODEL_SHOWN: usize = 8;
            let expanded = self.models_expanded.contains(name);
            let total = models.len();
            let visible = if expanded || total <= MODEL_SHOWN {
                total
            } else {
                MODEL_SHOWN
            };
            for m in models.iter().take(visible) {
                let full = format!("{name}/{m}");
                let is_default = self.config.default_model.as_deref() == Some(full.as_str());
                let target = full.clone();
                let mp = pname.clone();
                let mm = m.clone();
                let mut row = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .child(
                        div()
                            .font_family(MONO)
                            .text_sm()
                            .text_color(rgb(palette().text))
                            .child(m.clone()),
                    )
                    .child(div().flex_1());
                if is_default {
                    row = row.child(pill("默认".to_string(), palette().ok_soft, palette().ok));
                } else {
                    row = row.child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().brand))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    this.set_default_model(&target, cx);
                                }),
                            )
                            .child("设为默认"),
                    );
                }
                // 已配的参数摘要：让人一眼看出改过什么
                if let Some(p) = entry.params.get(m) {
                    let mut bits = Vec::new();
                    if let Some(t) = p.temperature {
                        bits.push(format!("温度 {t:.2}"));
                    }
                    if let Some(mt) = p.max_tokens {
                        bits.push(format!("上限 {mt}"));
                    }
                    if !bits.is_empty() {
                        row = row.child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().text_dim))
                                .child(bits.join(" · ")),
                        );
                    }
                }
                let params_p = pname.clone();
                let params_m = m.clone();
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().brand))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                this.open_params_form(&params_p, &params_m, window, cx);
                            }),
                        )
                        .child("参数"),
                );
                row = row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .cursor_pointer()
                        .hover(|s| s.text_color(rgb(palette().danger)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                this.remove_model(&mp, &mm, cx);
                            }),
                        )
                        .child("移除"),
                );
                list = list.child(row);

                // 参数表单就摆在它那一行下面，改哪个模型一目了然
                if self.editing_params_for.as_ref() == Some(&(pname.clone(), m.clone())) {
                    list = list.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .mt_1()
                            .ml_6()
                            .mb_2()
                            .rounded_md()
                            .border_1()
                            .border_color(rgb(palette().brand))
                            .p_3()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_muted))
                                    .child(format!("{pname}/{m} 的参数（留空 = 用服务端默认）")),
                            )
                            .child(Input::new(&self.pf_temperature))
                            .child(Input::new(&self.pf_max_tokens))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().flex_1())
                                    .child(
                                        Button::new(ElementId::Name(
                                            format!("param-no-{m}").into(),
                                        ))
                                        .ghost()
                                        .compact()
                                        .label("取消")
                                        .on_click(
                                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                                this.editing_params_for = None;
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                    .child(
                                        Button::new(ElementId::Name(
                                            format!("param-ok-{m}").into(),
                                        ))
                                        .primary()
                                        .compact()
                                        .label("保存")
                                        .on_click(
                                            cx.listener(move |this, _: &ClickEvent, window, cx| {
                                                this.save_params_form(window, cx);
                                            }),
                                        ),
                                    ),
                            ),
                    );
                }
            }

            // 折叠开关：模型太多时只露前几条
            if total > MODEL_SHOWN {
                let pn = pname.clone();
                let now = expanded;
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().brand))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .py_1()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                if now {
                                    this.models_expanded.remove(&pn);
                                } else {
                                    this.models_expanded.insert(pn.clone());
                                }
                                cx.notify();
                            }),
                        )
                        .child(if expanded {
                            "收起".to_string()
                        } else {
                            format!("展开其余 {} 个", total - MODEL_SHOWN)
                        }),
                );
            }

            // 添加模型：能匹配上目录就点选，匹配不上就手填
            if self.adding_model_for.as_deref() == Some(name.as_str()) {
                list = list.child(self.render_model_add_panel(name, cx));
            } else {
                let for_provider = pname.clone();
                let in_catalog = self
                    .md_catalog
                    .as_ref()
                    .map(|c| c.find(name).is_some())
                    .unwrap_or(false);
                list = list.child(
                    div().pt_2().child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().brand))
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                                    this.adding_model_for = Some(for_provider.clone());
                                    this.pf_model
                                        .update(cx, |st, cx| st.set_value("", window, cx));
                                    this.md_model_q
                                        .update(cx, |st, cx| st.set_value("", window, cx));
                                    cx.notify();
                                }),
                            )
                            .child(if in_catalog {
                                "+ 从目录添加模型"
                            } else {
                                "+ 添加模型"
                            }),
                    ),
                );
            }

            col = col.child(card.child(list));
        }

        col.into_any_element()
    }

    /// provider 表单里的「从 models.dev 选择」块。
    ///
    /// 放在手填字段上方：能搜到的人就不该去抄 base_url，
    /// 搜不到的继续往下填，两条路并存。
    fn render_md_picker(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div().flex().flex_col().gap_2();

        // 状态行：有目录就报数量，没有就说清楚是什么情况
        let mut head = div().flex().items_center().gap_2();
        match (&self.md_catalog, self.md_loading, &self.md_error) {
            (Some(cat), _, _) => {
                head = head.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(format!("models.dev · {} 个 provider", cat.providers.len())),
                );
            }
            (None, true, _) => {
                head = head.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child("正在拉取 models.dev 目录…"),
                );
            }
            (None, false, Some(e)) => {
                head = head.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().danger))
                        .child(format!("目录拉取失败：{e}")),
                );
            }
            (None, false, None) => {
                head = head.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child("目录未加载"),
                );
            }
        }
        head = head.child(div().flex_1());
        if !self.md_loading {
            head = head.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().brand))
                    .cursor_pointer()
                    .hover(|s| s.underline())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.refresh_catalog(cx);
                        }),
                    )
                    .child("重新拉取"),
            );
        }
        col = col.child(head);

        // 已选提示：把"接下来会发生什么"说在前头
        if let Some(id) = &self.md_picked {
            if self.md_catalog.is_some() {
                col = col.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().ok))
                        .child(format!("已选 `{id}`，保存时会连同它的模型一起加入")),
                );
            }
        }

        let Some(cat) = self.md_catalog.clone() else {
            return col.into_any_element();
        };
        col = col.child(Input::new(&self.md_provider_q));

        let q = self.md_provider_q.read(cx).value().to_string();
        // 两级搜索：先找 provider 名，一个都没有再看谁能提供这个模型。
        // 一上来就按模型名搜的话，搜 "deepseek" 会先铺满一屏聚合网关。
        let mut hits = cat.search(&q);
        let mut via_models = false;
        if hits.is_empty() && !q.trim().is_empty() {
            hits = cat.search_by_model(&q);
            via_models = true;
        }
        if hits.is_empty() {
            return col
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(format!("没有匹配 `{q}` 的 provider —— 继续手填下面的字段")),
                )
                .into_any_element();
        }

        // 搜索结果不展开到底：openrouter 一家就 421 个模型，
        // 把名字相近的一堆铺满屏幕并不会更好选
        const SHOWN: usize = 8;
        if via_models {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!("没有名为 `{q}` 的 provider，以下提供包含它的模型")),
            );
        }
        let mut list = div()
            .flex()
            .flex_col()
            .rounded_md()
            .border_1()
            .border_color(rgb(palette().border_soft))
            .overflow_hidden();
        for (i, p) in hits.iter().take(SHOWN).enumerate() {
            let pid = p.id.clone();
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_2()
                .cursor_pointer()
                .hover(|s| s.bg(rgb(palette().bg_hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.pick_provider_from_catalog(&pid, window, cx);
                    }),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(palette().text))
                        .child(p.name.clone()),
                )
                .child(
                    div()
                        .font_family(MONO)
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(p.id.clone()),
                )
                .child(pill(
                    p.kind().to_string(),
                    palette().bg_hover,
                    palette().text_muted,
                ))
                .child(div().flex_1())
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(format!("{} 个模型", p.models.len())),
                );
            // 走原生 SDK 的 provider 用我们的兼容层调不通，先标出来
            if !p.natively_supported() {
                row = row.child(pill(
                    "需自备网关".to_string(),
                    palette().danger_soft,
                    palette().danger,
                ));
            }
            if i % 2 == 1 {
                row = row.bg(rgb(palette().bg_tool));
            }
            list = list.child(row);
        }
        col = col.child(list);
        if hits.len() > SHOWN {
            col = col.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!(
                        "还有 {} 个结果，继续输入以缩小范围",
                        hits.len() - SHOWN
                    )),
            );
        }
        col.into_any_element()
    }

    /// 选中目录里的 provider：把能填的都填上。
    ///
    /// 只填不存 —— 用户还得看一眼协议对不对、要不要改环境变量名，
    /// 直接落盘就把"选择"变成了"既成事实"。
    fn pick_provider_from_catalog(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(cat) = self.md_catalog.clone() else {
            return;
        };
        let Some(p) = cat.find(id) else {
            return;
        };
        let (name, kind, base) = (p.id.clone(), p.kind().to_string(), p.base_url());
        let env = p.env.first().cloned().unwrap_or_default();
        let model_count = p.models.len();

        self.pf_name
            .update(cx, |st, cx| st.set_value(name.clone(), window, cx));
        self.pf_kind
            .update(cx, |st, cx| st.set_value(kind, window, cx));
        self.pf_base_url
            .update(cx, |st, cx| st.set_value(base, window, cx));
        self.pf_key_env
            .update(cx, |st, cx| st.set_value(env, window, cx));

        self.md_picked = Some(id.to_string());
        self.status = format!("已从目录填入 `{id}`（{model_count} 个模型）");
        cx.notify();
    }

    /// provider 新建/编辑表单。
    fn render_provider_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let editing = self.provider_form.clone().flatten();
        let title = match &editing {
            Some(n) => format!("编辑 provider · {n}"),
            None => "添加 provider".into(),
        };

        let field = |label: &str, input: Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child(label.to_string()),
                )
                .child(Input::new(&input))
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(rgb(palette().brand))
            .bg(rgb(palette().bg_main))
            .p_4()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text))
                    .child(title),
            )
            .child(self.render_md_picker(cx))
            .child(div().h(px(1.0)).bg(rgb(palette().border_soft)))
            .child(field("名称", self.pf_name.clone()))
            .child(field(
                "协议（openai-compat / anthropic）",
                self.pf_kind.clone(),
            ))
            .child(field("base_url", self.pf_base_url.clone()))
            .child(field(
                "api_key_env（可留空，本地模型）",
                self.pf_key_env.clone(),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1())
                    .child(
                        Button::new("pf-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.provider_form = None;
                                // 选中记录跟着表单走，否则下次打开会带着上次的“已选”提示
                                this.md_picked = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pf-save")
                            .primary()
                            .compact()
                            .label("保存")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save_provider_form(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 确保 models.dev 目录就绪。
    ///
    /// 策略：有缓存先上缓存（哪怕过期），过期了再后台静默刷新 ——
    /// 界面不该为了“最新”而白屏等网络。
    fn ensure_catalog(&mut self, cx: &mut Context<Self>) {
        if self.md_catalog.is_some() || self.md_loading {
            return;
        }
        if let Some((cat, stale)) = zex_app::models_dev::load_cache() {
            self.md_catalog = Some(std::sync::Arc::new(cat));
            cx.notify();
            if !stale {
                return;
            }
        }
        self.refresh_catalog(cx);
    }

    /// 从上游重新拉目录。
    ///
    /// 网络与解析都放在独立线程：gpui 的 executor 不跑 IO，
    /// 在那儿 await reqwest 会直接 panic（没有 reactor）。
    fn refresh_catalog(&mut self, cx: &mut Context<Self>) {
        if self.md_loading {
            return;
        }
        self.md_loading = true;
        self.md_error = None;
        cx.notify();

        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new()
            .name("models-dev".into())
            .spawn(move || {
                let _ = tx.send(zex_app::models_dev::fetch_blocking());
            });
        if let Err(e) = spawned {
            self.md_loading = false;
            self.md_error = Some(format!("无法启动拉取线程: {e}"));
            cx.notify();
            return;
        }

        cx.spawn(async move |this, cx| {
            let res = rx.await;
            let _ = this.update(cx, |this, cx| {
                this.md_loading = false;
                match res {
                    Ok(Ok(cat)) => {
                        zex_app::models_dev::save_cache(&cat);
                        this.md_catalog = Some(std::sync::Arc::new(cat));
                        this.md_error = None;
                    }
                    Ok(Err(e)) => this.md_error = Some(e.to_string()),
                    Err(_) => this.md_error = Some("拉取线程异常退出".into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开 provider 表单。`Some(name)` = 编辑现有，`None` = 新增。
    fn open_provider_form(
        &mut self,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (kind, base, key) = match &name {
            Some(n) => match self.config.providers.get(n) {
                Some(e) => (
                    e.kind.clone(),
                    e.base_url.clone(),
                    e.api_key_env.clone().unwrap_or_default(),
                ),
                None => (String::new(), String::new(), String::new()),
            },
            None => ("openai-compat".to_string(), String::new(), String::new()),
        };
        let name_val = name.clone().unwrap_or_default();

        self.md_picked = None;
        self.pf_name
            .update(cx, |st, cx| st.set_value(name_val, window, cx));
        self.pf_kind
            .update(cx, |st, cx| st.set_value(kind, window, cx));
        self.pf_base_url
            .update(cx, |st, cx| st.set_value(base, window, cx));
        self.pf_key_env
            .update(cx, |st, cx| st.set_value(key, window, cx));

        self.provider_form = Some(name);
        cx.notify();
    }

    /// 保存 provider 表单。
    ///
    /// 改名会连带搬走它下面的模型列表和默认模型指针 ——
    /// 否则改个名字就把整组模型弄丢了。
    fn save_provider_form(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.provider_form.clone() else {
            return;
        };
        let name = self.pf_name.read(cx).value().trim().to_string();
        let kind = self.pf_kind.read(cx).value().trim().to_string();
        let base = self.pf_base_url.read(cx).value().trim().to_string();
        let key = self.pf_key_env.read(cx).value().trim().to_string();

        if kind != "openai-compat" && kind != "anthropic" {
            self.status = "kind 只能是 openai-compat 或 anthropic".into();
            cx.notify();
            return;
        }
        if base.is_empty() {
            self.status = "base_url 不能为空".into();
            cx.notify();
            return;
        }

        // 从目录选中的话，把它的对话模型一并带进来。
        // 只在“新建”或原配置本来就没模型时这么做 ——
        // 编辑一个已有清单的 provider 时擅自扩大到全量，会改掉用户显式删掉的项。
        let from_catalog: Vec<String> = match (&self.md_picked, &self.md_catalog) {
            (Some(id), Some(cat)) => cat
                .find(id)
                .map(|p| p.models.iter().map(|m| m.id.clone()).collect())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let existing: Vec<String> = editing
            .as_deref()
            .and_then(|n| self.config.providers.get(n))
            .map(|e| e.models.clone())
            .unwrap_or_default();

        let entry = zex_app::ProviderEntry {
            kind,
            base_url: base,
            api_key_env: if key.is_empty() { None } else { Some(key) },
            headers: Default::default(),
            // 有旧清单就継承（传空让 upsert_provider 接），否则用目录里的
            models: if existing.is_empty() {
                from_catalog.clone()
            } else {
                Vec::new()
            },
            params: Default::default(),
        };
        let added = if existing.is_empty() {
            from_catalog.len()
        } else {
            0
        };

        match zex_app::config::upsert_provider(&mut self.config, &name, entry, editing.as_deref()) {
            Ok(()) => {
                self.provider_form = None;
                self.md_picked = None;
                let msg = if added > 0 {
                    format!("已保存 provider `{name}`，带入 {added} 个模型")
                } else {
                    format!("已保存 provider `{name}`")
                };
                self.persist_config(msg, cx);
            }
            Err(e) => {
                self.status = e.to_string();
                cx.notify();
            }
        }
    }

    /// 删除 provider（连同它下面的模型）。
    fn delete_provider(&mut self, name: &str, cx: &mut Context<Self>) {
        zex_app::config::remove_provider(&mut self.config, name);
        self.provider_pending_delete = None;
        self.persist_config(
            if self.config.providers.is_empty() {
                format!("已删除 `{name}`，现在没有任何 provider")
            } else {
                format!("已删除 `{name}`")
            },
            cx,
        );
    }

    /// 打开某个模型的参数表单。
    fn open_params_form(
        &mut self,
        provider: &str,
        model: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let p = self
            .config
            .providers
            .get(provider)
            .and_then(|e| e.params.get(model))
            .cloned()
            .unwrap_or_default();
        // 用固定两位小数展示，避免 0.7000000001 这种浮点尾巴
        self.pf_temperature.update(cx, |st, cx| {
            st.set_value(
                p.temperature.map(|t| format!("{t:.2}")).unwrap_or_default(),
                window,
                cx,
            )
        });
        self.pf_max_tokens.update(cx, |st, cx| {
            st.set_value(
                p.max_tokens.map(|m| m.to_string()).unwrap_or_default(),
                window,
                cx,
            )
        });
        self.editing_params_for = Some((provider.to_string(), model.to_string()));
        cx.notify();
    }

    /// 保存模型参数。两个框都留空 = 清掉参数，回到服务端默认。
    fn save_params_form(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some((provider, model)) = self.editing_params_for.clone() else {
            return;
        };
        let t_raw = self.pf_temperature.read(cx).value().trim().to_string();
        let m_raw = self.pf_max_tokens.read(cx).value().trim().to_string();

        let temperature = if t_raw.is_empty() {
            None
        } else {
            match t_raw.parse::<f32>() {
                // 支持的服务端范围普遍是 0–2，超出直接拒掉，
                // 免得发出去被 API 打回来还看不懂原因
                Ok(v) if (0.0..=2.0).contains(&v) => Some(v),
                Ok(v) => {
                    self.status = format!("温度 {v} 超出范围（0–2）");
                    cx.notify();
                    return;
                }
                Err(_) => {
                    self.status = "温度必须是数字".into();
                    cx.notify();
                    return;
                }
            }
        };

        let max_tokens = if m_raw.is_empty() {
            None
        } else {
            match m_raw.parse::<u32>() {
                Ok(v) if v > 0 => Some(v),
                Ok(_) => {
                    self.status = "最大输出 token 必须大于 0".into();
                    cx.notify();
                    return;
                }
                Err(_) => {
                    self.status = "最大输出 token 必须是整数".into();
                    cx.notify();
                    return;
                }
            }
        };

        if let Some(entry) = self.config.providers.get_mut(&provider) {
            if temperature.is_none() && max_tokens.is_none() {
                // 全空 = 清掉这条记录，别在配置里留一个 `{}`
                entry.params.remove(&model);
            } else {
                entry.params.insert(
                    model.clone(),
                    zex_app::config::ModelParams {
                        temperature,
                        max_tokens,
                    },
                );
            }
        }

        self.editing_params_for = None;
        // 参数每轮从配置文件重读，所以明确说"下一轮"就生效 ——
        // 说"重启后生效"会让人白等一次重启
        self.status = match zex_app::save_file_config(&self.config) {
            Ok(()) => format!("已更新 `{provider}/{model}` 的参数（下一轮对话生效）"),
            Err(e) => format!("保存失败：{e}"),
        };
        cx.notify();
    }

    /// 把"内置回退"的模型清单固化进配置。
    ///
    /// 界面上显示的是解析后的清单（config 没写 models 时回退到内置表），
    /// 但增删改只能改 `entry.models`。不先固化的话，
    /// 用户对着内置的 `deepseek-flash` 点"移除"，配置里根本找不到它。
    fn materialize_models(&mut self, provider: &str) {
        let builtin = self.models_by_provider.get(provider).cloned();
        if let Some(entry) = self.config.providers.get_mut(provider) {
            if entry.models.is_empty() {
                if let Some(list) = builtin {
                    entry.models = list;
                }
            }
        }
    }

    /// 「添加模型」展开后的面板：上面是目录候选，下面是手填入口。
    fn render_model_add_panel(&self, provider: &str, cx: &mut Context<Self>) -> AnyElement {
        let for_provider = provider.to_string();
        // 以配置文件里的清单为准：加完一个得立刻反映到候选列表，
        // 而 models_by_provider 是启动时的快照，加完不会变。
        // 配置里为空时才回退到快照（那意味着用的是内置清单）。
        let configured: Vec<String> = self
            .config
            .providers
            .get(provider)
            .map(|e| e.models.clone())
            .unwrap_or_default();
        let existing: std::collections::HashSet<String> = if configured.is_empty() {
            self.models_by_provider
                .get(provider)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .collect()
        } else {
            configured.into_iter().collect()
        };

        let mut panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .mt_2()
            .ml_6()
            .mb_2()
            .rounded_md()
            .border_1()
            .border_color(rgb(palette().brand))
            .p_3();

        let catalog_hit = self.md_catalog.as_ref().and_then(|c| c.find(provider));
        if let Some(p) = catalog_hit {
            let q = self.md_model_q.read(cx).value().to_string();
            let q_lower = q.trim().to_ascii_lowercase();
            let candidates: Vec<_> = p
                .models
                .iter()
                .filter(|m| !existing.contains(&m.id))
                .filter(|m| {
                    q_lower.is_empty()
                        || m.id.to_ascii_lowercase().contains(&q_lower)
                        || m.name.to_ascii_lowercase().contains(&q_lower)
                })
                .collect();

            panel = panel.child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                format!(
                    "models.dev 里 `{}` 有 {} 个可用模型（已加入 {} 个）",
                    p.id,
                    p.models.len(),
                    existing.len()
                ),
            ));
            panel = panel.child(Input::new(&self.md_model_q));

            // 同屏最多 12 条：一个 openrouter 就 421 个，铺满屏幕反而难找
            const SHOWN: usize = 12;
            if candidates.is_empty() {
                panel = panel.child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                    if q_lower.is_empty() {
                        "目录里的模型都加过了".to_string()
                    } else {
                        format!("没有匹配 `{q}` 的模型")
                    },
                ));
            } else {
                let mut rows = div()
                    .flex()
                    .flex_col()
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    .overflow_hidden();
                for (i, m) in candidates.iter().take(SHOWN).enumerate() {
                    let pid = for_provider.clone();
                    let mid = m.id.clone();
                    let summary = m.summary();
                    // 名称 + id + 价格 一行放不下（1M 上下文 · 393k 输出 · $0.15/$0.6 …）：
                    // 名称与 id 排一行、摘要排第二行，不靠截断硬塞
                    let mut row = div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py_1p5()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(palette().bg_hover)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                this.add_model_direct(&pid, &mid, cx);
                            }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .min_w(px(0.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(rgb(palette().text))
                                                .truncate()
                                                .child(m.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .font_family(MONO)
                                                .text_xs()
                                                .text_color(rgb(palette().text_dim))
                                                .truncate()
                                                .child(m.id.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(palette().text_muted))
                                        .truncate()
                                        .child(summary),
                                ),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(palette().brand))
                                .flex_none()
                                .child("添加"),
                        );
                    if i % 2 == 1 {
                        row = row.bg(rgb(palette().bg_tool));
                    }
                    rows = rows.child(row);
                }
                panel = panel.child(rows);
                if candidates.len() > SHOWN {
                    panel = panel.child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                        format!("还有 {} 个，输入关键词缩小范围", candidates.len() - SHOWN),
                    ));
                }
            }
            panel = panel.child(div().h(px(1.0)).bg(rgb(palette().border_soft)));
        }

        // 手填入口永远在：自建网关、私有部署、刚上线的新模型
        // 都可能还没进目录
        panel
            .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                if catalog_hit.is_some() {
                    "或手动输入模型名"
                } else {
                    "输入模型名（未在 models.dev 收录）"
                },
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.pf_model)))
                    .child(
                        Button::new("newmodel-ok")
                            .primary()
                            .compact()
                            .label("添加")
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.add_model(&for_provider, window, cx);
                            })),
                    )
                    .child(
                        Button::new("newmodel-no")
                            .ghost()
                            .compact()
                            .label("取消")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.adding_model_for = None;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    /// 从目录直接加一个模型（不经输入框）。
    fn add_model_direct(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        self.materialize_models(provider);
        if !zex_app::config::add_model(&mut self.config, provider, model) {
            self.status = format!("`{provider}` 下已经有 `{model}` 了");
            cx.notify();
            return;
        }
        self.persist_config(format!("已给 `{provider}` 添加模型 `{model}`"), cx);
    }

    /// 往某个 provider 下加一个模型。
    fn add_model(&mut self, provider: &str, window: &mut Window, cx: &mut Context<Self>) {
        let m = self.pf_model.read(cx).value().trim().to_string();
        if m.is_empty() {
            self.adding_model_for = None;
            cx.notify();
            return;
        }
        self.materialize_models(provider);
        if !zex_app::config::add_model(&mut self.config, provider, &m) {
            self.status = format!("`{provider}` 下已经有 `{m}` 了");
            cx.notify();
            return;
        }
        self.adding_model_for = None;
        self.pf_model
            .update(cx, |st, cx| st.set_value("", window, cx));
        self.persist_config(format!("已给 `{provider}` 添加模型 `{m}`"), cx);
    }

    /// 从某个 provider 下移除一个模型。
    fn remove_model(&mut self, provider: &str, model: &str, cx: &mut Context<Self>) {
        self.materialize_models(provider);
        zex_app::config::remove_model(&mut self.config, provider, model);
        self.persist_config(format!("已移除 `{provider}/{model}`"), cx);
    }

    /// 把配置写回磁盘并更新状态栏。
    fn persist_config(&mut self, ok_msg: String, cx: &mut Context<Self>) {
        self.status = match zex_app::save_file_config(&self.config) {
            Ok(()) => format!("{ok_msg}（重启后生效）"),
            Err(e) => format!("保存失败：{e}"),
        };
        cx.notify();
    }

    /// 把某个 `provider/model` 设成默认并写回配置文件。
    fn set_default_model(&mut self, full: &str, cx: &mut Context<Self>) {
        self.config.default_model = Some(full.to_string());
        self.status = match zex_app::save_file_config(&self.config) {
            Ok(()) => {
                self.model = full.to_string();
                self.selected_model = None;
                format!("默认模型已改为 {full}，重启后生效")
            }
            Err(e) => format!("保存失败：{e}"),
        };
        cx.notify();
    }

    /// 技能页：列出已加载的技能，说明怎么新增。
    /// 扩展页：列出已安装的扩展，点开就挂到右侧面板。
    /// 保存飞书配置并（重新）建立连接。
    ///
    /// 保存和连接是一件事而不是两个按钮：用户填完凭证想的就是
    /// "让它能用"，中间多一步"还要再点一下连接"只会让人以为没生效。
    fn connect_im(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let app_id = self.im_app_id.read(cx).value().trim().to_string();
        let app_secret = self.im_app_secret.read(cx).value().trim().to_string();
        // 逗号可能是中文的：用户复制粘贴时很常见，认它一下
        let allowed: Vec<String> = self
            .im_allowed
            .read(cx)
            .value()
            .split([',', '，', '\n', ' '])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        if app_id.is_empty() || app_secret.is_empty() {
            self.status = "App ID 和 App Secret 都要填".into();
            cx.notify();
            return;
        }

        let mut cfg = zex_im::feishu::FeishuConfig {
            app_id: app_id.clone(),
            app_secret,
            allowed_users: allowed,
            ..Default::default()
        };
        // 表单里没有绑定这一项，重新保存凭证时别把已有的绑定抹掉
        if let Some(zex_im::ChannelConfig::Feishu(old)) =
            zex_app::config::read_file_config().and_then(|f| f.im_channels.get("feishu").cloned())
        {
            cfg.bindings = old.bindings;
        }

        // 读-改-写：只动这一项，别把用户配的模型、主题一起抹了
        let mut file = zex_app::config::read_file_config().unwrap_or_default();
        file.im_channels
            .insert("feishu".to_string(), zex_im::ChannelConfig::Feishu(cfg));
        if let Err(e) = zex_app::config::save_file_config(&file) {
            self.status = format!("配置保存失败：{e}");
            cx.notify();
            return;
        }

        let cfg = match file.im_channels.get("feishu") {
            Some(zex_im::ChannelConfig::Feishu(c)) => c.clone(),
            _ => {
                self.status = "配置没写进去，请重试".into();
                cx.notify();
                return;
            }
        };
        self.status = format!("飞书连接中（{app_id}）");
        self.start_im(cfg, cx);
    }

    /// 渠道抛上来的事件。
    fn on_im_event(&mut self, ev: zex_im::ImEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            zex_im::ImEvent::Status(st) => {
                self.im_status.insert(st.channel.clone(), st);
            }
            zex_im::ImEvent::Message(msg) => {
                self.dispatch_im_message(*msg, window, cx);
            }
        }
        cx.notify();
    }

    /// 建连并订阅事件。
    ///
    /// 和"保存配置"分开：启动时也要走这条路（那时没人点按钮）。
    fn start_im(&mut self, cfg: zex_im::feishu::FeishuConfig, cx: &mut Context<Self>) {
        let channel = match zex_im::build(&zex_im::ChannelConfig::Feishu(cfg)) {
            Ok(c) => c,
            Err(e) => {
                self.status = format!("无法启动连接：{e}");
                cx.notify();
                return;
            }
        };

        let (tx, mut rx) = mpsc::channel(64);
        // 同步启动：渠道自己管 tokio 运行时。这里绝不能套 cx.spawn ——
        // gpui 的 executor 里没有 tokio reactor，建网络客户端会直接 panic
        channel.clone().start(tx);

        self.im_channels = vec![channel];
        self.im_status.clear();

        // 渠道事件（连接状态、收到的消息）回主线程
        let weak = cx.entity().downgrade();
        cx.spawn(async move |_this, cx| {
            while let Some(ev) = rx.recv().await {
                let alive = weak
                    .update_in(cx, |this, window, cx| this.on_im_event(ev, window, cx))
                    .is_ok();
                if !alive {
                    break;
                }
            }
        })
        .detach();

        cx.notify();
    }

    /// 启动时接上已配置的渠道。
    ///
    /// 用户配好了就希望它一直在，不该每次开程序都跑去设置页点一下。
    fn boot_im(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = zex_app::config::read_file_config() else {
            return;
        };
        let Some(zex_im::ChannelConfig::Feishu(cfg)) = file.im_channels.get("feishu") else {
            return;
        };
        if cfg.app_id.trim().is_empty() || cfg.app_secret.trim().is_empty() {
            return;
        }

        // 表单里也填上：用户进设置页看到的是现在的配置，
        // 而不是两个空框让他重输一遍（还会以为没保存）
        tracing::info!(
            app_id = %cfg.app_id,
            allowed = cfg.allowed_users.len(),
            "启动时接上已配置的 IM 渠道"
        );
        // 绑定关系载入内存：双向同步全靠它。改配置后要重启或点
        // 「重新连接」才会重读 —— 和凭证同一个生命周期。
        //
        // 手改配置可能写出"一个会话连两个群"，那种情况下两个群的消息
        // 会灌进同一段对话，看起来像有人在自言自语。这里收敛成一条
        let (bindings, dropped) = dedupe_bindings(&cfg.bindings);
        if !dropped.is_empty() {
            tracing::warn!(
                dropped = ?dropped,
                "配置里一个会话连了多个群，多余的关联已忽略"
            );
        }
        self.im_sessions = bindings;

        self.im_app_id
            .update(cx, |st, cx| st.set_value(cfg.app_id.clone(), window, cx));
        self.im_app_secret.update(cx, |st, cx| {
            st.set_value(cfg.app_secret.clone(), window, cx)
        });
        self.im_allowed.update(cx, |st, cx| {
            st.set_value(cfg.allowed_users.join(", "), window, cx)
        });

        self.start_im(cfg.clone(), cx);
    }

    /// 这个会话对应哪个聊天窗口（逻辑在 [`chat_for_session`]）。
    fn chat_for_session(&self, session: &zex_core::SessionId) -> Option<String> {
        chat_for_session(&self.im_sessions, session.as_str())
    }

    /// IM 会话用哪个模型。
    ///
    /// 跟界面上的选择走：用户在设置里挑的默认模型就是他希望干活的那个。
    /// 取不到就留空，内核会用配置默认值。
    fn im_model(&self) -> String {
        self.selected_model.clone().unwrap_or_default()
    }

    /// 把一条 IM 消息变成一次对内核算的提问。
    fn dispatch_im_message(
        &mut self,
        msg: zex_im::InboundMessage,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // 先记下来：设置页要知道"这个地址存在，但还没关联"。
        //
        // 群聊记 chat_id（能让整个群进一个会话）；私聊记 open_id ——
        // 单聊的 chat_id 用户根本看不到，他手上只有自己的 open_id。
        let addr = if msg.is_group {
            msg.chat_id.clone()
        } else {
            msg.user_id.clone()
        };
        let label = if msg.is_group {
            msg.chat_name.clone().unwrap_or_else(|| "群聊".into())
        } else {
            format!(
                "私聊 · {}",
                msg.user_id.chars().take(12).collect::<String>()
            )
        };
        self.im_seen_chats.insert(addr, label);

        // 没有绑定就**不执行**。
        //
        // 以前这里会自动派生一个 `im-<chat_id>` 会话，结果是每来一个
        // 新群，侧栏就多一条 —— 用户明说过不要这种隐式创建：
        // 群和会话是"手工配对"的关系，配了才通，没配就提示去配。
        let Some(session_id) = self.resolve_im_session(&msg) else {
            self.hint_unbound_chat(&msg);
            cx.notify();
            return;
        };

        // 必须先落库：`tasks` 表对 `sessions` 有外键，没有这一行的话
        // 任务建不出来，而且失败是**静默的** —— 用户只会看到界面
        // 一直"执行中"，工作台里什么都没有
        // 标题优先用群名：`飞书 · Manjaro管家` 比 `飞书 · 8e8fe2` 好认，
        // 用户一看就知道是哪个聊天。查不到才退回 chat_id 尾号 ——
        // 尾号只求列表里能区分，完整 id 在设置页能看到
        let label = match msg.chat_name.clone() {
            Some(name) => name,
            None => {
                let tail = msg.chat_id.rsplit('_').next().unwrap_or(&msg.chat_id);
                if tail.len() > 6 {
                    tail[tail.len() - 6..].to_string()
                } else {
                    tail.to_string()
                }
            }
        };
        let sid = zex_core::SessionId::from(session_id.as_str());

        // 用户正看着这个会话时，气泡要立刻出现。
        //
        // 不加的话现象很怪：手机上说了句话，PC 上什么都没有，
        // 几秒后模型回答突然冒出来 —— 像是"凭空在回答问题"。
        // 不在看的时候不加：那条消息在库里，切过去自然能看到，
        // 没必要打断用户正在读的东西。
        if self.is_active(&sid) {
            self.messages.push(MsgItem {
                kind: MsgKind::User { images: Vec::new() },
                text: msg.text.clone(),
            });
            self.streaming = Some(String::new());
            self.status = format!("{} 发来一句话", msg.kind.label());
            self.sync_scroller(cx);
        }

        // 只有**自动派生**的会话才按群名改标题。
        //
        // 绑定的会话是用户自己的（可能叫"电信工会"，几百条消息），
        // 把它改名成「飞书 · 某某群」是越权 —— 用户会发现自己起的名字
        // 没了，侧栏还会出现两条同名项。
        if session_id == format!("im-{}", msg.chat_id) {
            let title = format!("{} · {}", msg.kind.label(), label);
            let _ = self
                .store
                .ensure_session(&sid, &title, &self.im_model(), &self.cwd);
            // `ensure_session` 是 INSERT OR IGNORE，已存在的行标题不会变。
            // 第一次可能没查到群名（权限没开），后来查到了得补上
            if let Ok(Some(cur)) = self.store.get_session(&sid) {
                if cur.title != title {
                    let _ = self.store.rename_session(&sid, &title);
                }
            }
        } else {
            // 绑定的会话：只保证 `tasks` 外键那行在，标题一个字都不碰
            let _ = self
                .store
                .ensure_session(&sid, "", &self.im_model(), &self.cwd);
        }
        // 侧栏列表是缓存的：不重读的话，新出现的聊天窗口
        // 要等下一次切会话才能看见
        self.reload_session_list();

        self.dispatch_prompt_to(
            session_id,
            msg.text,
            msg.channel.clone(),
            msg.chat_id.clone(),
            cx,
        );
    }

    /// 往指定会话发一句提问（IM 用）。
    ///
    /// 和 [`Self::dispatch_prompt`] 的区别：那个发的是"当前会话"，
    /// 这个由调用方指定 —— IM 的会话不一定在界面上被选中。
    fn dispatch_prompt_to(
        &mut self,
        session: String,
        text: String,
        _channel: String,
        _chat_id: String,
        cx: &mut Context<Self>,
    ) {
        let tx = self.cmd_tx.clone();
        let model = self.selected_model.clone();
        let mode = self.run_mode;
        let thinking = self.thinking;
        // 这一轮跑在后台：界面上不切过去，否则用户正在看的对话
        // 会被一条手机发来的消息顶掉
        self.running_sessions.insert(session.clone());
        self.tasks = load_tasks(&self.store);
        cx.spawn(async move |_this, _cx| {
            let _ = tx
                .send(UiCommand::UserPrompt {
                    session: zex_core::SessionId::from(session),
                    text,
                    attachments: Vec::new(),
                    model,
                    mode: Some(mode),
                    thinking: Some(thinking),
                    // IM 来的指令没有预设范围：该问还是问，
                    // 只是那会儿没人在电脑前（见 reply_to_im 的说明）
                    scope: None,
                    automation: None,
                })
                .await;
        })
        .detach();
    }

    /// 把这一轮的结果发回 IM 渠道。
    ///
    /// 只在 IM 发起的那一轮结束时调用。界面上选中的会话和它没关系 ——
    /// 手机发来的任务在后台跑，用户可能正在看别的对话。
    fn reply_to_im(&mut self, session: &zex_core::SessionId) {
        // 这个会话绑了群、或者是 im- 派生的，都算"要同步到手机"
        let Some(chat_id) = self.chat_for_session(session) else {
            return;
        };
        let Some(channel) = self.im_channels.first().cloned() else {
            return;
        };

        // 从库里读：IM 会话不一定是界面上选中的那个，
        // `self.messages` 里可能压根没有它
        let Ok(rows) = self.store.load_messages(session) else {
            return;
        };
        let Some(text) = last_assistant_text(&rows) else {
            return;
        };

        // 同样不放进 gpui executor：内部会 spawn 到渠道自己的运行时，
        // 失败通过 ImEvent::Status 报回界面
        channel.send_text(chat_id, text);
    }

    /// 从库里重读侧栏会话列表。
    ///
    /// 平时靠内核的 `SessionSwitched` 刷新，但 IM 消息不切会话 ——
    /// 它只是往某个会话里塞了一条。不主动刷一下，侧栏就一直看不见
    /// 那个新出现的聊天。
    fn reload_session_list(&mut self) {
        let Ok(list) = self.store.list_visible_sessions(200) else {
            return;
        };
        self.sessions = list
            .into_iter()
            .map(|s| {
                let raw = s.id.as_str();
                let title = if s.title.trim().is_empty() {
                    let tail = if raw.len() > 6 {
                        &raw[raw.len() - 6..]
                    } else {
                        raw
                    };
                    format!("会话 {tail}")
                } else {
                    s.title
                };
                SessionItem {
                    id: raw.to_string(),
                    title,
                    model: s.model,
                    mode: s.mode,
                }
            })
            .collect();
    }

    /// 列出所有跟你打过交道的聊天窗口。
    ///
    /// 两个来源合并：配置里绑定过的（`im_sessions`），和自动派生出来的
    /// （数据库里 `im-%` 那些）。绑过的会话 id 不带前缀，所以不能只靠
    /// 查库。
    fn im_chats(&self) -> Vec<(String, String, Option<String>)> {
        let mut out: Vec<(String, String, Option<String>)> = Vec::new();

        for (chat, sid) in &self.im_sessions {
            let title = self
                .store
                .get_session(&zex_core::SessionId::from(sid.as_str()))
                .ok()
                .flatten()
                .map(|s| s.title)
                .unwrap_or_else(|| sid.clone());
            out.push((chat.clone(), title, Some(sid.clone())));
        }

        // 发过消息但还没绑定的地址：没有它，用户在设置页根本看不到
        // 该配哪个 —— 机器人不吭声，而列表里空空如也
        for (addr, label) in &self.im_seen_chats {
            if out.iter().any(|(c, _, _)| c == addr) {
                continue;
            }
            out.push((addr.clone(), format!("{label}（还没关联会话）"), None));
        }
        out
    }

    /// 把某个聊天窗口绑到当前选中的会话（或解绑）。
    ///
    /// 绑了之后两边就是同一段对话：飞书里说的话进这个会话，
    /// 这个会话在 PC 上说的话也发到那个群。
    fn toggle_chat_binding(&mut self, chat_id: &str, cx: &mut Context<Self>) {
        let sid = self.im_bind_session();
        self.bind_session_to_chat(chat_id, &sid, cx);
    }

    /// 这次操作要绑到哪条会话。
    ///
    /// 从会话菜单进来的话是"那一行"，否则是侧栏当前选中的那个 ——
    /// 用同一个函数取，避免两条路径各认一个会话。
    fn im_bind_session(&self) -> String {
        self.im_bind_target
            .clone()
            .unwrap_or_else(|| self.active_session.clone())
    }

    /// 会话 id → 标题（给界面显示用）。
    fn session_title(&self, id: &str) -> String {
        self.sessions
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| id.to_string())
    }

    /// 把某条会话绑到某个聊天窗口；已经绑在它上面就解开。
    ///
    /// 两个入口都走这里：设置页那个按钮（用当前会话）和会话右键菜单
    /// （用那一行的会话）。分成两份实现的话，两边的合并/解绑逻辑
    /// 迟早会漂移。
    fn bind_session_to_chat(&mut self, chat_id: &str, session_id: &str, cx: &mut Context<Self>) {
        let mut file = zex_app::config::read_file_config().unwrap_or_default();
        let Some(zex_im::ChannelConfig::Feishu(cfg)) = file.im_channels.get_mut("feishu") else {
            self.status = "先填凭证并连接，再关联聊天群".into();
            cx.notify();
            return;
        };

        // 点自己 = 解绑；点别的群 = 改绑（一个群只连一个会话）
        let already_here = cfg
            .bindings
            .get(chat_id)
            .is_some_and(|bound| bound == session_id);

        if already_here {
            cfg.bindings.remove(chat_id);
            self.im_sessions.remove(chat_id);
            self.status = format!("已解除关联（{chat_id}）");
        } else {
            cfg.bindings
                .insert(chat_id.to_string(), session_id.to_string());
            self.im_sessions
                .insert(chat_id.to_string(), session_id.to_string());

            // 这条会话绑了别的群时，先把旧的解开：一个会话也只连一个群。
            // 不清理的话，两个群的消息会同时灌进同一个会话
            let stale: Vec<String> = cfg
                .bindings
                .iter()
                .filter(|(c, sid)| *c != chat_id && sid.as_str() == session_id)
                .map(|(c, _)| c.clone())
                .collect();
            for old in stale {
                cfg.bindings.remove(&old);
                self.im_sessions.remove(&old);
            }

            // 绑定前飞书的消息落在 `im-<chat_id>` 里，那些历史不该
            // 留在侧栏上冒充另一个群 —— 并进来，然后把空壳删掉
            let mut msg = format!("已关联到会话「{session_id}」");
            let derived = format!("im-{chat_id}");
            if derived != session_id {
                let from = zex_core::SessionId::from(derived.as_str());
                if self.store.get_session(&from).ok().flatten().is_some() {
                    let to = zex_core::SessionId::from(session_id);
                    match self.store.merge_session(&from, &to) {
                        Ok(n) => msg = format!("已关联到会话「{session_id}」，并入 {n} 条历史消息"),
                        Err(e) => msg = format!("关联成功，但历史合并失败：{e}"),
                    }
                    self.reload_session_list();
                }
            }
            self.status = msg;
        }

        if let Err(e) = zex_app::config::save_file_config(&file) {
            self.status = format!("关联保存失败：{e}");
        }
        cx.notify();
    }

    /// 审批请求来了，往绑定的聊天窗口报一声。
    ///
    /// **只通知，不给按钮。** 手机可能丢、可能被旁人看见、锁屏通知还会
    /// 把命令内容显示在屏幕上 —— 审批的信任模型是"坐在电脑前的这个人"，
    /// 手机上点一下不等价。这条在 ADR-011 里定死了。
    ///
    /// 不加这条通知的话，现象是：手机上发了指令，然后什么也不回。
    /// 300 秒后收到一句"被拒绝" —— 而用户从头到尾不知道它在等什么。
    fn notify_im_approval(&self, session: &zex_core::SessionId, req: &ApprovalRequest) {
        let Some(chat_id) = self.chat_for_session(session) else {
            return;
        };
        let Some(channel) = self.im_channels.first().cloned() else {
            return;
        };
        channel.send_text(chat_id, approval_notice(req));
    }

    /// 审批有结果了，也报一声。否则群里只看到"需要确认"，
    /// 永远不知道后来怎么样了。
    fn notify_im_approval_result(&self, tool: &str, approved: bool, session: &str) {
        let Some(chat_id) = self.chat_for_session(&zex_core::SessionId::from(session)) else {
            return;
        };
        let Some(channel) = self.im_channels.first().cloned() else {
            return;
        };
        let text = if approved {
            format!("✅ 已在电脑上批准：{tool}")
        } else {
            format!("❌ 已在电脑上拒绝：{tool}")
        };
        channel.send_text(chat_id, text);
    }

    /// 「新建关联」表单：填 chat_id + 从会话列表里挑一个 + 确定。
    ///
    /// 为什么要有这个表单：绑定是"群 → 会话"的配对，两边都得选。
    /// 只给一个按钮（绑到当前选中）的话，用户要来回切侧栏，
    /// 而 100 个群配起来就是 100 次切换。
    fn render_new_bind_form(&self, cx: &mut Context<Self>) -> AnyElement {
        // 已经关联出去的会话不再列：一个会话只连一个聊天地址
        let taken: Vec<&str> = self.im_sessions.values().map(String::as_str).collect();
        let free: Vec<&SessionItem> = self
            .sessions
            .iter()
            .filter(|s| !taken.contains(&s.id.as_str()))
            .collect();

        let mut form = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(palette().border))
            .bg(rgb(palette().bg_main))
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child("聊天地址（oc_ 群 / ou_ 个人）"),
            )
            .child(Input::new(&self.im_bind_input))
            .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                if free.is_empty() {
                    "所有会话都已关联了聊天".to_string()
                } else {
                    format!("选一个会话（{} 个空闲）", free.len())
                },
            ));

        // 会话列表：可滚，最多十行高。会话数量同样是随数据涨的，
        // 得给它一个上限而不是让它把整页顶开
        let mut list = div()
            .id("im-free-sessions")
            .flex()
            .flex_col()
            .gap_0p5()
            .max_h(px(220.0))
            .overflow_y_scroll();
        for s in &free {
            let picked = self.im_new_bind_session.as_deref() == Some(s.id.as_str());
            let sid = s.id.clone();
            let mut row = div()
                .w_full()
                .px_2()
                .py_1()
                .rounded(px(6.0))
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer()
                .hover(|d| d.bg(rgb(palette().bg_hover)));
            if picked {
                row = row.bg(rgb(palette().brand_soft));
            }
            list = list.child(
                row.child(
                    div()
                        .text_xs()
                        .text_color(rgb(if picked {
                            palette().brand
                        } else {
                            palette().text_dim
                        }))
                        .child(if picked { "●" } else { "○" }),
                )
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(palette().text))
                        .child(s.title.clone()),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.im_new_bind_session = Some(sid.clone());
                        cx.notify();
                    }),
                ),
            );
        }
        form = form.child(list);

        let ready = self.im_new_bind_session.is_some()
            && !self.im_bind_input.read(cx).value().trim().is_empty();
        let mut confirm = Button::new("im-new-confirm").compact().label("确定");
        if ready {
            confirm = confirm.primary();
        }
        form.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_1())
                .child(
                    Button::new("im-new-cancel")
                        .ghost()
                        .compact()
                        .label("取消")
                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.im_new_bind_open = false;
                            this.im_new_bind_session = None;
                            cx.notify();
                        })),
                )
                .child(
                    confirm.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.confirm_new_bind(window, cx)
                    })),
                ),
        )
        .into_any_element()
    }

    /// 确定「新建关联」。
    fn confirm_new_bind(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let addr = self.im_bind_input.read(cx).value().trim().to_string();
        let Some(session) = self.im_new_bind_session.clone() else {
            self.status = "先选一个会话".into();
            cx.notify();
            return;
        };
        if addr.is_empty() {
            self.status = "填一个 chat_id（oc_…）或 open_id（ou_…）".into();
            cx.notify();
            return;
        }
        if !addr.starts_with("oc_") && !addr.starts_with("ou_") {
            self.status = "地址要以 oc_（群/会话）或 ou_（个人）开头".into();
            cx.notify();
            return;
        }

        self.bind_session_to_chat(&addr, &session, cx);
        self.im_new_bind_open = false;
        self.im_new_bind_session = None;
        self.im_bind_input
            .update(cx, |st, cx| st.set_value("", window, cx));
    }

    /// 打开设置页，并且把"要绑哪条会话"定下来。
    ///
    /// 菜单里只有这一项入口 —— 群列表放在设置页是因为那边能滚动、
    /// 能搜索，而菜单项数量会随数据涨，那是菜单不该有的性质。
    fn open_im_binding_for(&mut self, session: &str, cx: &mut Context<Self>) {
        self.im_bind_target = Some(session.to_string());
        self.settings = Some(SettingsTab::Im);
        self.mode = ViewMode::Chat;
        cx.notify();
    }

    /// 这条消息该进哪个会话。
    ///
    /// 两级：先按**会话**（`chat_id`）找，再按**人**（`open_id`）找。
    ///
    /// 为什么允许绑到个人：私聊场景里用户手上只有自己的 open_id
    /// （设置页的白名单里就是这个），根本拿不到单聊的 chat_id。
    /// 群聊绑 chat_id 更合理 —— 整个群进一个会话；绑到人则意味着
    /// "这个人在哪儿说话都进同一个会话"。
    fn resolve_im_session(&self, msg: &zex_im::InboundMessage) -> Option<String> {
        resolve_im_session(&self.im_sessions, &msg.chat_id, &msg.user_id)
    }

    /// 有人在一个"还没关联会话"的群里说话了：告诉他怎么关联。
    ///
    /// 必须回一句，否则用户看到的现象就是"机器人不理我" ——
    /// 而真正的原因是他还没在设置里做过配对。
    fn hint_unbound_chat(&self, msg: &zex_im::InboundMessage) {
        let Some(channel) = self.im_channels.first().cloned() else {
            return;
        };
        let name = msg.chat_name.as_deref().unwrap_or("这个聊天");
        // 群聊给 chat_id，私聊给 open_id：私聊的 chat_id 用户看不到，
        // 报一个他没法对照的 id 等于没报
        let addr = if msg.is_group {
            msg.chat_id.as_str()
        } else {
            msg.user_id.as_str()
        };
        let text = format!(
            "「{name}」还没有关联到任何 Zex 会话，所以我没有执行。\n\n\
             到电脑上：设置 → 连接 → 聊天窗口，或者在那条会话的「⋯」菜单里\
             选「关联到」，把它填进去：\n\
             {addr}\n\n\
             绑好之后在这里说话就会进那个会话，电脑上也能看到。"
        );
        channel.send_text(msg.chat_id.clone(), text);
        tracing::info!(chat_id = %msg.chat_id, "收到未关联会话的群消息，已回复绑定指引");
    }

    /// 把 PC 上说的话同步到绑定的聊天窗口。
    ///
    /// 不加这一步，手机上只看到模型的回答，看不出在回答什么 ——
    /// 双向同步的意义就是两端看到同一段对话。
    ///
    /// 只从 [`Self::dispatch_prompt`] 调用，**不从 IM 那条路径调**：
    /// 飞书来的消息再回显一次，群里就会出现两条一样的。
    fn echo_to_im(&self, session: &zex_core::SessionId, text: &str) {
        let Some(chat_id) = self.chat_for_session(session) else {
            return;
        };
        let Some(channel) = self.im_channels.first().cloned() else {
            return;
        };
        // 标出来源：群里可能不止一个人，"这句话是从电脑上说的"
        // 是个有用的信息
        channel.send_text(chat_id, format!("🖥️ {text}"));
    }

    /// 这个会话是不是要同步到 IM。
    fn is_im_session(&self, session: &zex_core::SessionId) -> bool {
        self.chat_for_session(session).is_some()
    }

    /// 设置页：聊天平台。
    ///
    /// 目前只有飞书一个渠道，但版面按「渠道列表」组织而不是写死一屏 ——
    /// 接第二个平台时这里是加一个区块，不是重排整页。
    fn render_settings_im(&self, cx: &mut Context<Self>) -> AnyElement {
        let field = |label: &str, hint: &str, input: Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child(label.to_string()),
                )
                .child(Input::new(&input))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_dim))
                        .child(hint.to_string()),
                )
        };

        // 状态行：连上了显示绿的，没连上显示原因。
        // 渠道报错时这里往往是唯一能看到原因的地方 —— 长连接的
        // 失败不会弹窗，用户只会觉得"机器人不理我"
        let status_row = match self.im_status.values().next() {
            Some(st) if st.online => div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().size(px(8.0)).rounded_full().bg(rgb(palette().ok)))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().text_muted))
                        .child(format!("已连接（{} · {}）", st.channel, st.detail)),
                )
                .into_any_element(),
            Some(st) => div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().size(px(8.0)).rounded_full().bg(rgb(palette().danger)))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().danger))
                        .child(st.detail.clone()),
                )
                .into_any_element(),
            None => div()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child(if self.im_channels.is_empty() {
                    "未连接"
                } else {
                    "正在连接…"
                })
                .into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .gap_4()
            .p_6()
            .max_w(px(680.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("连接"),
                    )
                    .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                        "把这些渠道接上之后，在外面用手机就能让它干活、看进度。\
                                 桌面关掉时连接会断——助理跑在这台电脑上。",
                    )),
            )
            // 从会话菜单点"关联聊天群…"进来时，明确告诉他在给谁配
            .child(match &self.im_bind_target {
                Some(t) => div()
                    .px_3()
                    .py_2()
                    .rounded(px(8.0))
                    .bg(rgb(palette().brand_soft))
                    .border_1()
                    .border_color(rgb(palette().brand_border))
                    .text_xs()
                    .text_color(rgb(palette().text))
                    .child(format!(
                        "正在为「{}」关联聊天群 —— 在下面点「关联到这个会话」",
                        self.session_title(t)
                    ))
                    .into_any_element(),
                None => div().into_any_element(),
            })
            // ─── 飞书 ───
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_tool))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette().text))
                                    .child("飞书"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .child("长连接，不需要公网地址"),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                        "在飞书开放平台建一个企业自建应用，\n\
                                 拿到凭证填在下面；再在「事件与回调」里选\n\
                                 「使用长连接接收事件」，订阅「接收消息」。",
                    ))
                    .child(field(
                        "App ID",
                        "应用凭证页面里 `cli_` 开头那一串",
                        self.im_app_id.clone(),
                    ))
                    .child(field(
                        "App Secret",
                        "会明文存进 ~/.zex/config.json —— 这台电脑上其他程序读得到",
                        self.im_app_secret.clone(),
                    ))
                    .child(field(
                        "允许的用户",
                        "只认这里列出的 open_id。留空等于谁都不许用；\
                         新用户发消息时机器人会把他的 open_id 回给他，抄过来加进去",
                        self.im_allowed.clone(),
                    ))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(status_row)
                            .child(div().flex_1())
                            .child(
                                Button::new("im-save")
                                    .primary()
                                    .compact()
                                    .label(if self.im_channels.is_empty() {
                                        "保存并连接"
                                    } else {
                                        "重新连接"
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                        this.connect_im(window, cx);
                                    })),
                            ),
                    ),
            )
            .child({
                // 每个聊天窗口一行：现在绑到哪个会话、要不要绑
                let chats = self.im_chats();
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_tool))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette().text))
                                    .child("聊天窗口"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .child(format!("{} 个", chats.len())),
                            ),
                    )
                    .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                        "关联之后两边就是同一段对话：飞书里说的进这个会话，\
                         这个会话在电脑上说的也发到那个群。没关联的群各自独立。",
                    ))
                    .child(Input::new(&self.im_chat_filter));

                if chats.is_empty() {
                    card = card.child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_muted))
                            .child("还没有。在飞书里给机器人发一句话就会出现。"),
                    );
                }

                for (chat_id, title, bound) in chats {
                    let is_bound = bound.is_some();
                    let label = if is_bound {
                        "解绑"
                    } else {
                        "关联到这个会话"
                    };
                    let head = if is_bound {
                        title.clone()
                    } else {
                        format!("{title}（独立会话）")
                    };
                    card = card.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .py_2()
                            .border_t_1()
                            .border_color(rgb(palette().border_soft))
                            .child(div().text_xs().text_color(rgb(palette().text)).child(head))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .child(format!("chat_id: {chat_id}")),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Button::new(ElementId::Name(
                                            format!("im-bind-{chat_id}").into(),
                                        ))
                                        .compact()
                                        .label(label)
                                        .on_click(
                                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                                this.toggle_chat_binding(&chat_id, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        div().text_xs().text_color(rgb(palette().text_dim)).child(
                                            {
                                                let target =
                                                    self.session_title(&self.im_bind_session());
                                                if is_bound {
                                                    format!("已关联到「{target}」")
                                                } else {
                                                    format!("将关联到「{target}」")
                                                }
                                            },
                                        ),
                                    ),
                            ),
                    );
                }

                // 手动填地址：列表只收录"发过消息的"，而用户常常想
                // 先把群配好再让人来用
                card = card.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pt_3()
                        .border_t_1()
                        .border_color(rgb(palette().border_soft))
                        .child(if self.im_new_bind_open {
                            self.render_new_bind_form(cx)
                        } else {
                            Button::new("im-new-bind")
                                .compact()
                                .label("＋ 新建关联")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.im_new_bind_open = true;
                                    this.im_new_bind_session = None;
                                    this.im_bind_input
                                        .update(cx, |st, cx| st.set_value("", window, cx));
                                    cx.notify();
                                }))
                                .into_any_element()
                        }),
                );

                card
            })
            .into_any_element()
    }

    fn render_settings_extension(&self, cx: &mut Context<Self>) -> AnyElement {
        let dir = zex_extension::extensions_dir();
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .max_w(px(820.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("应用"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("ext-rescan")
                            .ghost()
                            .compact()
                            .label("重新扫描")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.extensions = zex_extension::scan_default();
                                this.status = format!("已扫描到 {} 个应用", this.extensions.len());
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!("目录：{}", dir.display())),
            )
            .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                "每个应用是一个子目录，里面放 gpui-shell.json（id / name / entry）、\
                         脚本入口，以及可选的 icon.svg（侧边栏显示的那个图标）。\
                         脚本里用 `import { ask } from \"zex.<id>\"` 调用 agent；\
                         示例见仓库 examples/extensions/demo，文档见 docs/EXTENSIONS.md。",
            ));

        if self.extensions.is_empty() {
            return col
                .child(
                    div()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_tool))
                        .p_4()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette().text_muted))
                                .child("还没有任何应用。"),
                        )
                        .child(
                            div()
                                .font_family(MONO)
                                .text_xs()
                                .text_color(rgb(palette().text_dim))
                                .child(format!(
                                    "mkdir -p {}/demo && cd {} && \\\n  echo '{{\"id\":\"demo\",\"name\":\"示例\"}}' > gpui-shell.json && \\\n  touch main.js",
                                    dir.join("demo").display(),
                                    dir.join("demo").display()
                                )),
                        ),
                )
                .into_any_element();
        }

        for ext in &self.extensions {
            let id = ext.id.clone();
            let is_pinned = self.config.pinned_extensions.iter().any(|x| x == &ext.id);
            let open = self
                .right_panel
                .as_ref()
                .is_some_and(|rp| rp.tabs.iter().any(|t| t.key() == format!("ext:{}", ext.id)));
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_main))
                    .p_4()
                    // 图标放在名字左边、和名字同高对齐；没有就不占位
                    .children(app_icon(ext.icon.as_ref(), 28.0, palette().text_muted))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(palette().text))
                                            .child(ext.name.clone()),
                                    )
                                    .child(pill(
                                        ext.id.clone(),
                                        palette().bg_hover,
                                        palette().text_muted,
                                    )),
                            )
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .truncate()
                                    .child(ext.dir.display().to_string()),
                            )
                            // 能力申请：模型也能写清单，所以"它想要什么"
                            // 必须摆在用户眼前，而不是埋在 JSON 里
                            .child({
                                let req = &ext.request;
                                // 已生效的那部分先摆出来。存储是**全局**授予的
                                // （宿主只开这一个能力），所以不管清单要不要，
                                // 每个应用都能用 —— 不写清楚，用户会以为
                                // "没申请就等于用不了"。
                                let live = div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_muted))
                                    .child(format!(
                                        "已生效：本地存储（全局共享）+ SQLite（每个应用一份，{}）；网络按清单白名单，需批准",
                                        zex_extension::catalog::state_dir()
                                            .join(zex_extension::store_db::DB_DIR)
                                            .display()
                                    ));
                                if req.is_empty() {
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text_dim))
                                                .child("未申请任何能力"),
                                        )
                                        .child(live)
                                } else {
                                    let broad = req.broad();
                                    // 网络三态：没问过 / 明确拒绝 / 允许了这几条
                                    let net_state = match self
                                        .config
                                        .network_grants
                                        .get(&ext.id)
                                    {
                                        None => None,
                                        Some(list) if list.is_empty() => Some(Vec::new()),
                                        Some(list) => Some(list.clone()),
                                    };
                                    let mut line = div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .flex_wrap()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(if broad.is_empty() {
                                                    palette().text_muted
                                                } else {
                                                    palette().danger
                                                }))
                                                .child(format!("申请：{}", req.summary())),
                                        );
                                    if !broad.is_empty() {
                                        line = line.child(pill(
                                            format!("宽授权：{}", broad.join("、")),
                                            palette().danger_soft,
                                            palette().danger,
                                        ));
                                    }
                                    line.child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(match &net_state {
                                                Some(list) if !list.is_empty() => palette().ok,
                                                Some(_) => palette().danger,
                                                None => palette().text_dim,
                                            }))
                                            .child(match &net_state {
                                                Some(list) if !list.is_empty() => format!(
                                                    "· 已允许联网：{}",
                                                    list.join("、")
                                                ),
                                                Some(_) => "· 已拒绝联网".to_string(),
                                                None => "· 联网未确认".to_string(),
                                            }),
                                    )
                                    .child(live)
                                }
                            }),
                    )
                    .child(div().flex_1())
                    // 网络的允许 / 撤销：只有真申请了网络才出现，否则是废按钮
                    .child({
                        let id = ext.id.clone();
                        // 没有网络申请的就不给按钮：批准一个用不到的权限没意义
                        let needs = !ext.request.network_hosts.is_empty();
                        let approved = self
                            .config
                            .network_grants
                            .get(&ext.id)
                            .map(|l| !l.is_empty())
                            .unwrap_or(false);
                        if needs {
                            div()
                                .text_xs()
                                .px_2()
                                .py_1()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .text_color(rgb(if approved { palette().ok } else { palette().danger }))
                                .hover(|st| st.bg(rgb(palette().bg_hover)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                        this.grant_network(&id, !approved, w, cx);
                                    }),
                                )
                                .child(if approved { "撤销联网" } else { "允许联网" })
                        } else {
                            div()
                        }
                    })
                    // 剪贴板的允许 / 撤销：同样只在真申请了才出现。
                    // 与网络并列而不是合成一个"权限"按钮：用户撤销某一个
                    // 权限时，不该顺手把另一个也关掉。
                    .child({
                        let id = ext.id.clone();
                        let needs = ext.request.clipboard_read || ext.request.clipboard_write;
                        let approved = self
                            .config
                            .clipboard_grants
                            .get(&ext.id)
                            .copied()
                            .unwrap_or(false);
                        if needs {
                            div()
                                .text_xs()
                                .px_2()
                                .py_1()
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .text_color(rgb(if approved { palette().ok } else { palette().danger }))
                                .hover(|st| st.bg(rgb(palette().bg_hover)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _: &MouseDownEvent, w, cx| {
                                        this.grant_clipboard(&id, !approved, w, cx);
                                    }),
                                )
                                .child(if approved { "撤销剪贴板" } else { "允许剪贴板" })
                        } else {
                            div()
                        }
                    })
                    // 侧边栏占位开关。放按钮左边、用文字链的样式：
                    // 它是个"设置项"，和右边的"打开"不是一类动作
                    .child({
                        let id = ext.id.clone();
                        let pinned = is_pinned;
                        div()
                            .text_xs()
                            .px_2()
                            .py_1()
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .text_color(rgb(if pinned { palette().ok } else { palette().text_dim }))
                            .hover(|st| st.bg(rgb(palette().bg_hover)).text_color(rgb(palette().brand)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    this.toggle_pin(&id, cx);
                                }),
                            )
                            .child(if pinned {
                                "✓ 已固定到边栏"
                            } else {
                                "固定到边栏"
                            })
                    })
                    .child(
                        Button::new(ElementId::Name(format!("ext-open-{id}").into()))
                            .primary()
                            .compact()
                            .label(if open { "切过去" } else { "打开" })
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.open_extension(&id, window, cx);
                            })),
                    ),
            );
        }

        col.into_any_element()
    }

    fn render_settings_skill(&self, cx: &mut Context<Self>) -> AnyElement {
        let dir = zex_app::skills_dir();
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .max_w(px(780.0))
            .child(
                div()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(palette().text))
                    .child("技能"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_dim))
                    .child(format!("技能目录：{}", dir.display())),
            );

        let skills = self.skills.all();
        if skills.is_empty() {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_tool))
                    .p_4()
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(palette().text))
                            .child("还没有技能。"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(20.0))
                            .text_color(rgb(palette().text_muted))
                            .child(
                                "一个技能是一个目录：在技能目录里建 <名字>/skill.md 就会被加载，\
                                 目录名就是技能名，附件放在同一个目录里。格式见下：",
                            ),
                    )
                    .child(
                        TextView::markdown(
                            ElementId::Name("skill-example".into()),
                            as_code_block(
                                "# ~/.zex/skills/rust-refactor/skill.md\n---\ndescription: 重构 Rust 代码时的检查清单\n---\n\n1. 先跑 cargo check 建立基线\n2. 改完再跑一次，确认没有新增错误\n3. cargo fmt",
                                "markdown",
                            ),
                        )
                        .text_size(px(12.5))
                        .line_height(px(19.0))
                        .text_color(rgb(palette().text))
                        .style(md_style_flat(1.0)),
                    ),
            );
        } else {
            for sk in skills {
                let mut card = div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_main))
                    .p_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .font_family(MONO)
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(palette().text))
                                    .child(sk.name.clone()),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(palette().text_dim))
                                    .child(format!("{} 字", sk.body.chars().count())),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_muted))
                            .child(sk.description.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child(sk.path.display().to_string()),
                    );
                // 正文展开看
                let key = format!("skill-{}", sk.name);
                let open = self.expanded_tools.contains(&key);
                let toggle_key = key.clone();
                card = card.child(
                    div()
                        .text_xs()
                        .text_color(rgb(palette().brand))
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                let k = toggle_key.clone();
                                if !this.expanded_tools.remove(&k) {
                                    this.expanded_tools.insert(k);
                                }
                                cx.notify();
                            }),
                        )
                        .child(if open { "收起正文" } else { "查看正文" }),
                );
                if open {
                    card = card.child(
                        div()
                            .mt_2()
                            .text_xs()
                            .line_height(px(20.0))
                            .text_color(rgb(palette().text))
                            .child(sk.body.clone()),
                    );
                }
                col = col.child(card);
            }
        }

        col.into_any_element()
    }

    /// MCP 页：连接状态 + 配置示例。
    /// 打开 MCP 表单。`name` 为 `None` 表示新增。
    fn open_mcp_form(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let (command, args, env) = match &name {
            Some(n) => match self.config.mcp_servers.get(n) {
                Some(c) => (
                    c.command.clone(),
                    c.args.join(" "),
                    c.env
                        .iter()
                        .map(|(k, v)| format!("{k}={v}"))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                None => Default::default(),
            },
            None => Default::default(),
        };
        let name_val = name.clone().unwrap_or_default();

        self.mf_name
            .update(cx, |st, cx| st.set_value(name_val, window, cx));
        self.mf_command
            .update(cx, |st, cx| st.set_value(command, window, cx));
        self.mf_args
            .update(cx, |st, cx| st.set_value(args, window, cx));
        self.mf_env
            .update(cx, |st, cx| st.set_value(env, window, cx));

        self.mcp_form = Some(name);
        cx.notify();
    }

    /// 保存 MCP 表单。
    ///
    /// 参数与环境变量用空格分隔。含空格的路径（`C:\Program Files\…`）
    /// 这样填会断，那种情况得直接改 `config.json` —— 与其在这里做一个
    /// 半吊子的引号解析器，不如把边界说清楚。
    fn save_mcp_form(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(editing) = self.mcp_form.clone() else {
            return;
        };
        let name = self.mf_name.read(cx).value().trim().to_string();
        let command = self.mf_command.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.status = "填一个服务名，用来在工具列表里区分".into();
            cx.notify();
            return;
        }
        if command.is_empty() {
            self.status = "填要启动的命令，例如 npx 或 uvx".into();
            cx.notify();
            return;
        }
        // 改名之外，撞名一律拒绝：静默覆盖别人配好的服务不是好事
        if editing.as_deref() != Some(name.as_str()) && self.config.mcp_servers.contains_key(&name)
        {
            self.status = format!("已经有名为 `{name}` 的服务了");
            cx.notify();
            return;
        }
        // 改名：把旧键删掉，否则会留下一份重复配置
        if let Some(old) = &editing {
            if old != &name {
                self.config.mcp_servers.remove(old);
            }
        }

        let args_text = self.mf_args.read(cx).value().to_string();
        let env_text = self.mf_env.read(cx).value().to_string();
        let server = match parse_mcp_fields(&command, &args_text, &env_text) {
            Ok(s) => s,
            Err(e) => {
                self.status = e;
                cx.notify();
                return;
            }
        };

        self.config.mcp_servers.insert(name.clone(), server);
        self.mcp_form = None;
        self.persist_config(format!("已保存 MCP 服务 `{name}`"), cx);
        // 立刻试连一次：连不上要现在就知道，而不是等重启后
        self.reconnect_mcp(cx);
    }

    /// 删除一个 MCP 服务。
    fn remove_mcp(&mut self, name: &str, cx: &mut Context<Self>) {
        self.config.mcp_servers.remove(name);
        self.mcp_status.retain(|s| s.name != name);
        self.persist_config(format!("已删除 MCP 服务 `{name}`"), cx);
        self.reconnect_mcp(cx);
    }

    /// MCP 表单。
    fn render_mcp_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let editing = self.mcp_form.clone().flatten();
        let title = match &editing {
            Some(n) => format!("编辑 MCP 服务 · {n}"),
            None => "添加 MCP 服务".into(),
        };

        let field = |label: &str, input: Entity<InputState>, hint: &str| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_muted))
                        .child(label.to_string()),
                )
                .child(Input::new(&input))
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_dim))
                        .child(hint.to_string()),
                )
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .border_1()
            .border_color(rgb(p.brand))
            .bg(rgb(p.bg_main))
            .p_4()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(p.text))
                    .child(title),
            )
            .child(field(
                "服务名",
                self.mf_name.clone(),
                "只用于界面显示，改动等于改名",
            ))
            .child(field(
                "启动命令",
                self.mf_command.clone(),
                "npx、uvx、python 或可执行文件的绝对路径",
            ))
            .child(field(
                "参数",
                self.mf_args.clone(),
                "空格分隔。含空格的路径请直接编辑 config.json",
            ))
            .child(field(
                "环境变量",
                self.mf_env.clone(),
                "可选，空格分隔的 KEY=VALUE",
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1())
                    .child(
                        Button::new("mcp-form-cancel")
                            .ghost()
                            .compact()
                            .label("取消")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.mcp_form = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("mcp-form-save")
                            .primary()
                            .compact()
                            .label("保存")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.save_mcp_form(window, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_settings_mcp(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .flex()
            .flex_col()
            .gap_3()
            .max_w(px(780.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_lg()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("MCP 服务"),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("mcp-add")
                            .ghost()
                            .compact()
                            .icon(IconName::Plus)
                            .label("添加服务")
                            .tooltip("填命令与参数，保存后试连一次")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_mcp_form(None, window, cx);
                            })),
                    )
                    .child(
                        Button::new("mcp-reconnect")
                            .ghost()
                            .compact()
                            .icon(IconName::RefreshCw)
                            .tooltip("重新连接")
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.reconnect_mcp(cx);
                            })),
                    ),
            )
            .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                "每个服务是一个独立子进程，由 Zex 启动并通过 stdio 通信。\
                         增删或改动后，其工具要在重启 Zex 后才进入可用工具集；\
                         连接状态则是立即刷新的。",
            ));

        // 表单打开了就先显示表单，避免它在长列表下面看不见
        if self.mcp_form.is_some() {
            col = col.child(self.render_mcp_form(cx));
        }

        if self.config.mcp_servers.is_empty() && self.mcp_form.is_none() {
            col = col
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_tool))
                        .p_4()
                        .child(
                            div()
                                .text_sm()
                                .text_color(rgb(palette().text))
                                .child("还没有配置 MCP 服务。"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(20.0))
                                .text_color(rgb(palette().text_muted))
                                .child("点右上角「添加服务」填写命令即可。等价的 JSON 形如："),
                        )
                        .child(
                            TextView::markdown(
                                ElementId::Name("mcp-example".into()),
                                as_code_block(
                                    "{\n  \"mcp_servers\": {\n    \"filesystem\": {\n      \"command\": \"npx\",\n      \"args\": [\"-y\", \"@modelcontextprotocol/server-filesystem\", \"/tmp\"]\n    }\n  }\n}",
                                    "json",
                                ),
                            )
                            .text_size(px(12.5))
                            .line_height(px(19.0))
                            .text_color(rgb(palette().text))
                            .style(md_style_flat(1.0)),
                        ),
                );
        } else {
            for (name, cfg) in &self.config.mcp_servers {
                let st = self.mcp_status.iter().find(|s| &s.name == name);
                let (dot, label, bg) = match st {
                    Some(s) if s.ok => (palette().ok, s.detail.clone(), palette().ok_soft),
                    Some(s) => (palette().danger, s.detail.clone(), palette().danger_soft),
                    None => (palette().text_dim, "未连接".to_string(), palette().bg_hover),
                };
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .rounded_lg()
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_main))
                        .p_4()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().size(px(6.0)).rounded_full().bg(rgb(dot)))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(palette().text))
                                        .child(name.clone()),
                                )
                                .child(pill(label, bg, dot))
                                .child(div().flex_1())
                                .child(
                                    Button::new(ElementId::Name(format!("mcp-edit-{name}").into()))
                                        .ghost()
                                        .compact()
                                        .label("编辑")
                                        .on_click(cx.listener({
                                            let n = name.clone();
                                            move |this, _: &ClickEvent, window, cx| {
                                                this.open_mcp_form(Some(n.clone()), window, cx);
                                            }
                                        })),
                                )
                                .child(
                                    Button::new(ElementId::Name(format!("mcp-del-{name}").into()))
                                        .ghost()
                                        .compact()
                                        .label("删除")
                                        .on_click(cx.listener({
                                            let n = name.clone();
                                            move |this, _: &ClickEvent, _w, cx| {
                                                this.remove_mcp(&n, cx);
                                            }
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .font_family(MONO)
                                .text_xs()
                                .text_color(rgb(palette().text_muted))
                                .child(format!("{} {}", cfg.command, cfg.args.join(" "))),
                        ),
                );
            }
        }

        col.into_any_element()
    }

    /// 重新连一遍 MCP 服务。
    fn reconnect_mcp(&mut self, cx: &mut Context<Self>) {
        let cfg = self.config.clone();
        self.status = "重连 MCP…".into();
        let task = cx
            .background_executor()
            .spawn(async move { zex_app::connect_mcp_servers(&cfg) });
        cx.spawn(async move |this, cx| {
            let (_tools, status, _hub) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.mcp_status = status;
                this.status = "MCP 已更新".into();
                cx.notify();
            });
        })
        .detach();
    }

    fn render_settings_about() -> AnyElement {
        let rows: [(&str, String); 3] = [
            ("版本", env!("CARGO_PKG_VERSION").to_string()),
            ("配置目录", zex_app::config_dir().display().to_string()),
            (
                "工作目录",
                std::env::current_dir()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
            ),
        ];
        let mut col = div().flex().flex_col().gap_3().max_w(px(780.0)).child(
            div()
                .text_lg()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(palette().text))
                .child("关于"),
        );
        for (k, v) in rows {
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .w(px(90.0))
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child(k),
                    )
                    .child(div().text_xs().text_color(rgb(palette().text)).child(v)),
            );
        }
        col.into_any_element()
    }

    /// 侧边栏底部的扩展入口：一个固定入口 + 已固定的扩展。
    ///
    /// 为什么放在会话列表下面而不是上面：会话是主线，扩展是工具。
    /// 工具压在底部、只露已固定那几个，才不至于把会话标题挤走。
    ///
    /// 没固定任何扩展时也保留"扩展"这一行 —— 它是这个功能唯一的常驻入口，
    /// 藏起来的话用户永远找不到第二次。
    fn render_sidebar_extensions(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut col = div()
            .id("sidebar-apps-scroll")
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .pt_2()
            .pb_2()
            // 上限取可用高度的四成 + 内部滚动：窗口压矮时这一块跟着收，
            // 而不是死守 280px 把上面挤没。正常窗口下内容（入口 + 几个
            // 固定扩展）远不到四成，等于没有上限
            .max_h(relative(0.4))
            .overflow_y_scroll()
            .border_t_1()
            .border_color(rgb(palette().border_soft));

        let collapsed = self.config.apps_collapsed;

        // 入口行：左边箭头折叠/展开，其余部分去扩展设置页。
        //
        // 两个动作挤在一行里，所以箭头必须自己吃掉点击（stop_propagation）：
        // 否则点折叠时会顺手把设置页打开，用户以为点错了
        col = col.child(
            div()
                .w_full()
                .h(px(32.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .text_sm()
                .text_color(rgb(palette().text_muted))
                .cursor_pointer()
                .hover(|s| s.bg(rgb(palette().bg_hover)))
                .child(
                    div()
                        .flex_none()
                        .w(px(14.0))
                        .flex()
                        .items_center()
                        .child(
                            Icon::new(if collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .text_size(px(12.0))
                            .text_color(rgb(palette().text_dim)),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                cx.stop_propagation();
                                this.config.apps_collapsed = !this.config.apps_collapsed;
                                // 立刻落盘：收起来就是想要它一直收着，
                                // 只在内存里记着的话下次启动又撑开了
                                let _ = zex_app::save_file_config(&this.config);
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    Icon::new(IconName::Blocks)
                        .text_size(px(14.0))
                        .text_color(rgb(palette().text_dim)),
                )
                .child("应用")
                .child(div().flex_1())
                // 已固定几个，就在右边标几个：一眼看出还有没有空位
                .child(div().text_xs().text_color(rgb(palette().text_dim)).child(
                    match self.config.pinned_extensions.len() {
                        0 => String::new(),
                        n => format!("{n} 个"),
                    },
                ))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                        this.settings = Some(SettingsTab::Extension);
                        cx.notify();
                    }),
                ),
        );

        // 已固定的扩展。配置里有、目录里没了的一律跳过（卸载后残留）
        //
        // 折叠起来就一条都不画：连"应用"这一行都留着，是因为它还是
        // 进设置页的入口 —— 折叠的是列表，不是入口本身
        for ext in self.extensions.iter().filter(|_| !collapsed) {
            if !self.config.pinned_extensions.iter().any(|x| x == &ext.id) {
                continue;
            }
            let id = ext.id.clone();
            let open = self
                .right_panel
                .as_ref()
                .is_some_and(|rp| rp.tabs.iter().any(|t| t.key() == format!("ext:{id}")));
            let mut row = div()
                .w_full()
                .h(px(32.0))
                .rounded(px(8.0))
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .text_sm()
                .cursor_pointer()
                .text_color(rgb(if open {
                    palette().text
                } else {
                    palette().text_muted
                }));
            // 已经开着的那一页给个底色，和会话列表的选中态一致
            if open {
                row = row.bg(rgb(palette().bg_hover));
            }
            col = col.child(
                row.hover(|s| s.bg(rgb(palette().bg_hover)))
                    .child(
                        match app_icon(
                            ext.icon.as_ref(),
                            14.0,
                            if open {
                                palette().brand
                            } else {
                                palette().text_muted
                            },
                        ) {
                            // 有 icon.svg 就画它；没有就退回原作那个小圆点，
                            // 让老应用（和手写的半成品）看起来不像是坏了
                            Some(icon) => icon,
                            None => div()
                                .size(px(6.0))
                                .rounded_full()
                                .flex_none()
                                .bg(rgb(if open {
                                    palette().brand
                                } else {
                                    palette().text_dim
                                }))
                                .into_any_element(),
                        },
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(ext.name.clone()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                            // 设置页开着就先收起来，否则面板被盖住、点了像没反应
                            this.settings = None;
                            this.open_extension(&id, window, cx);
                        }),
                    ),
            );
        }

        col.into_any_element()
    }

    /// 会话列表 + 底部「还有更多」的提示。
    ///
    /// 提示只在**确实还有内容没露出来**时出现：滚动偏移量的 y 是负值
    /// （gpui 把滚动范围 clamp 在 `[-max, 0]`），所以"离底部还有距离"
    /// 等价于 `offset.y > -max.y`。没有 max 时（内容没溢出）两者都是 0，
    /// 判断自然不成立，不必单独排除。
    fn render_session_list(&self, list: gpui::Div, cx: &mut Context<Self>) -> AnyElement {
        let offset = self.session_scroll.offset().y;
        let max = self.session_scroll.max_offset().y;
        let has_more = max > px(0.0) && offset > -max + px(2.0);

        let mut wrap = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .id("session-list-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .track_scroll(&self.session_scroll)
                    .child(list),
            );

        if has_more {
            // 一层从透明渐到侧栏底色的遮罩 + 一个小箭头。
            //
            // 不裁剪的滚动区看起来是"列表到这里就结束了"，用户不会想到
            // 还能往下滚 —— 遮罩把最后一行"切"出一个软边，箭头明说还有。
            // 点它直接滚到底，省得用户一点点蹭。
            // 侧栏透明时遮罩也要半透明：实色渐变会在背景图上糊出一块
            // 与周围不同的色斑，比不做渐隐更显眼
            let solid: gpui::Hsla = rgb(palette().bg_sidebar).into();
            let bg = if theme::background().is_some_and(|b| b.scope.covers_sidebar()) {
                solid.alpha(0.82)
            } else {
                solid
            };
            wrap = wrap.child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .bottom_0()
                    .h(px(40.0))
                    .flex()
                    .items_end()
                    .justify_center()
                    .pb_1()
                    .cursor_pointer()
                    .bg(gpui::linear_gradient(
                        180.0,
                        gpui::linear_color_stop(bg.alpha(0.0), 0.0),
                        gpui::linear_color_stop(bg, 0.9),
                    ))
                    .child(
                        Icon::new(IconName::ChevronDown)
                            .text_size(px(14.0))
                            .text_color(rgb(palette().text_dim)),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.session_scroll.scroll_to_bottom();
                            cx.notify();
                        }),
                    ),
            );
        }

        wrap.into_any_element()
    }

    /// 侧栏的毛玻璃层：预先模糊的底图 + 一层雾面。
    ///
    /// GPUI 没有实时 backdrop blur（`blur_radius` 只用于 box-shadow），
    /// 所以这里用的是加载时算好的另一张模糊图，只取铺在侧栏那一条。
    ///
    /// 雾面那层不是多余的：只有模糊图时看着像"一张没对上焦的照片"，
    /// 压一层半透明的侧栏底色之后才像磨砂玻璃。它顺带压住了侧栏和主区域
    /// 之间的色差 —— 两边是同一张图的两段，但缩放比例不同（侧栏 240px 宽
    /// 对整窗），边界处本来会有明显跳变。
    fn render_sidebar_glass(&self) -> Option<AnyElement> {
        if !theme::background().is_some_and(|b| b.scope.covers_sidebar()) {
            return None;
        }
        self.render_glass(palette().bg_sidebar)
    }

    /// 右侧面板的毛玻璃层。`scope` 不是 `all` 时保持实色 ——
    /// 面板上跑的是别人写的应用界面，底下透一张照片会让它显得飘。
    fn render_panel_glass(&self) -> Option<AnyElement> {
        if !theme::background().is_some_and(|b| b.scope.covers_panel()) {
            return None;
        }
        self.render_glass(palette().bg_main)
    }

    /// 毛玻璃层本体：预先模糊的底图 + 一层雾面。
    ///
    /// 侧栏和右侧面板共用同一张模糊图（缓存键一样），区别只在雾面颜色 ——
    /// 各自压自己的容器底色，才不会出现"侧栏那层灰"糊到面板上。
    fn render_glass(&self, fog: u32) -> Option<AnyElement> {
        let spec = theme::background()?;
        if spec.blur <= 0.0 {
            return None;
        }
        let key = format!("{}#blur", spec.image.to_string_lossy());
        let img = match self.shown_images.get(&key) {
            Some(ShownImage::Ready(img)) => img.clone(),
            // 还在算 / 算失败：退回半透明的普通侧栏，不阻塞渲染
            _ => return None,
        };
        Some(
            div()
                .absolute()
                .inset_0()
                .size_full()
                .child(
                    gpui::img(gpui::ImageSource::Image(img))
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(gpui::ObjectFit::Cover),
                )
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .size_full()
                        .bg(rgb(fog).alpha(GLASS_FOG)),
                )
                .into_any_element(),
        )
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut list = div().flex().flex_col().gap_1().px_3();

        for s in &self.sessions {
            let active = s.id == self.active_session;
            let is_renaming = self.renaming.as_deref() == Some(s.id.as_str());

            // 每行一个独立的 group：同名 group 会让 hover 一行点亮全部行
            let group = format!("item-{}", s.id);
            let mut row = div()
                .w_full()
                .h(px(34.0))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(6.0))
                .relative()
                .group(group.clone());

            if active {
                // 选中态 = 浅底 + 左侧一条 3px 品牌色。
                // 只靠底色的话，在浅灰侧栏上几乎看不出选中的是哪一行
                row = row.bg(rgb(palette().bg_hover)).child(
                    div()
                        .absolute()
                        .left_0()
                        .top(px(7.0))
                        .bottom(px(7.0))
                        .w(px(3.0))
                        .rounded_full()
                        .bg(rgb(palette().brand)),
                );
            }

            if is_renaming {
                // 就地重命名：复用这一行的位置，不弹窗
                row = row
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(Input::new(&self.rename_input)),
                    )
                    .child(Button::new("rename-ok").primary().label("✓").on_click(
                        cx.listener(|this, _: &ClickEvent, _w, cx| this.commit_rename(cx)),
                    ));
            } else {
                let color = if active {
                    palette().text
                } else {
                    palette().text_muted
                };

                // 正在跑任务的会话打个点。内核支持并行，切走之后用户
                // 就看不见那边了 —— 没有这个标记，等于把并行任务忘了
                if self.running_sessions.contains(&s.id) {
                    row = row.child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .rounded_full()
                            .flex_shrink_0()
                            .bg(rgb(palette().brand)),
                    );
                }

                let mut title = div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_sm()
                    .text_color(rgb(color))
                    .child(s.title.clone());

                // 可点 = 不是当前会话，**或者**当前停在工作台/自动任务上。
                // 后一种情况里会话确实"已选中"（侧栏还亮着），但人看的是
                // 别的页面 —— 只按 `active` 判断的话，点它会一点反应也没有。
                if !active || self.mode != ViewMode::Chat {
                    let id = s.id.clone();
                    let tx = self.cmd_tx.clone();
                    let switching = !active;
                    title = title.cursor_pointer().on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, _window, cx| {
                            // 已经是当前会话就别再发切换命令：
                            // 那会把消息重新载入一遍，滚动位置也跟着回到顶部
                            if switching {
                                let _ = tx.try_send(UiCommand::SwitchSession {
                                    session: zex_core::SessionId::from(id.clone()),
                                });
                                this.status = "切换中…".into();
                            }
                            // 设置页开着的话先收起来：用户点会话就是想看对话
                            this.settings = None;
                            this.mode = ViewMode::Chat;
                            cx.notify();
                        }),
                    );
                }

                // 只显示标题，不再显示时间；⋯ 绝对定位在右端，
                // 平时不可见，hover 时才浮出来 —— 不占布局宽度，
                // 标题能用满整行（侧栏只有 240px）。
                let g_menu = group.clone();
                row = row.child(title.pr(px(20.0))).child(
                    div()
                        .absolute()
                        .top_0()
                        .right_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .invisible()
                        .group_hover(g_menu, |st| st.visible())
                        .child(self.render_item_menu(&s.id, cx)),
                );
            }

            list = list.child(row);
        }

        // 背景图铺到侧栏时，这里不能再有底色：不透明的一层会把图挡在外面。
        // 边界线保留 —— 侧栏和主区域之间还是需要一条分界，否则两块内容
        // 会糊成一片
        let bg_spec = theme::background();
        let sidebar_transparent = bg_spec.as_ref().is_some_and(|b| b.scope.covers_sidebar());

        div()
            .w(px(240.0))
            .h_full()
            .flex()
            .flex_col()
            // 装了毛玻璃层时要用绝对定位，得有参照
            .relative()
            .bg(if sidebar_transparent {
                // 用一个透明色而不是 `transparent_black()`：后者是 `Hsla`，
                // 和 `rgb()` 的 `Rgba` 拼不成同一个类型
                rgb(palette().bg_sidebar).alpha(0.0)
            } else {
                rgb(palette().bg_sidebar)
            })
            .border_r_1()
            .border_color(rgb(palette().border))
            // 毛玻璃层：绝对定位，不占布局，画在所有内容下面
            .children(self.render_sidebar_glass())
            // 品牌挪到标题栏了，这里直接从"新建会话"开始
            .child(
                div().px_3().pt_2().pb_3().child(
                    div()
                        .w_full()
                        .h(px(38.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(rgb(palette().border))
                        .bg(rgb(palette().bg_main))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .text_sm()
                        .text_color(rgb(palette().text))
                        // 「＋ 新建会话」下面补一个回工作台的入口：
                        // 顶栏删掉之后，看进度/进度的首页就没地方进了
                        .child(div().text_base().child("＋"))
                        .child("新建任务")
                        .cursor_pointer()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _window, cx| {
                                let tx = this.cmd_tx.clone();
                                this.status = "新建中…".into();
                                this.settings = None;
                                this.mode = ViewMode::Chat;
                                cx.spawn(async move |_this, _cx| {
                                    let _ = tx.send(UiCommand::NewSession).await;
                                })
                                .detach();
                                cx.notify();
                            }),
                        ),
                ),
            )
            // 工作台与自动任务是两块"主区域"，直接放在一级：
            // 它们不是"工作空间"里的子项，加一层小标题只是多一行灰字。
            // 工作台在前 —— 它是首页，进得比配置定时任务勤。
            //
            // 工作台入口：顶栏去掉之后，首页没有别的路可走了。
            // 不留 pb：它和自动任务是同一组入口，贴在一起才像一块；
            // 中间空出一条缝会被读成两个不相干的区域。
            .child(
                div().px_2().child(
                    div()
                        .w_full()
                        .h(px(34.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        // 图标落在 12px：与「最近会话」标题、会话行的底色
                        // 起点在同一条竖线上。再往里缩就会显得这两块"凹"进去
                        .px_1()
                        .text_sm()
                        .text_color(rgb(if self.mode == ViewMode::Dashboard {
                            palette().brand
                        } else {
                            palette().text_muted
                        }))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(palette().bg_hover)))
                        .child(
                            Icon::default()
                                .path("icons/layout-dashboard.svg")
                                .text_size(px(14.0)),
                        )
                        .child("工作台")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _window, cx| {
                                this.mode = ViewMode::Dashboard;
                                this.settings = None;
                                cx.notify();
                            }),
                        ),
                ),
            )
            // 自动任务：侧栏只放入口，不列任务 —— 任务会长，
            // 而一行里也表达不了"下次什么时候跑"
            .child(
                div().px_2().pb_1().child(
                    div()
                        .w_full()
                        .h(px(34.0))
                        .rounded(px(8.0))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_1()
                        .text_sm()
                        .text_color(rgb(if self.mode == ViewMode::Automations {
                            palette().brand
                        } else {
                            palette().text_muted
                        }))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(palette().bg_hover)))
                        .child(
                            Icon::new(IconName::Clock3)
                                .text_size(px(14.0))
                                .text_color(rgb(palette().text_dim)),
                        )
                        .child("定时任务")
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _ev, _window, cx| {
                                this.mode = ViewMode::Automations;
                                this.settings = None;
                                this.automation_draft = None;
                                this.reload_automations(cx);
                            }),
                        ),
                ),
            )
            .child(section_label("最近会话"))
            // 会话多到放不下时在这一块内部滚动。
            //
            // 少了 `overflow_y_scroll`，`flex_1` 只是把容器压小，里面的行
            // 照样按自己的高度画出去 —— 直接盖在下面的应用列表上。
            // `min_h(px(0))` 是配套的：不置零的话 flex 项的最小高度是
            // 内容高度，压不下去，等于没压
            .child(self.render_session_list(list, cx))
            // 扩展入口 + 已固定的扩展
            .child(self.render_sidebar_extensions(cx))
            // 底部图标
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_t_1()
                    .border_color(rgb(palette().border_soft))
                    .child(
                        div()
                            .cursor_pointer()
                            .hover(|s| s.text_color(rgb(palette().text)))
                            .text_color(rgb(if self.settings.is_some() {
                                palette().text
                            } else {
                                palette().text_muted
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    // 再点一次收起，省得去找返回键
                                    this.settings = match this.settings {
                                        Some(_) => None,
                                        None => Some(SettingsTab::Model),
                                    };
                                    if this.settings == Some(SettingsTab::Model) {
                                        this.ensure_catalog(cx);
                                    }
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(IconName::Settings).text_size(px(15.0))),
                    )
                    .child(
                        div()
                            .cursor_pointer()
                            .hover(|s| s.text_color(rgb(palette().text)))
                            .text_color(rgb(palette().text_muted))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                    this.settings = Some(SettingsTab::About);
                                    cx.notify();
                                }),
                            )
                            .child(Icon::new(IconName::Info).text_size(px(15.0))),
                    ),
            )
            .into_any_element()
    }

    /// 空会话的引导页。
    ///
    /// 新开一个会话时整片是白的：输入框在底下，但用户不知道这个框能吃多少
    /// 东西 —— 它既能读文件、跑命令，也能把活派给几个智能体并行去做。
    /// 与其让他去猜，不如给四句话，点一下就是一次真实的请求。
    fn render_empty_state(&self, cx: &mut Context<Self>) -> AnyElement {
        // (卡片标题, 点下去真正发出去的那句话)
        const SUGGESTIONS: [(&str, &str); 4] = [
            (
                "分析这个项目",
                "读一遍这个仓库，说说它是做什么的、结构怎么分的、依赖有没有明显问题",
            ),
            (
                "整理日志",
                "把 /tmp 里的日志读一遍，提炼出关键报错和它们各自的原因",
            ),
            (
                "跑测试并修复",
                "跑一遍测试，把失败的用例修到通过，修完告诉我都改了什么",
            ),
            (
                "写点东西",
                "帮我起草一封邮件，语气正式但不生硬，收件人是项目负责人",
            ),
        ];

        let mut grid = div().flex().flex_wrap().gap_2().w_full().max_w(px(620.0));
        for (i, (title, prompt)) in SUGGESTIONS.iter().enumerate() {
            // 两列：620 宽减去中间 8px 的间隔，一张卡正好 306
            let prompt_owned = prompt.to_string();
            let prompt_for_send = prompt_owned.clone();
            grid = grid.child(
                div()
                    .id(ElementId::Name(format!("empty-sug-{i}").into()))
                    .w(px(306.0))
                    .p_3()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(rgb(palette().border_soft))
                    .bg(rgb(palette().bg_main))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .cursor_pointer()
                    .hover(|d| {
                        d.border_color(rgb(palette().border))
                            .bg(rgb(palette().bg_result))
                    })
                    // 悬停/点击都只改边框底色，不加位移：卡片在网格里，
                    // 一移位整行都跟着抖
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(palette().text))
                            .child(*title),
                    )
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(18.0))
                            .text_color(rgb(palette().text_muted))
                            .child(prompt_owned),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _ev, window, cx| {
                            // 只填不发：直接替用户按下回车太自作主张，
                            // 他多半还想改两个字
                            let text = prompt_for_send.clone();
                            this.input
                                .update(cx, |st, cx| st.set_value(text, window, cx));
                            let handle = this.input.focus_handle(cx);
                            window.focus(&handle, cx);
                            cx.notify();
                        }),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .items_center()
            .gap_5()
            .pb(px(40.0))
            // 上面留白比下面多：视觉重心压在输入框那一侧，
            // 手指（和视线）自然往下走
            .pt(px(64.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .size(px(40.0))
                            .rounded(px(12.0))
                            .bg(rgb(palette().brand))
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_lg()
                            .font_weight(FontWeight::BOLD)
                            // 品牌底上的前景是 `on_brand`，不是"主背景色"。
                            // 浅色主题下两者都是白，看不出差别；深色主题下
                            // bg_main 变黑，这个 Z 就没了
                            .text_color(rgb(palette().on_brand))
                            .child("Z"),
                    )
                    .child(
                        div()
                            .text_size(px(21.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(palette().text))
                            .child("今天想做点什么？"),
                    )
                    .child(
                        div().text_sm().text_color(rgb(palette().text_muted)).child(
                            "能读文件、跑命令、查资料，也能把活拆开交给几个智能体并行去做。",
                        ),
                    ),
            )
            .child(grid)
            .into_any_element()
    }

    fn render_composer(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // 附件条：有东西才占位
        let mut attach_row = div().flex().items_center().gap_2().flex_wrap();
        for (i, a) in self.attachments.iter().enumerate() {
            let is_img = a.image_b64.is_some();
            attach_row = attach_row.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(palette().border))
                    .bg(rgb(palette().bg_tool))
                    .child(div().text_xs().child(if is_img { "🖼" } else { "📄" }))
                    .child(div().text_xs().text_color(rgb(palette().text_muted)).child(
                        if a.name.chars().count() > 24 {
                            let n: String = a.name.chars().take(24).collect();
                            format!("{n}…")
                        } else {
                            a.name.clone()
                        },
                    ))
                    .child(
                        Button::new(SharedString::from(format!("drop-attach-{i}")))
                            .ghost()
                            .icon(Icon::new(IconName::Close))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.attachments.remove(i);
                                cx.notify();
                            })),
                    ),
            );
        }

        // 聚焦时边框变品牌色：输入框是主交互面，得让人一眼看出
        // 现在敲的字会去哪儿
        let focused = self
            .input
            .read(cx)
            .focus_handle(cx)
            .contains_focused(window, cx);
        let border = if focused {
            palette().brand
        } else {
            palette().border
        };

        // 聚焦时在边框外面再加一圈淡蓝光晕。
        //
        // 只把边框换成品牌色，在浅色界面里几乎看不出来：1px 的颜色变化
        // 太轻，用户还是会误以为焦点在别处。光晕是从元素边界往外扩散的，
        // 眼睛对"一整圈渲染"比对一个像素线的色差敏感得多。
        let focus_glow = focused.then(|| {
            vec![
                gpui::BoxShadow::new(px(0.0), px(0.0), rgb(palette().brand).into())
                    .blur_radius(px(8.0))
                    .spread_radius(px(2.0)),
            ]
        });

        let mut composer = div().flex().flex_col().gap_2();

        // 弹出菜单（命令 / 文件 / 历史共用一个渲染）
        if let Some(menu) = self.render_menu(cx) {
            composer = composer.child(menu);
        }

        if !self.attachments.is_empty() {
            composer = composer.child(attach_row);
        }
        // 语音和提交按钮放进输入框内部右下角：它们属于"这条消息"
        // 的一部分，摆在外面会让人以为和输入内容无关。
        let voice_btn = {
            let (icon, danger) = match (&self.recording, self.transcribing) {
                (Some(_), _) => (IconName::Square, true),
                (None, true) => (IconName::LoaderCircle, false),
                _ => (IconName::Mic, false),
            };
            let btn = Button::new("voice")
                .icon(Icon::new(icon))
                .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                    this.toggle_recording(cx);
                }));
            if danger {
                btn.danger().into_any_element()
            } else {
                btn.into_any_element()
            }
        };
        // 发送键始终是发送键。以前执行中会把它换成停止键 —— 想补充一句话
        // 就没地方按了，而"停下来"和"继续说话"本来就是两件事。
        let send_btn = Button::new("send")
            .primary()
            .icon(Icon::new(IconName::ArrowUp))
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.submit(window, cx)))
            .into_any_element();
        // 停止是独立的入口，整个任务生命周期内都在 —— 用 `running` 而不是
        // `streaming`：后者在工具调用期间是空的（见字段注释），按钮会闪
        let stop_btn = self.running.then(|| {
            // 用图标而不是 "■" / "…" 字符：方块字符在各家字体里大小、
            // 基线都不一样，同一行里和旁边的图标按钮对不齐
            let icon = if self.cancelling {
                IconName::LoaderCircle
            } else {
                IconName::Square
            };
            Button::new("stop")
                .danger()
                .icon(Icon::new(icon))
                .tooltip(if self.cancelling {
                    "正在停止…"
                } else {
                    "停止任务"
                })
                .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| this.cancel(cx)))
                .into_any_element()
        });
        // 排队条数写在按钮旁边：用户得知道刚才那句话去哪了。
        //
        // steering 的条目不算：它已经投给正在跑的那一轮，气泡也当场画了，
        // 显示成"排队"会让人以为还没发出去（它只是在等回执划掉）
        let waiting = self.queued.iter().filter(|q| !q.steered).count();
        let queued_badge = (waiting > 0).then(|| {
            div()
                .text_xs()
                .text_color(rgb(palette().text_dim))
                .child(format!("排队 {waiting}"))
                .into_any_element()
        });
        // 模型切换放在输入框内部左下角：它和"这条消息"一起生效，
        // 摆到框外会被当成全局设置。
        let model_picker = if self.editing_model {
            div()
                .w(px(180.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(palette().brand))
                .px_2()
                .py_1()
                .child(Input::new(&self.model_input))
                .into_any_element()
        } else {
            // selected_model 是 `provider/model`；按钮上只留模型名，
            // provider 在菜单里当分组标题
            let cur_full = self
                .selected_model
                .clone()
                .unwrap_or_else(|| format!("{}/{}", self.active_provider, self.model));
            let cur_label = cur_full.split('/').nth(1).unwrap_or(&cur_full).to_string();
            let groups: Vec<(String, Vec<String>)> = self
                .models_by_provider
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let view = cx.entity().downgrade();

            Button::new("switch-model")
                .ghost()
                .label(cur_label)
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, window, cx| {
                    let mut menu = menu;
                    // 一级：provider；二级：这个 provider 下的模型
                    for (provider, models) in groups.iter() {
                        let provider_name = provider.clone();
                        let models = models.clone();
                        let view = view.clone();
                        let cur_full = cur_full.clone();
                        menu = menu.submenu(
                            provider_name.clone(),
                            window,
                            cx,
                            move |submenu, _w, _c| {
                                let mut submenu = submenu;
                                for m in models.iter() {
                                    let full = format!("{provider_name}/{m}");
                                    let selected = full == cur_full;
                                    let view = view.clone();
                                    submenu = submenu.item(
                                        PopupMenuItem::new(m.clone()).checked(selected).on_click(
                                            move |_, _w, cx| {
                                                let full = full.clone();
                                                view.update(cx, |this, cx| {
                                                    this.selected_model = Some(full.clone());
                                                    // 落到会话上：切走再切回来还是这个模型
                                                    let sid = zex_core::SessionId::from(
                                                        this.active_session.clone(),
                                                    );
                                                    let _ =
                                                        this.store.set_session_model(&sid, &full);
                                                    if let Some(item) = this
                                                        .sessions
                                                        .iter_mut()
                                                        .find(|s| s.id == this.active_session)
                                                    {
                                                        item.model = full.clone();
                                                    }
                                                    cx.notify();
                                                })
                                                .ok();
                                            },
                                        ),
                                    );
                                }
                                submenu
                            },
                        );
                    }
                    // 这里原有一个「手动输入模型名…」，去掉了：
                    // 菜单是用来选配置里已经有的东西的，塞一个"自己打字"
                    // 的入口进去，等于把下拉变成了输入框的开关。
                    // 真要手填还有 `/model <名称>`（见 handle_slash）。
                    menu
                })
                .into_any_element()
        };

        // 运行模式：决定这一轮工具调用的放行尺度。
        // 放在模型旁边，因为两者都是"这条消息怎么跑"的开关。
        // 思考强度：和模式并排。它同样是"这一轮怎么干"的选择，
        // 而不是模型本身的属性
        let thinking_picker = {
            let cur = self.thinking;
            let view = cx.entity().downgrade();
            Button::new("thinking-effort")
                .ghost()
                .icon(IconName::Brain)
                .label(cur.label())
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _window, _cx| {
                    let mut menu = menu.min_w(px(220.0));
                    for t in zex_core::ThinkingEffort::all() {
                        let view = view.clone();
                        let selected = t == cur;
                        menu = menu.item(
                            PopupMenuItem::element(move |_w, _c| {
                                let mut row = div().flex().items_start().gap_3().w_full().child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(div().text_sm().child(t.label()))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(palette().text_dim))
                                                .child(t.description()),
                                        ),
                                );
                                if selected {
                                    row = row.child(
                                        Icon::new(IconName::Check)
                                            .text_size(px(14.0))
                                            .text_color(rgb(palette().text_muted)),
                                    );
                                }
                                row
                            })
                            .on_click(move |_, _w, cx| {
                                view.update(cx, |this, cx| {
                                    this.thinking = t;
                                    cx.notify();
                                })
                                .ok();
                            }),
                        );
                    }
                    menu
                })
        };

        let mode_picker = {
            let cur = self.run_mode;
            let view = cx.entity().downgrade();
            Button::new("run-mode")
                .ghost()
                .icon(Icon::default().path(mode_icon_path(cur)))
                .label(cur.label())
                .dropdown_caret(true)
                .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _window, _cx| {
                    // 每项两行：名字 + 一句话。光看名字，
                    // 「自动编辑」和「完全访问」差在哪没人猜得出来。
                    let mut menu = menu.min_w(px(240.0));
                    for m in zex_core::RunMode::all() {
                        let view = view.clone();
                        let selected = m == cur;
                        menu = menu.item(
                            PopupMenuItem::element(move |_w, _c| {
                                let mut row = div()
                                    .flex()
                                    .items_start()
                                    .gap_3()
                                    .w_full()
                                    .child(
                                        Icon::default()
                                            .path(mode_icon_path(m))
                                            .text_size(px(18.0))
                                            .text_color(rgb(palette().text_muted)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.0))
                                            .child(div().text_sm().child(m.label()))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(palette().text_dim))
                                                    .child(m.description()),
                                            ),
                                    );
                                if selected {
                                    row = row.child(
                                        Icon::new(IconName::Check)
                                            .text_size(px(14.0))
                                            .text_color(rgb(palette().text_muted)),
                                    );
                                }
                                row
                            })
                            .on_click(move |_, _w, cx| {
                                view.update(cx, |this, cx| {
                                    this.run_mode = m;
                                    let sid =
                                        zex_core::SessionId::from(this.active_session.clone());
                                    let _ = this.store.set_session_mode(&sid, m);
                                    if let Some(item) = this
                                        .sessions
                                        .iter_mut()
                                        .find(|s| s.id == this.active_session)
                                    {
                                        item.mode = m;
                                    }
                                    this.push_mode_to_kernel(m, cx);
                                    cx.notify();
                                })
                                .ok();
                            }),
                        );
                    }
                    menu
                })
                .into_any_element()
        };

        // 团队入口：只在当前会话真的派过子智能体时出现。
        // 它是「查看」而不是「设置」，所以和模型/模式同一行摆着，
        // 但不带下拉箭头 —— 点开是名单，不是一个可选项。
        let team_entry = {
            let members: Vec<(String, String, String)> = self
                .visible_team()
                .iter()
                .map(|a| (a.id.clone(), a.status.clone(), a.description.clone()))
                .collect();
            if members.is_empty() {
                None
            } else {
                let running = members.iter().filter(|(_, s, _)| s == "执行中").count();
                let label = if running > 0 {
                    format!("团队 {} · {} 进行中", members.len(), running)
                } else {
                    format!("团队 {}", members.len())
                };
                let view = cx.entity().downgrade();
                Some(
                    Button::new("team-menu")
                        .ghost()
                        .icon(Icon::default().path("icons/users.svg"))
                        .label(label)
                        .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _w, _cx| {
                            let mut menu = menu.min_w(px(260.0));
                            for (id, status, desc) in members.iter() {
                                let view = view.clone();
                                let open_id = id.clone();
                                let (id, status, desc) = (id.clone(), status.clone(), desc.clone());
                                menu = menu.item(
                                    PopupMenuItem::element(move |_w, _c| {
                                        let (dot, dot_bg) = match status.as_str() {
                                            "执行中" => (palette().brand, palette().brand_soft),
                                            "已完成" => (palette().ok, palette().ok_soft),
                                            "失败" => (palette().danger, palette().danger_soft),
                                            _ => (palette().text_dim, palette().bg_hover),
                                        };
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .w_full()
                                            .child(div().size(px(6.0)).rounded_full().bg(rgb(dot)))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(id.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .rounded_sm()
                                                    .bg(rgb(dot_bg))
                                                    .text_color(rgb(dot))
                                                    .text_xs()
                                                    .child(status.clone()),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .text_xs()
                                                    .text_color(rgb(palette().text_muted))
                                                    .child(desc.clone()),
                                            )
                                    })
                                    .on_click(
                                        move |_, _w, cx| {
                                            let id = open_id.clone();
                                            view.update(cx, |this, cx| {
                                                this.open_subagent_panel(&id, cx)
                                            })
                                            .ok();
                                        },
                                    ),
                                );
                            }
                            menu
                        })
                        .into_any_element(),
                )
            }
        };

        // 选文件/图片：拖拽之外的第二条入口。
        // 拖拽对触控板和远程桌面都不友好，没有按钮等于没有这个功能。
        let attach_btn = Button::new("pick-attachments")
            .ghost()
            .icon(Icon::default().path("icons/paperclip.svg"))
            .tooltip("添加附件")
            .on_click(cx.listener(|_this, _: &ClickEvent, _w, cx| {
                let rx = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
                    files: true,
                    directories: false,
                    multiple: true,
                    prompt: Some("选择要添加的文件".into()),
                });
                cx.spawn(async move |this, cx| {
                    match rx.await {
                        Ok(Ok(Some(paths))) => {
                            this.update(cx, |this, cx| this.add_attachments(&paths, cx))
                                .ok();
                        }
                        // 用户取消：什么都不做
                        Ok(Ok(None)) => {}
                        // Linux 上没有 xdg-desktop-portal 就会走到这里，
                        // 静默失败的话用户只会觉得「按钮是坏的」
                        Ok(Err(e)) => {
                            this.update(cx, |this, cx| {
                                this.status = format!("打开文件选择器失败：{e}");
                                cx.notify();
                            })
                            .ok();
                        }
                        Err(_) => {}
                    }
                })
                .detach();
            }))
            .into_any_element();

        let mut shell = div()
            .relative()
            .rounded(px(14.0))
            .border_1()
            .border_color(rgb(border))
            .bg(rgb(palette().bg_input));
        // 光晕带一点透明度：纯色外扩会像一块蓝色玻璃罩，压过框里的字
        if let Some(mut glow) = focus_glow {
            for s in glow.iter_mut() {
                s.color = s.color.alpha(0.18);
            }
            shell = shell.shadow(glow);
        }

        composer
            .child(
                shell
                    // 底部给按钮留出空间，文字不会钻到按钮底下
                    .pb(px(44.0))
                    .child(
                        div().px_4().pt_3().child(
                            Textarea::new(&self.input)
                                .appearance(false)
                                .bordered(false)
                                // 图片/文件粘贴统一走这里：键盘 Ctrl+V 与
                                // 右键菜单的 Paste 是两条路径，只有这个钩子
                                // 能同时覆盖（输入框自己只认文本）
                                .on_paste({
                                    let weak = cx.entity().downgrade();
                                    move |item, _window, cx| {
                                        weak.update(cx, |this, cx| this.take_paste(item, cx))
                                            .unwrap_or(false)
                                    }
                                })
                                .h(px(self.composer_height(cx))),
                        ),
                    )
                    // 按钮浮在右下角：它们属于这条消息的一部分，
                    // 摆在框外会让人以为是独立控件
                    .child(
                        div()
                            .absolute()
                            .right(px(10.0))
                            .bottom(px(8.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .children(team_entry)
                            .children(queued_badge)
                            .child(model_picker)
                            .child(voice_btn)
                            .children(stop_btn)
                            .child(send_btn),
                    )
                    // 左下角：模型切换。和右下角的发送键同处框内，
                    // 用户一眼能看出"模型 + 内容"是同一条消息的属性
                    .child(
                        div()
                            .absolute()
                            .left(px(10.0))
                            .bottom(px(8.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(attach_btn)
                            .child(mode_picker)
                            .child(thinking_picker),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("Enter 发送 · Shift+Enter 换行 · @ 引文件 · / 命令"),
                    )
                    .child({
                        // 输入预估 + 已消耗，两件事分开显示
                        let typed = estimate_tokens(&self.input.read(cx).value());
                        let used = self.usage.input_tokens + self.usage.output_tokens;
                        let mut label = String::new();
                        if typed > 0 {
                            label.push_str(&format!("输入约 {typed} · "));
                        }
                        label.push_str(&format!(
                            "已用 {}",
                            if used >= 1000 {
                                format!("{:.1}k", used as f64 / 1000.0)
                            } else {
                                format!("{used}")
                            }
                        ));
                        div()
                            .text_xs()
                            .text_color(if typed > 2000 {
                                rgb(palette().danger)
                            } else {
                                rgb(palette().text_dim)
                            })
                            .child(label)
                    }),
            )
            .into_any_element()
    }

    /// 信息流左侧的定位刻度：每一条用户输入对应一道短横。
    ///
    /// 长对话里想翻回"我说过的那句"只能一路滚，虚拟列表又让人看不出还有
    /// 多远。这条刻度把用户输入抽出来当索引，点一下直接跳过去。
    ///
    /// 只在有两条以上用户输入时出现：一条的时候它没有任何导航价值，
    /// 出现在那儿只是白占一列宽度。
    fn render_nav_rail(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let marks: Vec<(usize, String)> = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(i, m)| match &m.kind {
                MsgKind::User { .. } => {
                    let t = m.text.trim();
                    Some((
                        i,
                        if t.is_empty() {
                            "（图片）".to_string()
                        } else {
                            t.to_string()
                        },
                    ))
                }
                _ => None,
            })
            .collect();

        let mut rail = div()
            // 左边留出间距：紧贴内容区左缘会显得像正文的一部分。
            // 宽度按"最长的条 + 这份间距"给，悬停时才不会被裁
            .w(px(NAV_RAIL_W))
            .pl(px(10.0))
            .h_full()
            .flex_none()
            .flex()
            .flex_col()
            .items_end()
            .pr(px(2.0))
            // 整个「上按钮 + 刻度 + 下按钮」一起垂直居中。
            // 不能让刻度自己 flex_1 撑满：那样按钮会被顶到容器两端，
            // 和中间那截刻度隔着一大片空白，看着像两个不相干的东西
            .justify_center()
            .gap_1()
            .overflow_hidden()
            // 滚轮微调窗口：在刻度上转一下比点按钮细。要拦住冒泡，
            // 否则同一次滚动会同时翻导航条和滚消息流
            .on_scroll(cx.listener(|this, ev: &gpui_kit::ScrollEvent, _w, cx| {
                let dy = match ev.delta {
                    gpui_kit::ScrollDelta::Pixels(p) => f32::from(p.y),
                    gpui_kit::ScrollDelta::Lines(p) => p.y * 40.0,
                };
                let steps = rail_scroll_steps(dy);
                if steps == 0 {
                    return;
                }
                let cur = this.rail_current_start.get() as i64;
                let target = (cur + steps as i64).max(0) as usize;
                this.rail_manual_start.set(Some(target));
                cx.stop_propagation();
                cx.notify();
            }));

        let n = marks.len();
        if n < 2 {
            // 占住宽度，免得只有一条输入时正文左右跳一下
            return rail.into_any_element();
        }

        // 一屏能放多少条：视口高度 × 0.78 大致是消息区（上面有标题栏，
        // 下面有输入框）。再给上下两个翻页按钮各留 22px。
        //
        // 不写死 30：小窗口里 30 条根本放不下，硬塞就会重演"刻度溢出"。
        let avail = (window.viewport_size().height.as_f32() * 0.78).max(240.0);
        let cap = (((avail - 44.0) / RAIL_ROW_H).floor() as usize).clamp(2, RAIL_MAX);
        let w = cap.min(n);

        // 现在读到第几条，用它决定窗口落在哪儿
        let vis = self.scroller.read(cx).logical_scroll_top().item_ix;
        let vis_pos = marks.iter().rposition(|(i, _)| *i <= vis).unwrap_or(0);
        let following = self.scroller.read(cx).is_following_tail();

        // 用户翻过页、而且当前阅读点仍在他的窗口里，就听他的；
        // 一旦读到窗口外面，说明他换地方了，窗口跟过去。
        // 这样"翻回去看几眼"和"继续跟着读"不会互相打架。
        // 阅读位置变了 = 用户滚了消息流，之前手动挪的窗口该作废了。
        // 用 Cell 存是因为 render 拿的是 &self，而这属于渲染期的一次性判定
        let vis_changed = self.rail_last_vis.replace(Some(vis_pos)) != Some(vis_pos);
        if vis_changed {
            self.rail_manual_start.set(None);
        }
        // 夹回合法范围：滚到底之后继续滚会让值一直涨，
        // 往回滚要减很多次才见效
        if let Some(m) = self.rail_manual_start.get() {
            if m > n.saturating_sub(w) {
                self.rail_manual_start.set(Some(n.saturating_sub(w)));
            }
        }
        let start = rail_window_start(n, w, vis_pos, following, self.rail_manual_start.get());
        self.rail_current_start.set(start);

        if start > 0 {
            rail = rail.child(self.render_rail_step(true, start, n, w, cx));
        }

        let mut ticks = div().w_full().flex().flex_col().items_end().gap_1();

        for (idx, text) in marks[start..start + w].iter().cloned() {
            // 气泡里只放开头一段：完整内容看正文去，这里只是"哪一句"的提示
            let preview: String = text.chars().take(160).collect();
            ticks = ticks.child(
                div()
                    .w_full()
                    .h(px(6.0))
                    .flex()
                    .items_center()
                    .justify_end()
                    .child({
                        // group 挂在 HoverCard **外面**：挂在 trigger 上的话，
                        // 鼠标进入的是 HoverCard 那层包装，祖先链上摸不到它，
                        // 短横就不会跟着变长
                        let hovered = self.hovered_mark == Some(idx);
                        div()
                            .w_full()
                            .h(px(10.0))
                            .flex()
                            .items_center()
                            // 左对齐：横条从同一条竖线起头，长短只在右边变化，
                            // 整列看起来才是一把尺子
                            .justify_start()
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                    this.scroller.update(cx, |state, cx| {
                                        state.scroll_to_item(idx, cx);
                                    });
                                }),
                            )
                            .child(
                                // HoverCard 而不是 tooltip：这个 Div 来自
                                // gpui-base，没有 `InteractiveElement::tooltip`
                                HoverCard::new(("nav-mark", idx))
                                    // 关掉组件自带的外壳：它自带一层背景 + 边框，
                                    // 和下面内容自己的框叠在一起就是双层框。
                                    // 关掉之后这个 div 是唯一的视觉，间距也才落在
                                    // "浮层和刻度之间"而不是内容内缩
                                    .appearance(false)
                                    // 浮层开合就是"指针停在这一条上"的信号：
                                    // 这个 Div 来自 gpui-base，既没有 `on_hover`
                                    // 也没有 `tooltip`，`group_hover` 改尺寸也不
                                    // 生效（改 visible 却可以）—— 只能借它的回调
                                    //
                                    // 默认开合延迟是 600ms/300ms，刻度上完全不能用：
                                    // 指过去像没反应，移开了框还杵在那儿
                                    .open_delay(std::time::Duration::ZERO)
                                    // 关也归零：留过 80ms，实际用起来是"鼠标走了
                                    // 框还赖着"，比边缘擦过时的闪烁更烦人
                                    .close_delay(std::time::Duration::ZERO)
                                    .on_open_change({
                                        let weak = cx.entity().downgrade();
                                        move |open: &bool, _window, cx: &mut gpui_kit::App| {
                                            let open = *open;
                                            weak.update(cx, |this, cx| {
                                                if open {
                                                    this.hovered_mark = Some(idx);
                                                } else if this.hovered_mark == Some(idx) {
                                                    this.hovered_mark = None;
                                                }
                                                cx.notify();
                                            })
                                            .ok();
                                        }
                                    })
                                    .anchor(gpui_kit::Anchor::LeftCenter)
                                    .trigger(
                                        // 感应区是**整行**，短横只是画在里面：
                                        // 10×2 的短横自己可点的话，鼠标偏一点
                                        // 就点空了
                                        div()
                                            // 跟着行宽走：rail 有右内边距，
                                            // 写死 20 会比行还宽
                                            .w_full()
                                            .h(px(10.0))
                                            .flex()
                                            .items_center()
                                            .justify_start()
                                            .child({
                                                // 常态一道细灰线，指到哪条哪条变粗、
                                                // 变橙、变长。长度走动画而不是一帧跳变：
                                                // 十几条灰线里突然支棱出一根，太跳
                                                const SHORT: f32 = 13.0;
                                                const LONG: f32 = 20.0;
                                                // id 带上目标状态：状态一变 id 就变，
                                                // 动画才会从头播一次（否则会卡在末尾）
                                                let id = ElementId::Name(
                                                    format!("nav-bar-{idx}-{hovered}").into(),
                                                );
                                                div()
                                                    .h(px(if hovered { 4.0 } else { 2.0 }))
                                                    .rounded_full()
                                                    .bg(rgb(if hovered {
                                                        palette().brand
                                                    } else {
                                                        0xD5D5D1
                                                    }))
                                                    .with_animation(
                                                        id,
                                                        gpui_kit::Animation::new(
                                                            std::time::Duration::from_millis(160),
                                                        )
                                                        .with_easing(|t: f32| {
                                                            // ease-in-out：起止都慢，中间快
                                                            if t < 0.5 {
                                                                2.0 * t * t
                                                            } else {
                                                                let x = -2.0 * t + 2.0;
                                                                1.0 - x * x / 2.0
                                                            }
                                                        }),
                                                        move |el, t| {
                                                            let (from, to) = if hovered {
                                                                (SHORT, LONG)
                                                            } else {
                                                                (LONG, SHORT)
                                                            };
                                                            el.w(px(from + (to - from) * t))
                                                        },
                                                    )
                                            }),
                                    )
                                    .content({
                                        let preview = preview.clone();
                                        move |_, _, _| {
                                            // 外边距加在这一层：浮层本身离刻度
                                            // 25px，而不是内容在自己框里内缩
                                            div()
                                                .ml(px(25.0))
                                                .max_w(px(260.0))
                                                .rounded(px(8.0))
                                                .bg(rgb(palette().bg_main))
                                                .border_1()
                                                .border_color(rgb(palette().border))
                                                .shadow_lg()
                                                .px_3()
                                                .py_2()
                                                .text_sm()
                                                .text_color(rgb(palette().text))
                                                .child(preview.clone())
                                        }
                                    }),
                            )
                    }),
            );
        }
        rail = rail.child(ticks);

        if start + w < n {
            rail = rail.child(self.render_rail_step(false, start, n, w, cx));
        }

        rail.into_any_element()
    }

    /// 导航条滑动窗口的翻页按钮。
    ///
    /// 上/下各一个，点一次挪 [`RAIL_STEP`] 条。到边界时对应的按钮
    /// 根本不渲染 —— 画一个点不动的灰按钮，不如不占那一行。
    fn render_rail_step(
        &self,
        up: bool,
        start: usize,
        n: usize,
        w: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = if up {
            start.saturating_sub(RAIL_STEP)
        } else {
            (start + RAIL_STEP).min(n.saturating_sub(w))
        };
        div()
            .w_full()
            .h(px(20.0))
            .flex()
            .items_center()
            // 左对齐：刻度和按钮都从同一条竖线起头。右对齐会让箭头
            // 比横线往右缩一截，看着像是另一个控件的装饰
            .justify_start()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                    this.rail_manual_start.set(Some(target));
                    cx.notify();
                }),
            )
            .child(
                Icon::new(if up {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                })
                // 刻度的视觉宽度是 13px；图标四周有内边距，字号要给它
                // 留出余量，否则实际画出来比横线窄一圈
                .text_size(px(20.0))
                // 尺寸对上之后左边还差一截：svg 图形自带留白，视觉左缘
                // 比容器左缘靠里。挪回来，箭头才和短横同一条竖线起头
                .ml(px(-4.0))
                .text_color(rgb(palette().text_dim)),
            )
            .into_any_element()
    }

    /// 浮在右下角的完成提示。
    fn render_toasts(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.toasts.is_empty() {
            return div().into_any_element();
        }
        // 贴右上角：右下角是输入框和发送键的地盘，浮在那儿会挡住要点的东西
        let mut col = div()
            .absolute()
            .right(px(20.0))
            .top(px(56.0))
            .flex()
            .flex_col()
            .items_end()
            .gap_2()
            .max_w(px(320.0));
        for t in &self.toasts {
            let accent = match t.kind {
                ToastKind::Done => palette().ok,
                ToastKind::Error => palette().danger,
            };
            let mut card = div()
                .px_3()
                .py_2()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(accent))
                .bg(rgb(palette().bg_main))
                .shadow_lg()
                .text_sm()
                .text_color(rgb(palette().text))
                .child(t.text.clone());
            if let Some(sid) = &t.session {
                let sid = sid.clone();
                let id = t.id;
                card = card.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _ev, _w, cx| {
                        let tx = this.cmd_tx.clone();
                        let _ = tx.try_send(UiCommand::SwitchSession {
                            session: zex_core::SessionId::from(sid.clone()),
                        });
                        this.settings = None;
                        this.mode = ViewMode::Chat;
                        // 点过就走，别让它继续挡着
                        this.toasts.retain(|t| t.id != id);
                        cx.notify();
                    }),
                );
            }
            col = col.child(card);
        }
        col.into_any_element()
    }

    fn render_approval(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(req) = &self.approval else {
            return div().into_any_element();
        };

        let mut actions = div().flex().items_center().gap_2();
        actions =
            actions.child(Button::new("approve").primary().label("批准").on_click(
                cx.listener(|this, _: &ClickEvent, _w, cx| this.respond(true, false, cx)),
            ));
        actions =
            actions.child(Button::new("reject").label("拒绝").on_click(
                cx.listener(|this, _: &ClickEvent, _w, cx| this.respond(false, false, cx)),
            ));
        if req.grantable {
            actions = actions.child(Button::new("always").label("批准并记住此类").on_click(
                cx.listener(|this, _: &ClickEvent, _w, cx| this.respond(true, true, cx)),
            ));
        }
        // 后面还压着几个？写出来，免得用户以为处理完就没事了
        let queued = self.pending_approvals.len();
        let actions = if queued == 0 {
            actions
        } else {
            actions.child(
                div()
                    .text_xs()
                    .text_color(rgb(palette().text_muted))
                    .child(format!("还有 {queued} 个排队")),
            )
        };

        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded_lg()
            .bg(rgb(palette().brand_soft))
            .border_1()
            .border_color(rgb(palette().brand_border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_lg().text_color(rgb(palette().brand)).child("⚠"))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(palette().text))
                                    .child("需要确认"),
                            )
                            .child(pill(
                                format!("{} {}", req.risk.label(), "").trim().to_string(),
                                palette().brand_soft,
                                palette().brand,
                            )),
                    )
                    .child(actions),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(palette().text_muted))
                    .child(req.summary.clone()),
            )
            // 模型自述这条命令要干什么。
            //
            // 标签必须写清楚是"模型说的"：它可能和下面的命令对不上，
            // 让用户以为这是系统的判断就危险了。判断依据永远是命令本身。
            .children(model_says(&req.arguments).map(|d| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(palette().text_dim))
                            .child("模型说它要做什么"),
                    )
                    .child(div().text_sm().text_color(rgb(palette().text)).child(d))
            }))
            .child(match preview_for(&req.tool, &req.arguments) {
                // shell 的命令直接给命令本身：审批时用户要看的是它，
                // 不是 `{"command":"…","description":"…"}` 这一坨
                Some(ToolPreview::Command { text, .. }) => div()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(rgb(palette().bg_tool))
                    .text_sm()
                    .font_family(MONO)
                    .text_color(rgb(palette().text))
                    .child(text)
                    .into_any_element(),
                _ => div()
                    .p_3()
                    .rounded(px(8.0))
                    .bg(rgb(palette().bg_tool))
                    .text_sm()
                    .font_family(MONO)
                    .text_color(rgb(palette().text))
                    .child(compact_args(&req.arguments))
                    .into_any_element(),
            })
            .into_any_element()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 历史回放里的图片没有事件可挂钩子，渲染前补一次
        self.sync_images(cx);
        // 主题换了背景图的话，在这一帧把它读进来
        self.sync_theme_bg(cx);
        // 背景层挂在哪一层由 `scope` 决定：
        // - `main`：挂在主区域内部，侧栏保持自己的底色
        // - `sidebar`：挂到侧栏和主区域的共同容器 `body` 上，侧栏底色转透明
        // 挂在 `root` 上会让背景跑到标题栏下面去 —— root 是竖排（标题栏 + 内容）
        let bg_scope = theme::background().map(|b| b.scope);
        let bg_in_body = bg_scope.is_some_and(|s| s.covers_sidebar());
        // 铺满整窗（含标题栏）时，这一层要挂到 `root` 上 —— 挂在 body 上
        // 就只能在标题栏下面打转，图会在标题栏下沿断掉
        let bg_in_window = bg_scope.is_some_and(|s| s.covers_titlebar());
        let mut theme_bg = self.render_theme_bg();

        // ─── 消息流 ───
        // 交给组件库的虚拟列表：它用 FollowMode::Tail 贴住最新内容，
        // 用户往上翻时不会被强行拽回，翻回底部后自动恢复跟随。
        let weak = cx.entity().downgrade();
        let feed = MessageScroller::new("feed", self.scroller.clone(), move |ix, window, cx| {
            weak.update(cx, |view, cx| view.render_row(ix, window, cx))
                .unwrap_or_else(|_| div().into_any_element())
        })
        // 组件内部每行自带 `pb_8`（32px），加上外层的上下 padding，
        // 两条消息之间能空出近 50px —— 一屏没几轮就滑完了。
        // 这里覆盖掉，压到 6px；真正的视觉分组靠气泡和卡片自身的外形
        .with_row_style(gpui_kit::StyleRefinement::default().pb(px(6.0)))
        // 关掉组件自带的"跳到最新"浮标，下面自己画一个。
        //
        // 原因只有一个：那个浮标的 tooltip 是硬编码英文 "Jump to latest"，
        // 而且没有关掉的入口（`with_jump_button_label` 只能换字，
        // 换不掉那层气泡）。按钮本身有用，要留。
        .jump_button(false)
        .flex_1()
        .min_h(px(0.0))
        // 底色交给外层的 `main`：这里再铺一层不透明的，
        // 主题背景图就被整个盖住了
        .bg(gpui::transparent_black());

        // 左侧定位刻度 + 消息流。
        //
        // 整块**居中**而不是贴着侧栏：贴边时刻度看起来像侧栏的一部分，
        // 而且悬停预览往外一溢出就盖住会话列表。居中之后左边有留白，
        // 预览往哪边展开都不挡东西。
        //
        // `CONTENT_MAX_W` 是正文的阅读上限：再宽，长段落一眼扫不完，
        // 视线要在两端来回跑
        // 空会话不给一片白：换成引导页。虚拟列表本身留着不动，
        // 一旦有消息立刻回到原来的结构
        let feed_row = if self.messages.is_empty() && self.streaming.is_none() {
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .items_center()
                .justify_center()
                .child(self.render_empty_state(cx))
        } else {
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .justify_center()
                .child({
                    let mut wrap = div()
                        .w_full()
                        .max_w(px(CONTENT_MAX_W))
                        .flex()
                        // 浮标要绝对定位到消息流底部中央，得有个定位参照
                        .relative()
                        .child(self.render_nav_rail(window, cx))
                        .child(feed);

                    // 只有"没贴在底部"时才浮出来 —— 一直在的话，
                    // 它压着最后一行正文，反而碍事
                    if !self.scroller.read(cx).is_following_tail() {
                        wrap = wrap.child(
                            div()
                                .absolute()
                                .left_0()
                                .right_0()
                                .bottom(px(18.0))
                                .flex()
                                .justify_center()
                                .child(
                                    Button::new("jump-to-latest")
                                        .secondary()
                                        .icon(IconName::ArrowDown)
                                        .rounded_full()
                                        .border_1()
                                        .border_color(rgb(palette().border))
                                        .bg(rgb(palette().bg_main))
                                        // 不加 tooltip：在中文界面里挂一句英文注释
                                        // 比不解释更糟
                                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                            let scroller = this.scroller.clone();
                                            scroller.update(cx, |st, cx| st.scroll_to_end(cx));
                                        })),
                                ),
                        );
                    }
                    wrap
                })
        };

        // ─── 底部区域 ───
        //
        // 横向边界和信息流完全一致：左边缘让开那一列刻度、再让开行内
        // 留白，右边留同样的空白。之前它铺满了整个可用宽度，比上面
        // 的正文宽出一大截，看着像两个不相干的界面上下叠着
        let mut bottom = div()
            .w_full()
            .max_w(px(CONTENT_MAX_W))
            .flex()
            .flex_col()
            .gap_3()
            .pl(px(NAV_RAIL_W + FEED_PAD_X))
            .pr(px(FEED_PAD_X))
            .pb_5()
            .mx_auto();

        if self.approval.is_some() {
            bottom = bottom.child(self.render_approval(cx));
        }
        bottom = bottom.child(self.render_composer(window, cx));

        let mut root = div()
            .size_full()
            .relative()
            // 拖文件进来：图片进上下文，其它按路径引用
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _window, cx| {
                this.add_attachments(paths.paths(), cx);
            }))
            .key_context(if self.menu_is_open() {
                // 菜单优先：上下键在候选里走
                "Zex ZexMenu"
            } else if self.input.read(cx).value().trim().is_empty() {
                "Zex ZexEmpty"
            } else {
                "Zex"
            })
            .on_action(cx.listener(|this, _: &InterruptTask, _window, cx| {
                // 看图弹窗在最上层，Esc 先关它 —— 和关对话框一个直觉
                if this.image_viewer.is_some() {
                    this.image_viewer = None;
                    cx.notify();
                    return;
                }
                // 菜单开着时 Esc 先关菜单，不打断任务
                if this.menu_is_open() {
                    this.slash_open = false;
                    this.at_open = false;
                    this.history_search_open = false;
                    cx.notify();
                    return;
                }
                // 设置页优先级高于"打断任务"：用户是在浏览，不是想取消干活
                if this.settings.is_some() {
                    this.settings = None;
                    cx.notify();
                    return;
                }
                if this.streaming.is_some() {
                    this.cancel(cx);
                } else if this.right_panel.is_some() {
                    this.right_panel = None;
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|this, _: &HistorySearch, _window, cx| {
                this.history_search_open = !this.history_search_open;
                cx.notify();
            }))
            // 面板拖拽的移动与松手挂在整窗根容器上：
            // 手柄只有 5px 宽，鼠标一快就滑出去了，听手柄自己的
            // on_mouse_move 会在中途断掉。
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                // 看图拖动挂在整窗上：图片区只占窗口八成，鼠标一快就
                // 拖到区外，挂图片自己的 on_mouse_move 会在中途断掉
                if this.drag_image_pan(e.position, window.viewport_size()) {
                    cx.notify();
                    return;
                }
                if !this.subagent_resizing {
                    return;
                }
                let (origin_x, origin_w) = this.subagent_drag_origin;
                let delta = f32::from(e.position.x) - origin_x;
                // 手柄在左边缘：鼠标往左拖，面板变宽
                let w = (origin_w - delta).clamp(MIN_PANEL_WIDTH, MAX_PANEL_WIDTH);
                if (w - this.subagent_panel_width).abs() > 0.5 {
                    this.subagent_panel_width = w;
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _e: &MouseUpEvent, _w, cx| {
                    let mut dirty = false;
                    // 松手可能发生在图片区外，这里兜一道，
                    // 否则 dragging 会一直挂着，光标停在"抓取"状态
                    if let Some(v) = this.image_viewer.as_mut() {
                        if v.dragging {
                            v.dragging = false;
                            dirty = true;
                        }
                    }
                    if this.subagent_resizing {
                        this.subagent_resizing = false;
                        dirty = true;
                    }
                    if dirty {
                        cx.notify();
                    }
                }),
            )
            .flex()
            .flex_col()
            .bg(rgb(palette().bg_main))
            .text_color(rgb(palette().text));

        // 铺满整窗时，背景图插在标题栏**之前** —— 子元素的绘制顺序就是
        // 插入顺序，放在后面会盖住所有内容
        if bg_in_window {
            if let Some(bg) = theme_bg.take() {
                root = root.child(bg);
            }
        }
        root = root.child(self.render_titlebar(window, cx)).child({
            let mut main = div()
                .flex_1()
                .min_w(px(0.0))
                .h_full()
                .flex()
                .flex_col()
                // 背景图是绝对定位的，得有个定位参照
                .relative();
            // 背景层挂在 `body` 上时，这里不能再铺底色 —— 不透明的
            // 一层会把背景图整个盖住
            if !bg_in_body {
                // 兜底底色：没配背景图、或图还没加载完时看到的就是它
                main = main.bg(rgb(palette().bg_main));
                // 插在最前面 = 画在最底层，消息流和输入框都压在它上面
                if let Some(bg) = theme_bg.take() {
                    main = main.child(bg);
                }
            }
            if let Some(tab) = self.settings {
                // 设置页盖住主区：它是个"离开对话"的动作，
                // 和消息流并排没意义
                main = main.child(self.render_settings(tab, cx));
            } else {
                // 放到主区域的应用只在对话上下文里占位：
                // 用户点「工作台」是要看工作台，不该被应用挡住
                let main_app = if self.mode == ViewMode::Chat {
                    self.main_app()
                } else {
                    None
                };
                if let Some(app) = main_app {
                    main = main.child(self.render_main_app(app, cx));
                } else {
                    main = main.child(match self.mode {
                        ViewMode::Dashboard => self.render_dashboard(window, cx),
                        ViewMode::Automations => self.render_automations(cx),
                        ViewMode::Chat => {
                            // 团队入口已经收进编辑器，底部不再挂卡片：
                            // 它挡在消息流和输入框之间，长对话时很碍事
                            feed_row.into_any_element()
                        }
                    });
                }
                // 工作台模式下不需要输入框：还没决定要干什么。
                // 主区域被应用占着时同理 —— 输入框在应用下面露一条，
                // 点了也发不出去（对话区不在视野里）
                if self.mode == ViewMode::Chat && self.main_app().is_none() {
                    // 套一层横向居中：`main` 是竖向 flex，直接放一个
                    // 带 max_w 的子元素会被拉成整宽再被裁掉，
                    // 和上面 `feed_row` 的居中方式对不齐
                    main = main.child(div().w_full().flex().justify_center().child(bottom));
                }
            }
            let mut body = div().flex_1().min_h(px(0.0)).flex().relative();
            // window 模式下背景图在 root 上，这里必须保持透明 ——
            // 铺一层底色就把上面那张图整个盖住了
            if bg_in_body && !bg_in_window {
                // 侧栏和主区域共用同一张图：各画一遍会在边界处错位
                body = body.bg(rgb(palette().bg_main));
                if let Some(bg) = theme_bg.take() {
                    body = body.child(bg);
                }
            }
            let mut body = body.child(self.render_sidebar(cx)).child(main);
            // 面板是横排里的第三列。挂在 root 上会跑到标题栏下面去 ——
            // root 现在是竖排（标题栏 + 内容），面板会被当成第二行
            if self.right_panel.is_some() {
                body = body.child(self.render_right_panel(cx));
            }
            body.into_any_element()
        });

        // 关窗确认：压在整界面之上，挡住所有交互
        if self.confirm_close {
            root = root.child(self.render_close_confirm(cx));
        }
        // 看图弹窗压在正文之上、提示之下：
        // 图要看全，但"已保存"这类提示不能被它盖住
        if self.image_viewer.is_some() {
            root = root.child(self.render_image_viewer(window, cx));
        }
        // 提示浮在最上层，但不挡交互（只占右下角一小块）
        root = root.child(self.render_toasts(cx));
        root
    }
}

/// 侧栏毛玻璃的雾面厚度。
///
/// 0.55 是"图还看得出是图、但已经明显磨砂"的位置：再低就只剩一张糊照片，
/// 再高就和纯色侧栏没区别了。
const GLASS_FOG: f32 = 0.55;

/// 计算导航条滑动窗口的起点。
///
/// 三条规则的优先级是有讲究的：
///
/// 1. 用户翻过页、而且当前阅读点仍在他的窗口里 → 听他的，别把他拽回来；
/// 2. 读在末尾（跟着最新消息走）→ 窗口贴最后 `w` 条；
/// 3. 其余情况 → 让当前阅读点落在窗口中间，上下都留余量。
///
/// 抽成纯函数是为了能测：这几种情况在界面上很难手工复现（要制造
/// 94 条消息再滚到特定位置），而算错了用户会直接看到导航跳错地方。
fn rail_window_start(
    n: usize,
    w: usize,
    vis_pos: usize,
    following: bool,
    manual: Option<usize>,
) -> usize {
    if n == 0 || w == 0 {
        return 0;
    }
    let max = n.saturating_sub(w);
    match manual {
        // 手动位置（按钮/滚轮挪过的）优先。
        // 什么时候该作废由调用方判断 —— 它知道阅读位置有没有被人动过，
        // 这里拿不到那个信息
        Some(m) => m.min(max),
        None if following => max,
        None => vis_pos.saturating_sub(w / 2).min(max),
    }
}

/// 把一次滚轮的纵向位移换算成"翻几条刻度"。
///
/// 返回正数表示往下翻（看更新的消息），负数往上，0 表示这次事件太小、
/// 忽略掉 —— 高精度触控板会发出大量 1~2px 的碎事件，每个都翻一条会飞。
fn rail_scroll_steps(delta_y: f32) -> i32 {
    if !delta_y.is_finite() || delta_y.abs() < 8.0 {
        return 0;
    }
    // 40px 一条：比按钮的 10 条细，适合微调
    let step = (delta_y.abs() / 40.0).ceil() as i32;
    if delta_y > 0.0 { step } else { -step }
}

#[cfg(test)]
mod rail_window_tests {
    use super::rail_window_start;

    /// 读在末尾：窗口贴最后 w 条，上按钮该出现。
    #[test]
    fn tail_shows_last_window() {
        // 94 条消息、一屏 30 条、正处在末尾
        assert_eq!(rail_window_start(94, 30, 93, true, None), 64);
    }

    /// 读在开头：窗口回到 0，上按钮消失、下按钮出现。
    #[test]
    fn top_shows_first_window() {
        assert_eq!(rail_window_start(94, 30, 0, false, None), 0);
    }

    /// 读在中间：当前条落在窗口中央，上下都有余量。
    #[test]
    fn middle_centers_current_item() {
        // 第 50 条居中 → 起点 35，覆盖 35..65
        assert_eq!(rail_window_start(94, 30, 50, false, None), 35);
    }

    /// 用户手动翻过页、而且他还在那一带看 → 尊重他的位置。
    #[test]
    fn manual_position_is_kept_while_visible() {
        assert_eq!(rail_window_start(94, 30, 35, false, Some(30)), 30);
    }

    /// 手动位置一旦给了就优先，哪怕阅读点已经不在窗口里。
    ///
    /// "什么时候作废"由调用方判断（阅读位置有没有变），不在这里猜 ——
    /// 这个函数只看得见当前帧，分不清"用户滚了消息流"和"滚轮刚挪过窗口"。
    #[test]
    fn manual_position_always_wins() {
        assert_eq!(rail_window_start(94, 30, 5, false, Some(30)), 30);
        assert_eq!(rail_window_start(94, 30, 93, true, Some(0)), 0);
    }

    /// 滚轮位移换算：太小的忽略，40px 一条。
    #[test]
    fn scroll_steps_are_pixel_based() {
        // 触控板碎事件：1~7px 一律忽略，否则会飞
        for tiny in [0.0, 1.0, 3.5, 7.9, -1.0] {
            assert_eq!(super::rail_scroll_steps(tiny), 0, "{tiny}px 应忽略");
        }
        assert_eq!(super::rail_scroll_steps(8.0), 1);
        assert_eq!(super::rail_scroll_steps(40.0), 1);
        assert_eq!(super::rail_scroll_steps(41.0), 2);
        assert_eq!(super::rail_scroll_steps(-40.0), -1);
        assert_eq!(super::rail_scroll_steps(-90.0), -3);
        assert_eq!(super::rail_scroll_steps(f32::NAN), 0);
        assert_eq!(super::rail_scroll_steps(f32::INFINITY), 0);
    }

    /// 手动位置超过最大起点（比如屏幕变高、一屏能放更多条）时夹回合法范围。
    ///
    /// 这里 vis 落在 [80, 110) 里，才会走"尊重手动位置"那条分支；
    /// 不落在里面就没得夹，会直接跟读。
    #[test]
    fn manual_position_is_clamped() {
        assert_eq!(rail_window_start(94, 30, 85, false, Some(80)), 64);
    }

    /// 消息不够一屏时窗口起点恒为 0，不出现负值。
    #[test]
    fn short_history_never_goes_negative() {
        assert_eq!(rail_window_start(10, 30, 9, true, None), 0);
        assert_eq!(rail_window_start(0, 30, 0, true, None), 0);
        assert_eq!(rail_window_start(5, 0, 0, true, None), 0);
    }
}

/// 斜杠命令表。菜单渲染和键盘导航都用它。
const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/new", "新会话"),
    ("/clear", "清空当前会话"),
    ("/model", "切换模型，可跟模型名"),
    ("/task", "排队：等当前任务结束后再做，后跟内容"),
    ("/help", "命令说明"),
];

/// 粗略估算 token 数。
///
/// 不引 tiktoken 那种大依赖：这里只需要让用户知道"这一大段贴进去
/// 大概什么量级"。CJK 按 1 字 1 token，拉丁按 4 字符 1 token，
/// 误差 ±20% 不影响判断。
fn estimate_tokens(text: &str) -> usize {
    let mut cjk = 0usize;
    let mut ascii = 0usize;
    for c in text.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            cjk += 1;
        }
    }
    cjk + ascii.div_ceil(4)
}

/// 标准 base64 编码（带 = 填充）。
///
/// 只为了把图片塞进 data URL，不需要 URL-safe 变体。
/// base64 解码（只处理我们自己编码出来的：标准字母表、无换行）。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    }
    let s = s.trim().trim_end_matches('=');
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            n |= val(c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// 按 MIME 类型定图片格式。认不出来按 PNG 处理。
fn image_format_of(media_type: &str) -> gpui::ImageFormat {
    match media_type {
        "image/jpeg" | "image/jpg" => gpui::ImageFormat::Jpeg,
        "image/gif" => gpui::ImageFormat::Gif,
        "image/webp" => gpui::ImageFormat::Webp,
        "image/bmp" => gpui::ImageFormat::Bmp,
        _ => gpui::ImageFormat::Png,
    }
}

/// 给图片算稳定 id，供 GPUI 做渲染缓存。
///
/// 同一张图必须给同一个 id、不同图必须不同 —— 用内容哈希天然满足。
fn image_id(bytes: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// 把 JSON 参数压成一行短摘要。
fn compact_args(v: &serde_json::Value) -> String {
    let s = v.to_string().replace('\n', " ");
    if s.chars().count() > 200 {
        format!("{}…", s.chars().take(200).collect::<String>())
    } else {
        s
    }
}

/// 写文件预览最多显示多少字符。
///
/// 卡片是"扫一眼"的地方，不是编辑器。真要读全文点文件名，
/// 右侧面板里就是完整内容。
const MAX_WRITE_PREVIEW: usize = 4000;

/// 差异最多显示多少行。再多就不如直接看全文了。
const MAX_DIFF_LINES: usize = 160;

/// diff 里保留多少行未改动的上下文。
const DIFF_CONTEXT: usize = 3;

/// 把工具参数翻译成人能读的形态。
///
/// 只处理"原始 JSON 特别难读"的两个工具：写文件（content 是整段文本）
/// 和 shell（命令行裹在 JSON 里）。其余工具参数本来就短，保持原样。
fn preview_for(name: &str, args: &serde_json::Value) -> Option<ToolPreview> {
    preview_impl(name, args, true)
}

/// 从历史记录里还原的调用。
///
/// 不读文件算 diff：历史是**当时**发生的事，而现在磁盘上的内容可能已经
/// 被后续几步改过了 —— 拿现在的内容去对比，diff 出来的是假的。
fn preview_for_history(name: &str, args: &serde_json::Value) -> Option<ToolPreview> {
    preview_impl(name, args, false)
}

fn preview_impl(name: &str, args: &serde_json::Value, allow_diff: bool) -> Option<ToolPreview> {
    match name {
        "shell" => {
            let cmd = args.get("command").and_then(|v| v.as_str())?.trim();
            if cmd.is_empty() {
                return None;
            }
            // 自述是模型写的，可能和命令说的不是一回事 —— 只拿来显示。
            // 安全判定在 `risk_for` 和策略层，那边只看 `command`
            let about = args
                .get("description")
                .and_then(|v| v.as_str())
                .map(|d| d.trim().to_string())
                .filter(|d| !d.is_empty());
            Some(ToolPreview::Command {
                text: cmd.to_string(),
                about,
            })
        }
        "fs_write" => {
            let path = args.get("path")?.as_str()?;
            let content = args.get("content")?.as_str()?;
            let append = args
                .get("append")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let lang = lang_from_path(path);

            // 追加没有"旧内容被删掉"这回事，看新增部分就够了
            if allow_diff && !append {
                if let Some(old) = read_for_diff(path) {
                    if old != content {
                        let lines = line_diff(&old, content);
                        let changed = lines.iter().filter(|l| l.kind != DiffKind::Same).count();
                        // 改了大半文件时 diff 反而更难读，退回全文
                        if changed > 0 && changed <= MAX_DIFF_LINES {
                            return Some(ToolPreview::Diff { lines });
                        }
                    }
                }
            }

            let mut body: String = content.chars().take(MAX_WRITE_PREVIEW).collect();
            let truncated = content.chars().count() > MAX_WRITE_PREVIEW;
            if truncated {
                body.push_str("\n…（已截断，点文件名看全文）");
            }
            Some(ToolPreview::Write { lang, body })
        }
        _ => None,
    }
}

/// 读旧文件用来算 diff。
///
/// 超过 512 KiB 直接放弃：模型一次整体重写这么大的文件本来就少见，
/// 而在 UI 线程上读一个几十兆的文件会卡住一帧。
fn read_for_diff(path: &str) -> Option<String> {
    const MAX: u64 = 512 * 1024;
    let p = std::path::Path::new(path);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    let meta = std::fs::metadata(&p).ok()?;
    if !meta.is_file() || meta.len() > MAX {
        return None;
    }
    let s = std::fs::read_to_string(&p).ok()?;
    if s.len() as u64 > MAX {
        return None;
    }
    Some(s)
}

/// 逐行对比，只保留差异附近的上下文。
///
/// 用公共前缀/后缀裁剪而不是完整 LCS：模型改文件基本是"大面积相同、
/// 中间动几行"，裁剪之后剩下的就是真改动。完整 LCS 在这个场景下
/// 算得慢、收益也不大。
fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let o: Vec<&str> = old.lines().collect();
    let n: Vec<&str> = new.lines().collect();

    let mut pre = 0;
    while pre < o.len() && pre < n.len() && o[pre] == n[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < o.len().saturating_sub(pre)
        && suf < n.len().saturating_sub(pre)
        && o[o.len() - 1 - suf] == n[n.len() - 1 - suf]
    {
        suf += 1;
    }

    let mut out = Vec::new();
    let ctx = pre.saturating_sub(DIFF_CONTEXT);
    for l in &o[ctx..pre] {
        out.push(DiffLine {
            kind: DiffKind::Same,
            text: (*l).to_string(),
        });
    }
    for l in &o[pre..o.len() - suf] {
        out.push(DiffLine {
            kind: DiffKind::Removed,
            text: (*l).to_string(),
        });
    }
    for l in &n[pre..n.len() - suf] {
        out.push(DiffLine {
            kind: DiffKind::Added,
            text: (*l).to_string(),
        });
    }
    // 结尾也留几行上下文，否则看不出这段改动落在哪儿
    let suf_ctx = suf.min(DIFF_CONTEXT);
    for l in &n[n.len() - suf_ctx..] {
        out.push(DiffLine {
            kind: DiffKind::Same,
            text: (*l).to_string(),
        });
    }
    out
}

/// 截断过长的工具输出。
///
/// 保留开头和结尾 —— 结尾通常有错误信息，全砍掉反而最有用的一段没了。
fn truncate_for_display(s: &str, limit: usize) -> String {
    let n = s.chars().count();
    if n <= limit {
        return s.to_string();
    }
    let head: String = s.chars().take(limit * 2 / 3).collect();
    let tail: String = s.chars().skip(n - limit / 3).collect();
    format!("{head}\n\n… 省略 {} 字符 …\n\n{tail}", n - limit)
}

/// 工具名 → 界面显示名。未知工具原样返回。
fn tool_display_name(name: &str) -> &str {
    match name {
        "fs_read" => "读取文件",
        "fs_write" => "写入文件",
        "fs_edit" => "编辑文件",
        "fs_list" => "列出目录",
        "fs_grep" => "搜索内容",
        "shell" => "执行命令",
        "web_fetch" => "抓取网页",
        "web_search" => "搜索网页",
        "show_image" => "展示图片",
        "control_panel" => "控制面板",
        "echo" => "回声",
        "spawn_agent" => "创建子智能体",
        "send_message" => "发送消息",
        "wait_for_agents" => "等待子智能体",
        "team_status" => "查看团队",
        "terminate_agent" => "终止子智能体",
        "todo_write" => "更新待办",
        "ask_user" => "询问用户",
        other => other,
    }
}

/// 读一个文件给右侧面板预览。
///
/// 大文件截断：面板是"扫一眼"的地方，不是编辑器，
/// 把几十兆的日志整个塞进 TextView 只会把界面卡住。
fn load_file_preview(abs: &str, cwd: &str) -> FilePreview {
    const MAX_BYTES: usize = 256 * 1024;
    let prefix = format!("{}/", cwd.trim_end_matches('/'));
    let display = abs.strip_prefix(&prefix).unwrap_or(abs).to_string();
    let lang = lang_from_path(abs);
    let path = std::path::Path::new(abs);

    let mut note = None;
    let content = match std::fs::read(path) {
        Err(e) => {
            note = Some(format!("无法打开：{e}"));
            String::new()
        }
        Ok(bytes) => {
            let truncated = bytes.len() > MAX_BYTES;
            let slice = &bytes[..bytes.len().min(MAX_BYTES)];
            let text = String::from_utf8_lossy(slice).to_string();
            if truncated {
                note = Some(format!(
                    "文件较大（{} KB），只显示前 {} KB",
                    bytes.len() / 1024,
                    MAX_BYTES / 1024
                ));
            } else if text.trim().is_empty() {
                note = Some("（空文件）".to_string());
            }
            text
        }
    };

    FilePreview {
        path: abs.to_string(),
        display,
        content,
        lang,
        note,
    }
}

/// 按扩展名猜代码块的高亮语言，猜不出就返回空串（不着色）。
fn lang_from_path(path: &str) -> String {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" => "typescript",
        "js" | "jsx" => "javascript",
        "go" => "go",
        "py" => "python",
        "toml" => "toml",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "md" => "markdown",
        "sh" | "bash" => "bash",
        "html" => "html",
        "css" => "css",
        "sql" => "sql",
        "ex" | "exs" => "elixir",
        "rb" => "ruby",
        "php" => "php",
        "xml" => "xml",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        "java" => "java",
        _ => "",
    }
    .to_string()
}

/// 从工具参数里取文件路径。
///
/// README 里所有文件类工具（fs_read / fs_write / fs_edit）都用 `path`，
/// 取不到就返回 None —— 调用方据此决定要不要显示"打开文件"的入口。
fn path_from_args(args: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(args).ok()?;
    v.get("path")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
}

/// 按平台选择 UI 字体。
fn apply_platform_font(cx: &mut App) {
    let candidate = std::env::var("ZEX_UI_FONT").ok().unwrap_or_else(|| {
        if cfg!(target_os = "linux") {
            "Noto Sans CJK SC".to_string()
        } else if cfg!(target_os = "macos") {
            "PingFang SC".to_string()
        } else {
            "Microsoft YaHei".to_string()
        }
    });
    let theme = cx.global_mut::<gpui_kit::component::Theme>();
    theme.font_family = candidate.into();
    // 组件默认 16px，对桌面端偏大：按钮、输入框、列表全都跟着涨。
    // 降到 15px，各处 text_sm/base 按比例落回正常观感。
    // 等宽保持 13px：代码块本来就靠小字号挤进窄栏，再降会糊。
    theme.font_size = px(15.0);
}

/// 把持久化的 Message 映射成展示项。
///
/// 带工具调用的 assistant 消息不单独展示 —— 它的内容由随后的
/// ToolResult 承载，重复展示会让历史看起来很吵。
/// 一组消息里最后一条有正文的模型回复。
///
/// 一轮里可能有好几条 assistant（中间夹着工具调用），
/// 只有最后那条带文字的是"给用户看的答案"。
/// 审批通知的正文。
///
/// 抽成纯函数是为了能测：这段话里必须同时有"要干什么"和"去哪批"，
/// 少一样用户就只能在群里干等。
fn approval_notice(req: &ApprovalRequest) -> String {
    format!(
        "⏸ 需要确认\n\n工具：{}\n风险：{}\n原因：{}\n参数：{}\n\n\
         请在电脑上批准。手机上不提供批准确认 —— 这类操作只能在机器前面确认。",
        req.tool,
        req.risk.label(),
        req.summary,
        compact_args(&req.arguments),
    )
}

/// 一个会话只能连一个聊天地址：多余的扔掉。
///
/// 配置是给人手改的，写出"两个群绑同一个会话"很正常。不收敛的话，
/// 两个群的消息会同时灌进同一段对话 —— 读起来像有人在自言自语，
/// 而且两边都在等回复。
///
/// 保留字典序最小的那个：`BTreeMap` 本身有序，结果可复现，
/// 不会每次启动挑的都不一样。
fn dedupe_bindings(
    bindings: &std::collections::BTreeMap<String, String>,
) -> (std::collections::BTreeMap<String, String>, Vec<String>) {
    let mut out = std::collections::BTreeMap::new();
    let mut dropped = Vec::new();
    for (addr, session) in bindings {
        if out.values().any(|s| s == session) {
            dropped.push(addr.clone());
            continue;
        }
        out.insert(addr.clone(), session.clone());
    }
    (out, dropped)
}

/// 一条消息该进哪个会话。
///
/// 先按**会话**（`chat_id`）找，再按**人**（`open_id`）找。
///
/// 两级而不是一级，是因为两种绑定各有各的用处：
///
/// - 绑 `chat_id`（`oc_…`）：整个群进一个会话，群里谁说话都算；
/// - 绑 `open_id`（`ou_…`）：这个人不管在哪个群、还是私聊，
///   都进同一个会话。
///
/// 私聊场景必须支持后者 —— 单聊的 `chat_id` 用户根本拿不到，
/// 他手上只有自己的 `open_id`（设置页白名单里那个）。
///
/// 会话优先：同一段对话如果既按群又按人配了，群更具体。
fn resolve_im_session(
    bindings: &std::collections::BTreeMap<String, String>,
    chat_id: &str,
    user_id: &str,
) -> Option<String> {
    bindings
        .get(chat_id)
        .or_else(|| bindings.get(user_id))
        .cloned()
}

/// 会话 → 聊天窗口。`None` 表示这个会话没关联任何群。
///
/// 只查绑定表：群和会话是手工配对的关系，没有"隐式归属"这回事。
fn chat_for_session(
    bindings: &std::collections::BTreeMap<String, String>,
    session: &str,
) -> Option<String> {
    bindings
        .iter()
        .find(|(_, sid)| sid.as_str() == session)
        .map(|(chat, _)| chat.clone())
}

fn last_assistant_text(rows: &[zex_store::msg::StoredMessage]) -> Option<String> {
    rows.iter().rev().find_map(|r| match &r.message {
        zex_core::Message::Assistant { .. } => {
            let t = r.message.text();
            (!t.trim().is_empty()).then_some(t)
        }
        _ => None,
    })
}

/// 取图片的原始字节。
///
/// 新数据存的是 `blob:<sha256>` 引用，得去磁盘读；旧数据是内联 base64，
/// 当年就直接存在 `blob_id` 里。两种都认，旧图才不会变成空白。
fn image_bytes(blob_id: &str, blobs: Option<&zex_store::blob::BlobStore>) -> Option<Vec<u8>> {
    if zex_store::blob::BlobStore::is_ref(blob_id) {
        let store = blobs?;
        return store.get(blob_id).ok().flatten();
    }
    base64_decode(blob_id)
}

fn history_to_items(msgs: &[zex_core::Message]) -> Vec<MsgItem> {
    use zex_core::Message;
    let mut out = Vec::new();
    for m in msgs {
        match m {
            Message::User { content } => {
                // 历史里的图片也要回放：只留文字的话，
                // 回看时完全不知道自己当时发了什么图
                // 只记引用，不解码：回看历史时把每张图都解一遍，
                // 既慢又白占内存 —— 真正要看的永远只是屏幕上那几张
                let images: Vec<MsgImage> = content
                    .iter()
                    .filter_map(|p| match p {
                        zex_core::Part::Image(img) => Some(MsgImage {
                            blob_id: img.blob_id.clone(),
                            media_type: img.media_type.clone(),
                        }),
                        _ => None,
                    })
                    .collect();
                out.push(MsgItem {
                    kind: MsgKind::User { images },
                    text: m.text(),
                });
            }
            Message::Assistant {
                content,
                tool_calls,
                ..
            } => {
                // 思考过程也要还原。它已经存在历史里（Part::Thinking），
                // 只是 m.text() 只拼 Text 片段 —— 不回放的话，
                // 重开会话就只剩结论，看不出当时是怎么想的
                let think: String = content
                    .iter()
                    .filter_map(|p| match p {
                        zex_core::Part::Thinking { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                if !think.trim().is_empty() {
                    out.push(MsgItem {
                        kind: MsgKind::Thinking,
                        text: think,
                    });
                }
                let t = m.text();
                if !t.trim().is_empty() {
                    out.push(MsgItem {
                        kind: MsgKind::Assistant,
                        text: t,
                    });
                }
                // 历史里的工具调用也要还原成卡片，否则回看会话时
                // 只剩一堆结果、看不出中间发生了什么
                for call in tool_calls {
                    push_tool_step(
                        &mut out,
                        ToolStep {
                            name: call.name.clone(),
                            args: compact_args(&call.arguments),
                            // 历史里没存风险等级，留空即不画胶囊
                            risk: String::new(),
                            result: None,
                            preview: preview_for_history(&call.name, &call.arguments),
                            image_src: image_src_for(&call.name, &call.arguments),
                        },
                    );
                }
            }
            Message::Tool {
                content,
                is_error,
                name,
                ..
            } => {
                // 结果的归属靠"前面那条还没配对的调用"，不靠工具名 ——
                // 同一轮里连着调两个 shell 时名字是重复的
                //
                // 图优先取 `meta`（新数据，工具执行时就写进去了）。
                // 老数据没有 meta，退回去解析输出第一行 —— 那段文案
                // 约定是过渡期的桥，等旧会话都翻篇了可以删掉。
                let image = m
                    .image_source()
                    .map(str::to_string)
                    .or_else(|| image_src_from_tool_result(name.as_deref(), content));
                if !merge_tool_result(&mut out, !*is_error, content.clone(), image.clone()) {
                    push_tool_step(
                        &mut out,
                        ToolStep {
                            name: String::new(),
                            args: String::new(),
                            risk: String::new(),
                            result: Some(ToolOutcome {
                                ok: !*is_error,
                                output: content.clone(),
                            }),
                            preview: None,
                            image_src: image,
                        },
                    );
                }
            }
            Message::System { .. } => {}
        }
    }
    out
}

/// 从数据库读出最近的会话，供侧栏展示。
/// 把内核送来的会话摘要转成侧栏项（含相对时间）。
fn summaries_to_items(list: &[zex_core::event::SessionSummary]) -> Vec<SessionItem> {
    list.iter()
        .map(|s| {
            let title = if s.title.trim().is_empty() {
                let raw = s.id.as_str();
                let tail = if raw.len() > 6 {
                    &raw[raw.len() - 6..]
                } else {
                    raw
                };
                format!("会话 {tail}")
            } else {
                s.title.clone()
            };
            SessionItem {
                id: s.id.clone(),
                title,
                model: s.model.clone(),
                mode: s.mode,
            }
        })
        .collect()
}

/// 把时间戳转成紧凑的相对时间（工作台用）。
fn relative_time(ts: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let d = (now - ts).max(0);
    if d < 60 {
        "刚刚".to_string()
    } else if d < 3600 {
        format!("{} 分钟前", d / 60)
    } else if d < 86_400 {
        format!("{} 小时前", d / 3600)
    } else {
        format!("{} 天前", d / 86_400)
    }
}

/// 读工作台需要的任务快照：在跑的 + 最近结束的。
fn load_tasks(store: &zex_store::Store) -> Vec<zex_store::tasks::TaskRecord> {
    use zex_store::tasks::TaskStatus;
    let mut all = Vec::new();
    for group in [
        vec![TaskStatus::Running, TaskStatus::Queued],
        vec![
            TaskStatus::Completed,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ],
    ] {
        if let Ok(mut list) = store.list_tasks_by_status(&group, 20) {
            all.append(&mut list);
        }
    }
    all
}

/// 读某个会话的历史，转成可渲染的条目。
///
/// 和主对话用的是同一套 `history_to_items`，保证子智能体的面板里
/// 工具卡片、结果卡片长得和主对话一致。
/// 从库里捞本会话发过的指令，给 ↑ 回溯用。
///
/// 只留在内存里的话，重启就没了 —— 而"上周我让它干过什么"
/// 恰恰是最想翻回来重跑的东西。
fn load_input_history(store: &zex_store::Store, session: &str) -> Vec<String> {
    let sid = zex_core::SessionId::from(session);
    let stored = store.load_messages(&sid).unwrap_or_default();
    stored
        .into_iter()
        .filter_map(|s| match s.message {
            zex_core::Message::User { content } => {
                let text: String = content
                    .iter()
                    .filter_map(|p| match p {
                        zex_core::message::Part::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                let t = text.trim().to_string();
                if t.is_empty() { None } else { Some(t) }
            }
            _ => None,
        })
        .collect()
}

fn load_session_items(store: &zex_store::Store, session: &str) -> Vec<MsgItem> {
    let sid = zex_core::SessionId::from(session);
    let stored = store.load_messages(&sid).unwrap_or_default();
    let msgs: Vec<zex_core::Message> = stored.into_iter().map(|s| s.message).collect();
    history_to_items(&msgs)
}

/// 运行模式对应的图标。
///
/// 引用 `AllAssets` 里的完整 Lucide 目录：`IconName` 枚举只覆盖组件默认的
/// 106 个，手掌/盾牌这些不在其中，但资源文件在，直接给路径即可。
fn mode_icon_path(mode: zex_core::RunMode) -> &'static str {
    match mode {
        zex_core::RunMode::Confirm => "icons/hand.svg",
        zex_core::RunMode::AutoEdit => "icons/shield-check.svg",
        zex_core::RunMode::Plan => "icons/clipboard-list.svg",
        zex_core::RunMode::FullAccess => "icons/shield-alert.svg",
    }
}

fn load_sessions(store: &zex_store::Store) -> Vec<SessionItem> {
    store
        .list_visible_sessions(20)
        .unwrap_or_default()
        .into_iter()
        .map(|s| {
            let title = if s.title.trim().is_empty() {
                // session id 形如 ses_<uuidv7>，前缀是时间戳所以彼此相同；
                // 取尾部 6 位才能区分
                let raw = s.id.as_str();
                let tail = if raw.len() > 6 {
                    &raw[raw.len() - 6..]
                } else {
                    raw
                };
                format!("会话 {tail}")
            } else {
                s.title
            };
            SessionItem {
                id: s.id.as_str().to_string(),
                title,
                model: s.model,
                mode: s.mode,
            }
        })
        .collect()
}

/// 应用目录之外，界面上的图片只有两个来源：
///
/// - `gpui-kit` 内置的 Lucide 图标库（`icons/*.svg`）；
/// - 剪贴板缩略图（`clip-thumbs/*`），落在 `~/.zex/state/clip-thumbs`。
///
/// 为什么要自己写一个：`gpui_kit::assets::AllAssets` 是一个编译进二进制的
/// 静态目录，`image()` 能画的只有里面那些图标。而剪贴板图片是运行期才出现的
/// 文件，必须先有一个能从磁盘读的资产源，脚本里的
/// `image("clip-thumbs/xxx.png")` 才有东西可取。
///
/// 前缀映射是这一个 AssetSource 的全部职责，所以校验只做一件必要的事：
/// 名字里不许出现路径分隔或 `..`，免得脚本借它读到缩略图目录以外的文件。
struct ZexAssets;

impl AssetSource for ZexAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        // 标题栏的小图标。内嵌而不是读磁盘：它每帧都要画，走文件系统
        // 既慢又会在安装目录被挪走后突然消失。
        if path == "zex-titlebar.png" {
            return Ok(Some(std::borrow::Cow::Borrowed(include_bytes!(
                "../../../../assets/icon/zex-titlebar.png"
            ))));
        }
        if let Some(name) = path.strip_prefix("clip-thumbs/") {
            let plain = !name.is_empty()
                && !name.contains('/')
                && !name.contains('\\')
                && !name.contains("..")
                && !name.starts_with('.');
            if plain {
                let file = zex_extension::clip_image::dir().join(name);
                match std::fs::read(&file) {
                    Ok(bytes) => return Ok(Some(std::borrow::Cow::Owned(bytes))),
                    // 文件不在就是"没有这个资产"，交给下面的内置库再试一次：
                    // 返回 Err 会让整帧渲染失败，而一张缩略图被清理掉
                    // 不该有这个后果。
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        tracing::warn!(path = %file.display(), error = %e, "读取剪贴板缩略图失败");
                    }
                }
            }
        }
        gpui_kit::assets::AllAssets.load(path)
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<gpui_kit::SharedString>> {
        gpui_kit::assets::AllAssets.list(path)
    }
}

// 分配器换成 mimalloc。
//
// 默认的 glibc malloc 按线程绑 arena（上限 8×核数），每个 arena 记住自己的
// 分配峰值，且很少把空闲页还回系统。这个进程有 70 多个线程，跑上一天 arena
// 会攒到二十几个、各占几十 MB —— 实测 1.23 GB RSS 里 1.07 GB 是这么来的，
// 而同一时刻真正在用的数据只有一两百 MB。
//
// mimalloc 按线程本地堆分配并**主动归还**空闲页，对这种「多线程 + 大块分配」
// 的负载（解码一张 14 MB 的图片就是一次）尤其有效。
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    // 两层：一层给人看的终端输出（受 RUST_LOG 控制），
    // 一层给模型看的扩展日志缓冲（不受 RUST_LOG 控制）。
    //
    // 顺序很关键：捕获层装在过滤器**前面**。脚本的 console.log 是 info 级，
    // 默认 `warn` 的过滤器会把它挡掉；而"点按钮没反应"往往正是靠这几行
    // 才查得出来。缓冲自己有上限（200 条）和 target 白名单，不会失控。
    {
        use tracing_subscriber::Layer as _;
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;

        // 默认只记 warn，但 IM 渠道单独提到 info：连上了、断了、在重连
        // 这几件事是用户排查"机器人为什么不理我"的唯一线索，而它们
        // 本来就不是警告级别 —— 淹在 warn 里等于没有。
        // 用 RUST_LOG 仍可整体覆盖。
        let filter = tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn,zex_im=info"));

        // 文件那一层：GUI 经常没有终端可看（Windows 上根本没有控制台），
        // 出问题时这是唯一能事后回看的地方。初始化失败就只用终端那层 ——
        // 磁盘满、目录只读都发生过，日志写不了不该让应用起不来。
        let log_path = zex_app::log_file::init();

        tracing_subscriber::registry()
            .with(zex_app::ext_logs::CaptureLayer)
            .with(tracing_subscriber::fmt::layer().with_filter(filter.clone()))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(zex_app::log_file::writer())
                    // 文件里不要颜色转义：那是给终端的，混进去只让人搜不动
                    .with_ansi(false)
                    .with_filter(filter),
            )
            .init();

        // 崩溃也要留下痕迹：Windows 上没有控制台，panic 信息会直接消失。
        // 保留默认 hook —— 有终端的时候（开发、CLI）照旧看得到。
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            tracing::error!("panic: {info}");
            default_hook(info);
        }));

        if let Some(path) = log_path {
            tracing::debug!(path = %path.display(), "日志同时写入文件");
        }
    }

    // 密钥从 `~/.zex/.env` 读进环境变量。必须在 `startup_state` 之前：
    // 向导写进去的密钥要靠这一步才会生效，否则用户填完仍然连不上。
    zex_app::config::load_env_file();

    // 配置不齐不再直接退出 —— GUI 进程在 Windows 上没有控制台，
    // 那行 `eprintln!` 谁也看不到，用户看到的是双击后什么都没发生。
    // 现在分派给向导：能就地配好，配完直接进主界面，不必重启。
    let startup = zex_app::config::startup_state();

    gpui_kit::application()
        .with_assets(ZexAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            match startup {
                zex_app::config::Startup::Ready(cfg) => launch(*cfg, cx),
                zex_app::config::Startup::NeedsSetup(reason) => {
                    tracing::warn!(target: "zex::setup", "首次运行需要配置: {}", reason.summary());
                    zex_app::setup::open_window(reason, cx, Box::new(launch));
                }
            }
        });
}

/// 用一份可用的配置把主界面跑起来。
///
/// 单独成函数是为了能被向导调用第二次：用户在向导里填完并保存后，
/// 不需要重启进程，直接在这里构造内核、开主窗口。
fn launch(cfg: zex_app::config::ResolvedConfig, cx: &mut gpui::App) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    // MCP 工具必须在 agent 构造前连好：工具集是构造时定下的，
    // 之后再挂就得重建 agent（会丢当前会话状态）。
    let mcp_file = zex_app::read_file_config().unwrap_or_default();
    let (mcp_tools, mcp_status, _mcp_hub) = zex_app::connect_mcp_servers(&mcp_file);
    if !mcp_status.is_empty() {
        let ok = mcp_status.iter().filter(|s| s.ok).count();
        tracing::info!(total = mcp_status.len(), ok, "MCP 服务已连接");
    }

    let agent = match zex_app::build_agent_resuming_with(&cfg, cwd.clone(), mcp_tools) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("无法初始化内核: {e}");
            std::process::exit(1);
        }
    };

    let broker = agent.approvals();
    let active_session = agent.session_id().as_str().to_string();
    let sessions = load_sessions(agent.store());
    let model = cfg.model.clone();
    let provider_name = cfg.provider_name.clone();
    // 模型菜单：每个 provider 配当前模型名的后缀。配置里没写模型清单，
    // 用「provider/当前模型」的组合列出最务实 —— 切 provider 时
    // 模型名不变，用户可以在 config.json 里改。
    let models_by_provider = cfg.models.clone();
    let cwd_str = cwd.display().to_string();
    let store = Arc::new(agent.store().clone());
    let history = history_to_items(agent.history());

    // 把历史消息里内联的 base64 图片搬到 blobs/ 下，payload 只留引用。
    //
    // 放后台跑：要读几十兆 base64、写几十兆文件，还会 VACUUM 整个库，
    // 卡在启动路径上窗口要白屏好几秒。搬完库会小一大截，内存里也不再
    // 因为回看历史而把整会话的图解一遍。
    {
        let store = store.clone();
        std::thread::spawn(move || {
            let bak = zex_app::db_path().with_extension("bak-images");
            // 动的是历史数据，先留一份能退回去的快照。已有快照就不再占地方。
            if !bak.exists() {
                match store.snapshot_to(&bak) {
                    Ok(()) => tracing::info!(path = %bak.display(), "已备份数据库"),
                    Err(e) => {
                        tracing::warn!(error = %e, "备份失败，跳过图片外置");
                        return;
                    }
                }
            }
            match store.externalize_inline_images() {
                // 0 表示没有内联图片可搬（第二次启动以后都是这样）
                Ok(0) => {}
                Ok(n) => {
                    tracing::info!(count = n, "已把内联图片搬到 blobs/");
                    if let Err(e) = store.vacuum() {
                        tracing::warn!(error = %e, "整理数据库失败（不影响使用）");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "图片外置失败"),
            }
        });
    }
    let tasks = load_tasks(agent.store());
    let handles = zex_app::spawn_core(agent, cfg.all_providers.clone(), cfg.provider_name.clone());
    let cmd_tx = handles.cmd_tx.clone();
    let mut event_rx = handles.event_rx;
    // 先按配置把主题状态装好：之后窗口建出来按系统外观定明暗时，
    // 才知道用户要的是哪一套、明暗跟着谁走
    let prefs = zex_app::read_file_config().unwrap_or_default().theme;
    for problem in zex_app::theme::init(prefs) {
        tracing::warn!(target: "zex::theme", "{problem}");
    }

    // 组件库主题先按浅色装上，真正的明暗在窗口建出来之后
    // 按系统外观定（见 open_window 里的 apply_appearance）：
    // 这里拿不到窗口，也就拿不到系统外观
    gpui_kit::component::Theme::change(gpui_kit::component::ThemeMode::Light, None, cx);
    apply_platform_font(cx);

    let options = WindowOptions {
        // X11 从 `icon` 读窗口图标；Wayland 不看它，改由 compositor
        // 按 `app_id` 去 .desktop 里找 `Icon=zex`（见 assets/linux）。
        // 两条路都铺好，任务栏在两个会话类型下才都有图标。
        icon: window_icon(),
        app_id: Some("zex".into()),
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(80.0), px(60.0)),
            size(px(1280.0), px(820.0)),
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Zex".into()),
            // 系统标题栏让位给自绘的那一条：
            // macOS/Windows 靠 appears_transparent，Linux 靠 window_decorations
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.0), px(12.0))),
        }),
        window_decorations: Some(WindowDecorations::Client),
        // 窗口自身底色透明。Opaque（默认值）会让合成器先铺一层不透明底，
        // 于是主题里那些半透明的面板、背景图透出来的就是它，看着发黑。
        // 透明之后由我们自己的 div 决定画什么。
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };
    let (handle, view) = match gpui_kit::open_window(options, cx, |window, cx| {
        // niri/sway 这类平铺器会忽略 WindowOptions 里的初始尺寸，
        // 这里再显式要一次；被忽略也无害（浮动窗口自行决定）。
        window.resize(size(px(1280.0), px(820.0)));

        // Esc 中断当前任务。用户等长任务时手在键盘上，
        // 去够鼠标点 ■ 那一下很别扭。
        cx.bind_keys([
            KeyBinding::new("escape", InterruptTask, Some("Zex")),
            KeyBinding::new("ctrl-r", HistorySearch, Some("Zex")),
        ]);

        let tx = cmd_tx.clone();
        let broker = broker.clone();
        let sessions = sessions.clone();
        let active = active_session.clone();
        let cwd = cwd_str.clone();
        let model = model.clone();
        let history = history.clone();
        let tasks = tasks.clone();
        let store_for_view = store.clone();
        let view = cx.new(|cx| {
            ChatView::new(
                tx,
                broker,
                sessions,
                active,
                cwd,
                model,
                models_by_provider,
                provider_name.clone(),
                history,
                tasks,
                store_for_view,
                window,
                cx,
            )
        });

        // 跟随系统明暗：系统切了主题，界面立刻跟着变。
        // 先按当前外观定一次，再挂监听 —— 否则启动瞬间会是
        // 浅色（`Palette` 的默认值），闪一下才变深
        apply_appearance(window.appearance(), cx);
        // 配置里已经配好的 IM 渠道，启动就接上
        view.update(cx, |this, cx| this.boot_im(window, cx));
        {
            let weak = view.downgrade();
            // detach：订阅活到窗口本身销毁为止。不 detach 的话
            // 返回值一 drop 就退订了，回调永远不会被调用
            window
                .observe_window_appearance(move |window, cx| {
                    apply_appearance(window.appearance(), cx);
                    let _ = weak.update(cx, |_, cx| cx.notify());
                })
                .detach();
        }

        // 关窗拦截：还有任务在跑就停下来问一句，而不是直接掐掉。
        // 不做托盘 —— Linux 的托盘在 Wayland 下不可靠，而且用户
        // 需要的是"明确知道我在后台跑着"，不是一个看不见的图标。
        {
            let weak = view.downgrade();
            let store = store.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                let busy = store.has_running_work().unwrap_or(false);
                if !busy {
                    return true;
                }
                let _ = weak.update(cx, |this, cx| {
                    this.confirm_close = true;
                    cx.notify();
                });
                // 先不关：等用户在确认层里做决定
                false
            });
        }

        // 测试钩子：ZEX_AUTO_VOICE=<秒数> 自动录一段并转写。
        // Wayland 下既没法模拟点击、也没法对着麦克风说话，
        // 这是唯一能自动跑通录音→ASR 全链路的方式。
        if let Ok(secs) = std::env::var("ZEX_AUTO_VOICE") {
            if let Ok(secs) = secs.parse::<u64>() {
                let weak = view.downgrade();
                cx.spawn(async move |cx| {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    let _ = weak.update(cx, |this, cx| {
                        this.toggle_recording(cx);
                        eprintln!("[voice] 开始录音 {secs}s");
                    });
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(secs))
                        .await;
                    let _ = weak.update(cx, |this, cx| {
                        eprintln!("[voice] 停止录音");
                        this.toggle_recording(cx);
                    });
                })
                .detach();
            }
        }

        // 测试钩子：ZEX_AUTO_PANEL=1 时，等团队出现后自动打开
        // 第一个子智能体的右侧面板 —— Wayland 下没法模拟点击。
        if std::env::var("ZEX_AUTO_PANEL").is_ok() {
            let weak = view.downgrade();
            cx.spawn(async move |cx| {
                for _ in 0..40 {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    let done = weak
                        .update(cx, |this, cx| {
                            if let Some(a) = this.team.first().cloned() {
                                this.open_subagent_panel(&a.id, cx);
                                return true;
                            }
                            // team 只在有事件推过来时才有内容；
                            // 冷启动查看历史时退一步查库，别干等
                            let id = this
                                .store
                                .list_sub_agents()
                                .ok()
                                .and_then(|l| l.first().map(|r| r.id.clone()));
                            match id {
                                Some(id) => {
                                    this.open_subagent_panel(&id, cx);
                                    true
                                }
                                None => false,
                            }
                        })
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                }
            })
            .detach();
        }

        // 测试钩子：ZEX_AUTO_FILE=<路径> 时自动在右侧面板开一个文件页，
        // 用于无人值守验证文件预览的渲染。
        if let Ok(path) = std::env::var("ZEX_AUTO_FILE") {
            let weak = view.downgrade();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(900))
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    // 分号分隔可以一次开多个，用来验证标签栏
                    for p in path.split(';').filter(|p| !p.is_empty()) {
                        this.open_file_tab(p, cx);
                    }
                });
            })
            .detach();
        }

        // 测试钩子：ZEX_AUTO_SWITCH=<mode>:<毫秒> —— 延迟切一次运行模式，
        // 走的是下拉菜单**同一条**路径（含"把挂着的审批按新模式结掉"）。
        //
        // 为什么需要它：这个 bug 的形态是"任务跑一半时切模式不生效"，
        // 而 Wayland 下没法注入鼠标去点下拉。不给一个确定性入口，
        // 这条路径就只能靠人肉点，回归了也发现不了。
        if let Ok(spec) = std::env::var("ZEX_AUTO_SWITCH") {
            let (mode_txt, delay) = match spec.split_once(':') {
                Some((m, d)) => (m.to_string(), d.parse::<u64>().unwrap_or(8000)),
                None => (spec.clone(), 8000),
            };
            let mode = match mode_txt.as_str() {
                "auto_edit" => zex_core::RunMode::AutoEdit,
                "plan" => zex_core::RunMode::Plan,
                "full_access" => zex_core::RunMode::FullAccess,
                _ => zex_core::RunMode::Confirm,
            };
            let weak = view.downgrade();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(delay))
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.run_mode = mode;
                    let sid = zex_core::SessionId::from(this.active_session.clone());
                    let _ = this.store.set_session_mode(&sid, mode);
                    this.push_mode_to_kernel(mode, cx);
                    cx.notify();
                    eprintln!("ZEX_AUTO_SWITCH 已切到 {}", mode.label());
                });
            })
            .detach();
        }

        // 测试钩子：ZEX_AUTO_VIEW=chat 启动后进对话视图。
        //
        // 自动任务那条路不走 `submit()`，所以视图会停在「工作台」——
        // 想截「任务完成」那句话就必须能进对话视图，否则永远截到
        // 工作台的待办列表，看起来像是提示没生效。
        if std::env::var("ZEX_AUTO_VIEW").as_deref() == Ok("chat") {
            let weak = view.downgrade();
            cx.spawn(async move |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(700))
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.mode = ViewMode::Chat;
                    cx.notify();
                });
            })
            .detach();
        }

        // 测试钩子：设了 ZEX_AUTO_PROMPT 就自动提交一条任务。
        // 只用于无人值守地跑通 GUI 全链路（Wayland 下没法模拟输入）。
        if let Ok(prompt) = std::env::var("ZEX_AUTO_PROMPT") {
            if !prompt.trim().is_empty() {
                let tx = view.read_with(cx, |v, _| v.cmd_tx.clone());
                let session = view.read_with(cx, |v, _| v.active_session.clone());
                {
                    // 同步投递即可：内核那边是独立线程
                    let mode = std::env::var("ZEX_AUTO_MODE")
                        .ok()
                        .map(|m| match m.as_str() {
                            "auto_edit" => zex_core::RunMode::AutoEdit,
                            "plan" => zex_core::RunMode::Plan,
                            "full_access" => zex_core::RunMode::FullAccess,
                            _ => zex_core::RunMode::Confirm,
                        });
                    let _ = tx.try_send(UiCommand::UserPrompt {
                        session: zex_core::SessionId::from(session),
                        text: prompt,
                        attachments: vec![],
                        model: None,
                        mode,
                        thinking: None,
                        scope: None,
                        automation: None,
                    });
                }
            }
        }

        view
    }) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("无法创建窗口: {e}");
            return;
        }
    };
    let _ = handle;

    let weak = view.downgrade();
    cx.spawn(async move |cx| {
        while let Some(ev) = event_rx.recv().await {
            let alive = weak
                .update_in(cx, |this, window, cx| this.handle_event(ev, window, cx))
                .is_ok();
            if !alive {
                break;
            }
        }
    })
    .detach();
}

/// 把 MCP 表单里的文本解析成服务配置。
///
/// 参数与环境变量都用空格分隔。做成自由函数是为了能测：
/// `KEY=VALUE` 的边界（缺等号、空键、空值）很容易写错，
/// 而它在 UI 里，不抽出来就只能靠手点。
fn parse_mcp_fields(
    command: &str,
    args: &str,
    env: &str,
) -> std::result::Result<zex_mcp::ServerConfig, String> {
    let command = command.trim().to_string();
    if command.is_empty() {
        return Err("填要启动的命令，例如 npx 或 uvx".into());
    }

    let args: Vec<String> = args.split_whitespace().map(str::to_string).collect();

    let mut map = std::collections::HashMap::new();
    for kv in env.split_whitespace() {
        match kv.split_once('=') {
            Some((k, v)) if !k.is_empty() => {
                map.insert(k.to_string(), v.to_string());
            }
            _ => return Err(format!("环境变量要写成 KEY=VALUE，`{kv}` 不是")),
        }
    }

    Ok(zex_mcp::ServerConfig {
        command,
        args,
        env: map,
    })
}

#[cfg(test)]
mod subagent_routing {
    use super::mirrors_into_active;

    /// 本会话派出的子智能体：动作回流到本会话，用户不用点进去也知道它在干什么。
    #[test]
    fn own_subagent_mirrors() {
        assert!(mirrors_into_active("sub-1", "main", "main"));
    }

    /// 别的会话派出的子智能体：不能进当前会话。
    ///
    /// 回归测试：早先只比对 `agent_session != active`，于是任何后台会话的
    /// 子智能体都把执行过程写进了用户正在看的那个会话，看起来像串台。
    #[test]
    fn foreign_subagent_does_not_mirror() {
        assert!(!mirrors_into_active("sub-2", "other", "main"));
    }

    /// 主对话自己：它不是子智能体，本来就走正常流式显示，不该重复回流。
    #[test]
    fn main_session_never_mirrors() {
        assert!(!mirrors_into_active("main", "main", "main"));
    }

    /// 挂在别的会话下、但会话 id 恰好等于 active 的畸形数据也不能回流。
    #[test]
    fn self_parented_subagent_does_not_mirror() {
        assert!(!mirrors_into_active("main", "main", "main"));
        assert!(!mirrors_into_active("x", "main", "x"));
    }
}

#[cfg(test)]
mod drafts {
    use super::carry_draft;
    use std::collections::HashMap;

    /// 在 A 打了一半就切走：内容要留在 A 名下，不能跟过去。
    ///
    /// 回归测试：输入框是同一个 `TextareaState` 实例，早先切换会话时
    /// 没人搬内容，于是 A 的草稿原样出现在 B 的输入框里 —— 接着发出去
    /// 就串到另一个会话了。
    #[test]
    fn leaving_session_keeps_its_draft() {
        let mut drafts = HashMap::new();
        let shown = carry_draft(&mut drafts, "ses_a", "ses_b", "在 A 打了一半的话");
        assert_eq!(shown, "", "B 的输入框应当是空的");
        assert_eq!(drafts.get("ses_a").map(String::as_str), Some("在 A 打了一半的话"));
    }

    /// 切回自己的会话，草稿要还原。
    #[test]
    fn returning_restores_draft() {
        let mut drafts = HashMap::new();
        carry_draft(&mut drafts, "ses_a", "ses_b", "A 的草稿");
        let shown = carry_draft(&mut drafts, "ses_b", "ses_a", "");
        assert_eq!(shown, "A 的草稿");
    }

    /// 两个会话各留各的，互不覆盖。
    #[test]
    fn drafts_are_per_session() {
        let mut drafts = HashMap::new();
        carry_draft(&mut drafts, "ses_a", "ses_b", "A 的");
        carry_draft(&mut drafts, "ses_b", "ses_c", "B 的");
        assert_eq!(drafts.get("ses_a").map(String::as_str), Some("A 的"));
        assert_eq!(drafts.get("ses_b").map(String::as_str), Some("B 的"));
    }

    /// 空输入不占位：留个空字符串等于记住"这个会话有过草稿"，可它什么都没有。
    #[test]
    fn blank_input_is_not_stored() {
        let mut drafts = HashMap::new();
        carry_draft(&mut drafts, "ses_a", "ses_b", "有内容");
        carry_draft(&mut drafts, "ses_a", "ses_b", "   ");
        assert!(!drafts.contains_key("ses_a"), "清空后不该留着空草稿");
    }

    /// 发出去之后草稿要清掉，否则切走再切回来会"复活"已发送的内容。
    #[test]
    fn sent_message_does_not_come_back() {
        let mut drafts = HashMap::new();
        carry_draft(&mut drafts, "ses_a", "ses_b", "马上要发的话");
        // 发送路径会 remove
        drafts.remove("ses_a");
        let shown = carry_draft(&mut drafts, "ses_b", "ses_a", "");
        assert_eq!(shown, "", "已发送的内容不该再出现");
    }
}

#[cfg(test)]
mod placement {
    use super::Placement;

    #[test]
    fn parse_recognizes_main_and_falls_back_to_panel() {
        assert_eq!(Placement::parse("main"), Placement::Main);
        assert_eq!(Placement::parse("MAIN"), Placement::Main);
        assert_eq!(Placement::parse(" main "), Placement::Main);
        // 配置是给人手改的。写错一个词不该让应用消失，
        // 退回默认位置（面板）比拒绝启动合理
        assert_eq!(Placement::parse("panel"), Placement::Panel);
        assert_eq!(Placement::parse(""), Placement::Panel);
        assert_eq!(Placement::parse("主区域"), Placement::Panel);
        assert_eq!(Placement::parse("Main!"), Placement::Panel);
    }

    #[test]
    fn as_str_round_trips() {
        for p in [Placement::Panel, Placement::Main] {
            assert_eq!(Placement::parse(p.as_str()), p, "{} 往返失败", p.as_str());
        }
    }
}

#[cfg(test)]
mod mcp_form {

    #[test]
    fn mcp_fields_parse_args_and_env() {
        let s = super::parse_mcp_fields(
            "npx",
            "-y @modelcontextprotocol/server-filesystem /tmp",
            "API_KEY=abc DEBUG=1",
        )
        .unwrap();
        assert_eq!(s.command, "npx");
        assert_eq!(
            s.args,
            vec![
                "-y".to_string(),
                "@modelcontextprotocol/server-filesystem".to_string(),
                "/tmp".to_string()
            ]
        );
        assert_eq!(s.env.get("API_KEY").map(String::as_str), Some("abc"));
        assert_eq!(s.env.get("DEBUG").map(String::as_str), Some("1"));
    }

    #[test]
    fn mcp_fields_allow_empty_args_and_env() {
        let s = super::parse_mcp_fields("uvx", "", "  ").unwrap();
        assert!(s.args.is_empty());
        assert!(s.env.is_empty());
    }

    #[test]
    fn mcp_fields_reject_bad_env() {
        // 少了等号、或者键为空，都该明确报错而不是塞个奇怪的变量进去
        for bad in ["NOEQUALS", "=onlyvalue", "OK=1 BROKEN"] {
            let e = super::parse_mcp_fields("npx", "", bad).unwrap_err();
            assert!(e.contains("KEY=VALUE"), "错误信息没说清格式: {e}");
        }
    }

    #[test]
    fn mcp_fields_reject_empty_command() {
        let e = super::parse_mcp_fields("   ", "", "").unwrap_err();
        assert!(e.contains("命令"), "错误信息没说缺什么: {e}");
    }

    #[test]
    fn mcp_fields_value_may_contain_equals() {
        // base64 之类以 = 结尾的值很常见，只能按第一个 = 切
        let s = super::parse_mcp_fields("npx", "", "TOKEN=abc==").unwrap();
        assert_eq!(s.env.get("TOKEN").map(String::as_str), Some("abc=="));
    }
}

#[cfg(test)]
mod slash_rules {
    use super::ChatView;

    #[test]
    fn a_path_is_not_a_command() {
        // 回归：用户以绝对路径开头描述任务时，提示词被当成"未知命令"
        // 吞掉，界面上什么都不会发生。
        assert!(!ChatView::looks_like_command(
            "/home/adam/Workspace/BeiTanXian 在这个目录下创建一个电商应用"
        ));
        assert!(!ChatView::looks_like_command(
            "/etc/nginx/nginx.conf 改一下"
        ));
        assert!(!ChatView::looks_like_command("/tmp"));
    }

    #[test]
    fn real_commands_are_still_commands() {
        for cmd in ["/new", "/clear", "/model", "/help", "/?", "/model deepseek"] {
            assert!(ChatView::looks_like_command(cmd), "`{cmd}` 应该当命令");
        }
        // 打错命令名的仍然要走到"没有这个命令"的提示
        assert!(ChatView::looks_like_command("/modle"));
        // 参数里带斜杠不影响：切模型时模型名常带 `provider/model`
        assert!(ChatView::looks_like_command(
            "/model deepseek/deepseek-flash"
        ));
    }

    #[test]
    fn plain_text_is_not_a_command() {
        assert!(!ChatView::looks_like_command("帮我改个 bug"));
        assert!(!ChatView::looks_like_command(""));
        assert!(!ChatView::looks_like_command("   /home/u/x"));
    }
}

#[cfg(test)]
mod tool_preview {
    // 精确导入而不是 `super::*`：bin crate 顶上有一堆通配导入，
    // 全引进来会让 `#[test]` 的宏展开递归到爆栈
    use super::{
        DIFF_CONTEXT, DiffKind, MAX_WRITE_PREVIEW, ToolPreview, line_diff, model_says, preview_for,
    };

    #[test]
    fn shell_shows_the_command_not_the_json() {
        // 回归：以前把 `{"command":"ls -la"}` 原样摊在卡片上，
        // 还被 compact_args 压成一行
        let args = serde_json::json!({"command": "ls -la"});
        let Some(ToolPreview::Command { text, .. }) = preview_for("shell", &args) else {
            panic!("shell 该给出命令预览");
        };
        assert_eq!(text, "ls -la");
    }

    #[test]
    fn shell_description_rides_along_but_is_optional() {
        let with = serde_json::json!({
            "command": "go build ./...",
            "description": "编译后端，检查有没有类型错误"
        });
        let Some(ToolPreview::Command { text, about }) = preview_for("shell", &with) else {
            panic!("shell 该给出命令预览");
        };
        assert_eq!(text, "go build ./...");
        assert_eq!(about.as_deref(), Some("编译后端，检查有没有类型错误"));

        // 老模型不填这个字段，界面要照常工作
        let without = serde_json::json!({"command": "ls"});
        let Some(ToolPreview::Command { about, .. }) = preview_for("shell", &without) else {
            panic!("没自述也该有预览");
        };
        assert!(about.is_none());
    }

    #[test]
    fn blank_description_is_treated_as_absent() {
        // 模型偶尔给个空串或纯空格，别在界面上留一行空标题
        let args = serde_json::json!({"command": "ls", "description": "   "});
        assert!(model_says(&args).is_none());
    }

    #[test]
    fn write_to_new_file_shows_content() {
        let args = serde_json::json!({
            "path": "/tmp/zex-preview-does-not-exist.rs",
            "content": "fn main() {}\n"
        });
        let Some(ToolPreview::Write { lang, body }) = preview_for("fs_write", &args) else {
            panic!("新文件该按全文展示");
        };
        assert_eq!(lang, "rust");
        assert!(body.contains("fn main"), "实际: {body}");
    }

    #[test]
    fn long_content_is_truncated() {
        let big = "x".repeat(MAX_WRITE_PREVIEW + 500);
        let args = serde_json::json!({"path": "/tmp/zex-big.txt", "content": big});
        let Some(ToolPreview::Write { body, .. }) = preview_for("fs_write", &args) else {
            panic!("该按全文展示");
        };
        assert!(body.chars().count() <= MAX_WRITE_PREVIEW + 40);
        assert!(body.contains("已截断"), "截断要有提示");
    }

    #[test]
    fn other_tools_have_no_preview() {
        // 读文件、搜内容的参数本来就短，原样显示 JSON 更省事
        assert!(preview_for("fs_read", &serde_json::json!({"path": "a"})).is_none());
        assert!(preview_for("grep", &serde_json::json!({"pattern": "x"})).is_none());
    }

    #[test]
    fn diff_keeps_only_changed_lines_plus_context() {
        let lines = line_diff("a\nb\nc\nd\ne\nf\ng", "a\nb\nc\nD\ne\nf\ng");

        let removed: Vec<_> = lines
            .iter()
            .filter(|l| l.kind == DiffKind::Removed)
            .map(|l| l.text.as_str())
            .collect();
        let added: Vec<_> = lines
            .iter()
            .filter(|l| l.kind == DiffKind::Added)
            .map(|l| l.text.as_str())
            .collect();
        assert_eq!(removed, vec!["d"], "只该标出真正改掉的那行");
        assert_eq!(added, vec!["D"]);

        // 上下文不要整篇搬过来
        let same = lines.iter().filter(|l| l.kind == DiffKind::Same).count();
        assert!(same <= DIFF_CONTEXT * 2, "上下文行太多：{same}");
    }

    #[test]
    fn identical_content_has_no_diff() {
        let lines = line_diff("a\nb", "a\nb");
        assert!(
            lines.iter().all(|l| l.kind == DiffKind::Same),
            "内容没变就不该有 - / + 行"
        );
    }

    #[test]
    fn empty_lines_keep_their_place() {
        // 空行也要占位，否则 diff 里少一行会看不出来
        let lines = line_diff("a\n\nb", "a\nX\nb");
        assert!(
            lines
                .iter()
                .any(|l| l.kind == DiffKind::Removed && l.text.is_empty()),
            "被删掉的空行要出现"
        );
    }
}

#[cfg(test)]
mod image_display {
    use super::{ImageViewer, image_src_for, sniff_image_format};
    use gpui_kit::{point, px};

    #[test]
    fn only_show_image_yields_a_source() {
        let args = serde_json::json!({"source": "/tmp/a.png"});
        assert_eq!(
            image_src_for("show_image", &args).as_deref(),
            Some("/tmp/a.png")
        );
        // 别的工具即使参数里有 source 也不该被当成图片
        assert!(image_src_for("web_fetch", &args).is_none());
        assert!(image_src_for("shell", &args).is_none());
    }

    #[test]
    fn shot_path_comes_back_from_history() {
        use super::image_src_from_tool_result;
        // 真实的输出形态：第一行是路径，后面还有提示
        let out = "截图已保存并显示在对话里：/home/adam/.zex/shots/shot-1.png\n\
                   用户能直接看到，不用再描述画面内容。";
        assert_eq!(
            image_src_from_tool_result(Some("browser_screenshot"), out).as_deref(),
            Some("/home/adam/.zex/shots/shot-1.png")
        );
    }

    #[test]
    fn truncated_shot_still_yields_its_path() {
        use super::image_src_from_tool_result;
        // 截断说明是第二段，不能把路径那行挤掉
        let out = "截图已保存并显示在对话里：/tmp/a.png\n\n\
                   注意：页面总高 33657px，只截了前 8000px。";
        assert_eq!(
            image_src_from_tool_result(Some("browser_screenshot"), out).as_deref(),
            Some("/tmp/a.png")
        );
    }

    #[test]
    fn other_tools_do_not_grow_images() {
        use super::image_src_from_tool_result;
        let out = "截图已保存并显示在对话里：/tmp/a.png";
        // 名字对不上就不认：别的工具输出里出现同样的话不该被当成图
        assert!(image_src_from_tool_result(Some("shell"), out).is_none());
        // 没有前缀的普通输出
        assert!(image_src_from_tool_result(Some("browser_screenshot"), "ok").is_none());
        // 前缀后是空的
        assert!(
            image_src_from_tool_result(Some("browser_screenshot"), "截图已保存并显示在对话里：")
                .is_none()
        );
    }

    #[test]
    fn replaying_history_keeps_the_screenshot() {
        use super::history_to_items;
        // 一条调用 + 一条结果，走和真实加载一样的路径
        let msgs = vec![
            zex_core::Message::Assistant {
                content: vec![zex_core::Part::Text {
                    text: "截好了".into(),
                }],
                tool_calls: vec![zex_core::ToolCall {
                    id: zex_core::ToolCallId::new("c1"),
                    name: "browser_screenshot".into(),
                    arguments: serde_json::json!({"full_page": true}),
                }],
            },
            zex_core::Message::Tool {
                call_id: zex_core::ToolCallId::new("c1"),
                name: Some("browser_screenshot".into()),
                content: format!(
                    "{}~/.zex/shots/shot-9.png\n用户能直接看到。",
                    zex_tools::browser::SHOT_SAVED_PREFIX
                ),
                is_error: false,
                meta: None,
            },
        ];
        let items = history_to_items(&msgs);
        let src: Vec<String> = items
            .iter()
            .flat_map(|m| match &m.kind {
                super::MsgKind::ToolGroup { steps } => steps
                    .iter()
                    .filter_map(|s| s.image_src.clone())
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(src, vec!["~/.zex/shots/shot-9.png".to_string()]);
    }

    #[test]
    fn replay_prefers_meta_over_the_old_text_bridge() {
        use super::history_to_items;
        // 新数据：meta 里带路径，正文里那句提示已经在文案上动了手脚 ——
        // 只要 meta 在，就按 meta 来
        let msgs = vec![
            zex_core::Message::Assistant {
                content: vec![zex_core::Part::Text { text: "好".into() }],
                tool_calls: vec![zex_core::ToolCall {
                    id: zex_core::ToolCallId::new("c1"),
                    name: "browser_screenshot".into(),
                    arguments: serde_json::json!({"full_page": true}),
                }],
            },
            zex_core::Message::Tool {
                call_id: zex_core::ToolCallId::new("c1"),
                name: Some("browser_screenshot".into()),
                content: "截图已保存".into(),
                is_error: false,
                meta: Some(serde_json::json!({
                    "kind": "image",
                    "source": "/home/u/.zex/shots/shot-3.png"
                })),
            },
        ];
        let items = history_to_items(&msgs);
        let src: Vec<String> = items
            .iter()
            .flat_map(|m| match &m.kind {
                super::MsgKind::ToolGroup { steps } => {
                    steps.iter().filter_map(|s| s.image_src.clone()).collect()
                }
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(src, vec!["/home/u/.zex/shots/shot-3.png".to_string()]);
    }

    #[test]
    fn one_session_takes_one_address() {
        use super::dedupe_bindings;
        let mut b = std::collections::BTreeMap::new();
        b.insert("oc_a".into(), "ses_1".into());
        b.insert("oc_b".into(), "ses_1".into()); // 冲突：都指向 ses_1
        b.insert("oc_c".into(), "ses_2".into());

        let (out, dropped) = dedupe_bindings(&b);
        assert_eq!(out.len(), 2, "一个会话只留一个地址");
        assert_eq!(dropped, vec!["oc_b".to_string()], "多余的记下来");
        // 保留字典序最小的，结果可复现
        assert_eq!(out.get("oc_a").map(String::as_str), Some("ses_1"));
        assert_eq!(out.get("oc_c").map(String::as_str), Some("ses_2"));
    }

    #[test]
    fn dedupe_keeps_clean_configs_untouched() {
        use super::dedupe_bindings;
        let mut b = std::collections::BTreeMap::new();
        b.insert("oc_a".into(), "ses_1".into());
        b.insert("ou_me".into(), "ses_2".into());
        let (out, dropped) = dedupe_bindings(&b);
        assert_eq!(out, b);
        assert!(dropped.is_empty());
    }

    #[test]
    fn chat_id_binding_wins_over_open_id() {
        use super::resolve_im_session;
        let mut b = std::collections::BTreeMap::new();
        b.insert("oc_group1".into(), "ses_group".into());
        b.insert("ou_me".into(), "ses_me".into());

        // 群里说话：群绑了就用群（整个群进一个会话）
        assert_eq!(
            resolve_im_session(&b, "oc_group1", "ou_someone").as_deref(),
            Some("ses_group")
        );
        // 私聊：没有 chat 绑定，退到人
        assert_eq!(
            resolve_im_session(&b, "oc_private_x", "ou_me").as_deref(),
            Some("ses_me")
        );
        // 都对不上：没有隐式归属
        assert_eq!(resolve_im_session(&b, "oc_other", "ou_stranger"), None);
    }

    #[test]
    fn open_id_alone_is_enough() {
        // 用户手上只有自己的 open_id（白名单里那个），
        // 单聊的 chat_id 他根本看不到 —— 这种绑定必须能用
        use super::resolve_im_session;
        let mut b = std::collections::BTreeMap::new();
        b.insert("ou_e64050b69f05685bb8a301d2445146f1".into(), "ses_a".into());
        assert_eq!(
            resolve_im_session(&b, "oc_whatever", "ou_e64050b69f05685bb8a301d2445146f1").as_deref(),
            Some("ses_a")
        );
    }

    #[test]
    fn two_sessions_two_addresses() {
        // A 会话绑人、B 会话绑群，互不干扰
        use super::{chat_for_session, resolve_im_session};
        let mut b = std::collections::BTreeMap::new();
        b.insert("ou_me".into(), "ses_a".into());
        b.insert("oc_group".into(), "ses_b".into());

        assert_eq!(
            resolve_im_session(&b, "oc_dm", "ou_me").as_deref(),
            Some("ses_a")
        );
        assert_eq!(
            resolve_im_session(&b, "oc_group", "ou_other").as_deref(),
            Some("ses_b")
        );
        // 反向也对得上
        assert_eq!(chat_for_session(&b, "ses_a").as_deref(), Some("ou_me"));
        assert_eq!(chat_for_session(&b, "ses_b").as_deref(), Some("oc_group"));
    }

    #[test]
    fn only_bound_chats_map_to_a_session() {
        use super::chat_for_session;
        let mut b = std::collections::BTreeMap::new();
        b.insert("oc_abc".to_string(), "ses_42".to_string());

        // 绑定的会话反查得到群
        assert_eq!(chat_for_session(&b, "ses_42").as_deref(), Some("oc_abc"));
        // 没绑定的会话不是 IM 会话，PC 上聊的不该发到手机
        assert_eq!(chat_for_session(&b, "ses_other"), None);
        // 旧的 `im-` 前缀不再被当成 IM 会话：
        // 群和会话是手工配对的，没有隐式归属
        assert_eq!(chat_for_session(&b, "im-oc_xyz"), None);
    }

    #[test]
    fn mapping_is_one_chat_to_one_session() {
        use super::chat_for_session;
        // 图上的形状：三个群各连一个会话
        let mut b = std::collections::BTreeMap::new();
        b.insert("oc_1".into(), "ses_a".into());
        b.insert("oc_2".into(), "ses_b".into());
        b.insert("oc_3".into(), "ses_c".into());

        assert_eq!(chat_for_session(&b, "ses_a").as_deref(), Some("oc_1"));
        assert_eq!(chat_for_session(&b, "ses_b").as_deref(), Some("oc_2"));
        assert_eq!(chat_for_session(&b, "ses_c").as_deref(), Some("oc_3"));
        // 没配对的会话不属于任何群
        assert_eq!(chat_for_session(&b, "ses_d"), None);
    }

    #[test]
    fn approval_notice_says_what_and_where() {
        use super::approval_notice;
        let req = zex_core::event::ApprovalRequest {
            id: zex_core::ApprovalId::generate(),
            turn: zex_core::TurnId::generate(),
            tool: "shell".into(),
            risk: zex_core::Risk::Destructive,
            arguments: serde_json::json!({"command": "rm -rf /tmp/build"}),
            summary: "会删除目录".into(),
            grantable: false,
            tainted: false,
        };
        let text = approval_notice(&req);
        // 四件事缺一不可：哪个工具、多危险、为什么、要干嘛
        assert!(text.contains("shell"), "要写清工具：{text}");
        assert!(text.contains("会删除目录"), "要写清原因：{text}");
        assert!(text.contains("rm -rf"), "要把命令本身露出来：{text}");
        assert!(text.contains("电脑上"), "要指明去哪批：{text}");
        assert!(!text.contains("批准</"), "这版不该有按钮占位");
    }

    #[test]
    fn blank_source_is_ignored() {
        let args = serde_json::json!({"source": "   "});
        assert!(image_src_for("show_image", &args).is_none());
        // 参数缺字段、或者不是字符串，都不能 panic
        assert!(image_src_for("show_image", &serde_json::json!({})).is_none());
        assert!(image_src_for("show_image", &serde_json::json!({"source": 42})).is_none());
    }

    #[test]
    fn sniffs_format_from_magic_bytes() {
        use gpui_kit::ImageFormat;
        assert_eq!(
            sniff_image_format(&[0x89, b'P', b'N', b'G', 0x0D]),
            ImageFormat::Png
        );
        assert_eq!(sniff_image_format(&[0xFF, 0xD8, 0xFF]), ImageFormat::Jpeg);
        assert_eq!(sniff_image_format(b"GIF89a"), ImageFormat::Gif);
        assert_eq!(
            sniff_image_format(b"RIFF\x00\x00\x00\x00WEBPVP8"),
            ImageFormat::Webp
        );
        assert_eq!(sniff_image_format(b"BM\x00\x00"), ImageFormat::Bmp);
    }

    #[test]
    fn pan_is_clamped_to_image_edges() {
        use super::ImageViewer;
        // 图片 1800x1300 放在 1000x800 的视口里：横向能拖 (1800-1000)/2=400，
        // 纵向 (1300-800)/2=250
        let p = ImageViewer::clamp_pan(
            point(px(9999.0), px(-9999.0)),
            (1800.0, 1300.0),
            (1000.0, 800.0),
        );
        assert!(
            (f32::from(p.x) - 400.0).abs() < 0.5,
            "横向钳到 400，实际 {}",
            f32::from(p.x)
        );
        assert!(
            (f32::from(p.y) + 250.0).abs() < 0.5,
            "纵向钳到 -250，实际 {}",
            f32::from(p.y)
        );
    }

    #[test]
    fn small_image_cannot_be_dragged_away() {
        use super::ImageViewer;
        // 图片比视口小：拖不动。否则能把图拖出屏幕，只剩一片空白，
        // 用户会以为图没了
        let p = ImageViewer::clamp_pan(
            point(px(500.0), super::px(500.0)),
            (300.0, 200.0),
            (1000.0, 800.0),
        );
        assert_eq!(f32::from(p.x), 0.0);
        assert_eq!(f32::from(p.y), 0.0);
    }

    #[test]
    fn zooming_enlarges_the_image_so_pan_gets_room() {
        use super::ImageViewer;
        // 100% 时 900x650；放大到 2 倍应该翻倍，
        // 否则"放大"只是把同一张图重新描一遍
        let mut v = ImageViewer::new("x".into());
        let (w1, h1) = v.img_size();
        v.zoom = 2.0;
        let (w2, h2) = v.img_size();
        assert!((w2 - w1 * 2.0).abs() < 1.0, "{w1} → {w2}");
        assert!((h2 - h1 * 2.0).abs() < 1.0, "{h1} → {h2}");
        // 放大后才有拖动空间
        let roomy =
            ImageViewer::clamp_pan(point(px(300.0), super::px(0.0)), (w2, h2), (1000.0, 800.0));
        assert!((f32::from(roomy.x) - 300.0).abs() < 1.0);
    }

    #[test]
    fn unknown_bytes_fall_back_to_png() {
        // 扩展名和真实格式对不上时不该直接报错：先按 PNG 试，
        // 解不出来显示裂图，比"无法显示"更接近用户预期
        assert_eq!(
            sniff_image_format(b"totally not an image"),
            gpui_kit::ImageFormat::Png
        );
    }

    #[test]
    fn loads_local_file_bytes() {
        use super::load_image_bytes;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        // 真 PNG 文件头足够让嗅探认出格式
        let png: [u8; 12] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        std::fs::write(&path, png).unwrap();

        let bytes = load_image_bytes(&path.to_string_lossy()).unwrap();
        assert_eq!(bytes.len(), png.len());
        assert_eq!(sniff_image_format(&bytes), gpui_kit::ImageFormat::Png);
    }

    #[test]
    fn missing_file_says_so() {
        use super::load_image_bytes;
        let e = load_image_bytes("/nope/does-not-exist.png").unwrap_err();
        assert!(e.contains("读不到文件"), "错误信息要能看懂，实际是：{e}");
    }

    /// 真机抓一张网络图。默认不跑（要联网），需要时：
    /// `cargo test -p zex-app downloads_remote -- --ignored`
    #[test]
    #[ignore]
    fn downloads_remote_image() {
        use super::load_image_bytes;
        let bytes = load_image_bytes("https://www.rust-lang.org/static/images/rust-logo-blk.svg")
            .expect("下载失败");
        assert!(!bytes.is_empty());
    }

    #[test]
    fn zoom_is_clamped() {
        let v = ImageViewer::new("x".into());
        assert!((v.zoomed(2.0) - 2.0).abs() < f32::EPSILON);
        // 连按放大到离谱也不该超过上限
        assert!((v.zoomed(1000.0) - ImageViewer::MAX_ZOOM).abs() < f32::EPSILON);
        // 缩到看不见同样不行
        assert!((v.zoomed(0.0001) - ImageViewer::MIN_ZOOM).abs() < f32::EPSILON);
    }

    #[test]
    fn zoom_accumulates_from_current_value() {
        let mut v = ImageViewer::new("x".into());
        v.zoom = v.zoomed(1.18);
        v.zoom = v.zoomed(1.18);
        assert!((v.zoom - 1.18 * 1.18).abs() < 0.001);
    }
}

#[cfg(test)]
mod panel_active {
    // 精确导入：`super::*` 会把 bin 顶上那堆通配导入全带进来，
    // `#[test]` 的宏展开会递归到爆栈（同 tool_preview 的注释）
    use super::{ExtensionPanel, PanelTab, Placement, resolve_active};

    fn ext(id: &str, placement: Placement) -> PanelTab {
        PanelTab::Extension(ExtensionPanel {
            id: id.into(),
            name: id.into(),
            session: format!("ext-{id}"),
            placement,
            view: None,
            error: None,
            streaming: None,
            status: String::new(),
            net_request: None,
            clip_request: false,
            clip_read: false,
            clip_write: false,
        })
    }

    /// 回归：开了多个应用之后点标签没反应。
    ///
    /// 根因是渲染时直接取"第一个留在面板里的页"，把 `active` 完全忽略了。
    /// 单开一个应用时 `active` 恰好是 0，看起来正常，所以才漏到了线上。
    #[test]
    fn clicking_a_tab_actually_switches() {
        let tabs = vec![ext("a", Placement::Panel), ext("b", Placement::Panel)];
        assert_eq!(resolve_active(&tabs, 0), Some(0));
        assert_eq!(resolve_active(&tabs, 1), Some(1));
    }

    /// 三个的时候也不能只会显示第一个。
    #[test]
    fn any_tab_can_become_active() {
        let tabs = vec![
            ext("a", Placement::Panel),
            ext("b", Placement::Panel),
            ext("c", Placement::Panel),
        ];
        for i in 0..3 {
            assert_eq!(
                resolve_active(&tabs, i),
                Some(i),
                "第 {i} 个标签应该能被选中"
            );
        }
    }

    /// `active` 指向被挪到主区域的应用时，退回第一个还在面板里的。
    /// 那个应用的标签已经从标签栏消失了，再拿它渲染就和标签栏对不上。
    #[test]
    fn active_pointing_at_main_falls_back() {
        let tabs = vec![
            ext("a", Placement::Main),
            ext("b", Placement::Panel),
            ext("c", Placement::Panel),
        ];
        assert_eq!(resolve_active(&tabs, 0), Some(1));
        assert_eq!(resolve_active(&tabs, 2), Some(2));
    }

    /// 全都在主区域：面板没有可渲染的页。
    #[test]
    fn no_panel_tabs_means_nothing_to_render() {
        let tabs = vec![ext("a", Placement::Main)];
        assert_eq!(resolve_active(&tabs, 0), None);
        assert_eq!(resolve_active(&[], 0), None);
    }

    /// `active` 越界（关标签后没及时校正）不该 panic，退到第一个可见页。
    #[test]
    fn out_of_range_active_does_not_panic() {
        let tabs = vec![ext("a", Placement::Panel)];
        assert_eq!(resolve_active(&tabs, 9), Some(0));
    }
}

#[cfg(test)]
mod glass {
    // 精确导入：`super::*` 会让 `#[test]` 的宏展开递归爆栈
    use super::blur_image_bytes;
    use image::{ImageFormat, Rgba, RgbaImage};

    fn png_of(w: u32, h: u32, px: impl Fn(u32, u32) -> Rgba<u8>) -> Vec<u8> {
        let mut img = RgbaImage::new(w, h);
        for y in 0..h {
            for x in 0..w {
                img.put_pixel(x, y, px(x, y));
            }
        }
        let mut out = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)
            .expect("编码测试图");
        out
    }

    /// 模糊后：尺寸减半（少占内存、显示时放大又是一层柔化）、
    /// 仍然是合法 PNG（不能交给 gpui 一个它认不出的格式）。
    #[test]
    fn blur_halves_size_and_stays_png() {
        let src = png_of(800, 480, |_, _| Rgba([10, 20, 30, 255]));
        let out = blur_image_bytes(&src, 12.0).expect("应该能模糊");

        assert_eq!(&out[..4], &[0x89, b'P', b'N', b'G'], "输出必须是 PNG");
        let back = image::load_from_memory(&out).expect("输出要能解回来");
        assert_eq!((back.width(), back.height()), (400, 240));
    }

    /// 真正验一遍"糊了"：左黑右白的分界线在原图里是突变，
    /// 模糊之后必须出现过渡像素。只验尺寸的话，一个没做任何处理的
    /// 缩放也能通过，等于没测。
    #[test]
    fn blur_actually_smooths_an_edge() {
        let src = png_of(800, 480, |x, _| {
            if x < 400 {
                Rgba([0, 0, 0, 255])
            } else {
                Rgba([255, 255, 255, 255])
            }
        });
        let out = blur_image_bytes(&src, 16.0).expect("应该能模糊");
        let back = image::load_from_memory(&out).expect("解回来").to_rgba8();

        // 输出 400x240，分界线在 x≈200。取那一竖排，应该是过渡色
        let mid = back.get_pixel(200, 120)[0];
        assert!(mid > 5 && mid < 250, "分界线处应该是过渡色，实际 {mid}");
        let left = back.get_pixel(8, 120)[0];
        let right = back.get_pixel(392, 120)[0];
        assert!(left < 60, "左半边应该还是暗的，实际 {left}");
        assert!(right > 195, "右半边应该还是亮的，实际 {right}");
    }

    /// 坏数据要报错，不能 panic：用户把 .txt 改名成 .jpg 是常事。
    #[test]
    fn garbage_input_is_an_error_not_a_panic() {
        assert!(blur_image_bytes(b"definitely not an image", 8.0).is_err());
    }
}
