//! 界面配色。
//!
//! 所有颜色都从 [`Palette`] 取，渲染代码只写语义名（`rgb(palette().text)`），
//! 不写字面量。换一套配色 = 换一个 `Palette` 实例，不必在两万行渲染代码里
//! 逐个搜十六进制。
//!
//! ## 为什么是全局静态
//!
//! 颜色要在 `md_style(scale)`、`section_label(text)` 这类**自由函数**里用到，
//! 它们没有 `cx` 可以传。给几十个函数加参数只是把问题搬了个地方，所以配色
//! 放全局。代价是 `palette()` 每次调用要拿一次读锁 —— 一帧几百次，
//! 相对渲染本身的成本可以忽略。
//!
//! ## 为什么字段是 `u32`
//!
//! 渲染处照旧写 `rgb(...)`。存 `Hsla` 会让每个调用点多一次转换，而且主题
//! 文件里写的是 `#rrggbb`，`u32` 是这条链路上最窄的那一段。

use std::sync::{OnceLock, RwLock};

/// 一套完整的界面配色。
///
/// 字段按用途分组：底色从浅到深分档，文字从重到轻分档，品牌色单独一组。
/// 分档的数量不是随手定的 —— 少一档就分不出层级（卡片和背景糊在一起），
/// 多一档又没人能说清该用哪一个。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    /// 主背景：消息流、设置页。
    pub bg_main: u32,
    /// 侧栏背景，比主背景深一档。
    pub bg_sidebar: u32,
    /// 悬停底色。
    pub bg_hover: u32,
    /// 次级容器：工具卡片、附件条、用户气泡。
    pub bg_tool: u32,
    /// 比 `bg_tool` 再浅一点的结果区。
    pub bg_result: u32,
    /// 输入框底色。
    pub bg_input: u32,

    /// 正文。
    pub text: u32,
    /// 次级文字：说明、时间戳、参数摘要。
    pub text_muted: u32,
    /// 三级文字：分区标题、提示语。再浅就看不清了。
    pub text_dim: u32,

    /// 主线：分隔、卡片描边。
    pub border: u32,
    /// 弱线：卡片内部、几乎只做暗示。
    pub border_soft: u32,

    /// 品牌主色：主操作、选中态、正在跑的标记。
    pub brand: u32,
    /// 品牌色的浅底，用于选中背景、标签。
    pub brand_soft: u32,
    /// 品牌色的描边。
    pub brand_border: u32,
    /// 压在品牌色上的前景（按钮文字、图标）。
    ///
    /// 必须单独一个字段，不能拿 `bg_main` 顶替：浅色主题下两者都是白，
    /// 看不出区别；深色主题下 `bg_main` 变黑，字就直接消失了。
    pub on_brand: u32,

    /// 成功。
    pub ok: u32,
    /// 成功的浅底。
    pub ok_soft: u32,
    /// 失败、危险、删除。
    pub danger: u32,
    /// 危险的浅底。
    pub danger_soft: u32,

    /// 遮罩色（弹层后面压暗的那一层）。调用处自己叠加透明度。
    ///
    /// 深浅主题下都接近纯黑：遮罩的作用是"把底下压下去"，
    /// 深色主题里再换成一个浅色就变成"把底下打亮"了，意思正好反了。
    pub overlay: u32,

    /// 这套配色是不是深色。
    ///
    /// 有些东西不是"颜色"但也得跟着深浅变 —— 代码块的高亮配色、窗口的
    /// 系统外观（决定原生滚动条和标题栏的明暗）。它们需要一个明确的开关，
    /// 而不是从 `bg_main` 反推亮度：反推出来的值在自定义主题里不可靠。
    pub is_dark: bool,
}

impl Palette {
    /// 浅色配色（默认）。
    pub const fn light() -> Self {
        Self {
            bg_main: 0xFFFFFF,
            bg_sidebar: 0xF8F9FA,
            bg_hover: 0xF1F3F4,
            bg_tool: 0xF5F6F7,
            bg_result: 0xFAFBFC,
            bg_input: 0xFFFFFF,

            text: 0x202124,
            text_muted: 0x737B86,
            text_dim: 0x9AA0A6,

            border: 0xE8EAED,
            border_soft: 0xF1F3F4,

            brand: 0x2563EB,
            brand_soft: 0xEFF6FF,
            brand_border: 0xBFDBFE,
            on_brand: 0xFFFFFF,

            ok: 0x16A34A,
            ok_soft: 0xDCFCE7,
            danger: 0xDC2626,
            danger_soft: 0xFEE2E2,

            overlay: 0x000000,

            is_dark: false,
        }
    }

    /// 深色配色。
    ///
    /// 底色不用纯黑：纯黑配浅字对比过硬，长段落读起来刺眼。取 #1A1B1E 这一档
    /// 近黑，把对比度留在"清楚"而不是"扎眼"。
    ///
    /// 品牌蓝在深底上要提亮（#2563EB → #60A5FA）：同一个蓝在深色背景上
    /// 对比度会掉一大截，不提亮就沉下去了。
    pub const fn dark() -> Self {
        Self {
            bg_main: 0x1A1B1E,
            bg_sidebar: 0x141518,
            bg_hover: 0x26282D,
            bg_tool: 0x212328,
            bg_result: 0x1E2024,
            bg_input: 0x212328,

            text: 0xE6E8EB,
            text_muted: 0x9BA1A9,
            text_dim: 0x6B7280,

            border: 0x2E3138,
            border_soft: 0x24262B,

            brand: 0x60A5FA,
            brand_soft: 0x1E3A5F,
            brand_border: 0x2B4C7E,
            on_brand: 0x0B1220,

            ok: 0x4ADE80,
            ok_soft: 0x14351F,
            danger: 0xF87171,
            danger_soft: 0x3B1A1A,

            overlay: 0x000000,

            is_dark: true,
        }
    }
}

impl Default for Palette {
    fn default() -> Self {
        Self::light()
    }
}

impl Palette {
    /// 按深浅取那一套内置配色。
    pub const fn for_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

/// 全局当前配色。
static CURRENT: OnceLock<RwLock<Palette>> = OnceLock::new();

fn cell() -> &'static RwLock<Palette> {
    CURRENT.get_or_init(|| RwLock::new(Palette::light()))
}

/// 取当前配色。
///
/// 返回的是拷贝（20 个 `u32`，80 字节）而不是引用：引用要背锁的生命周期，
/// 调用点会变得很难写，而 80 字节的内存拷贝比拿一个 guard 还便宜。
pub fn palette() -> Palette {
    match cell().read() {
        Ok(guard) => *guard,
        // 别的线程在写的时候 panic 了。配色本身是完整可用的，
        // 没有理由因为一次写失败就让整个界面取不到颜色
        Err(poisoned) => *poisoned.into_inner(),
    }
}

/// 换一套配色。下一次渲染生效。
pub fn set_palette(next: Palette) {
    match cell().write() {
        Ok(mut guard) => *guard = next,
        Err(poisoned) => *poisoned.into_inner() = next,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 浅色配色的每个字段都必须等于 token 化之前那些常量。
    ///
    /// 这个测试的唯一作用：证明"把常量搬进 Palette"没有顺手改掉任何一个
    /// 颜色值。颜色改动应该是显式的，不能混在重构里悄悄发生。
    #[test]
    fn light_palette_matches_the_original_constants() {
        let p = Palette::light();
        assert_eq!(p.bg_main, 0xFFFFFF);
        assert_eq!(p.bg_sidebar, 0xF8F9FA);
        assert_eq!(p.bg_hover, 0xF1F3F4);
        assert_eq!(p.bg_tool, 0xF5F6F7);
        assert_eq!(p.bg_result, 0xFAFBFC);
        assert_eq!(p.bg_input, 0xFFFFFF);
        assert_eq!(p.text, 0x202124);
        assert_eq!(p.text_muted, 0x737B86);
        assert_eq!(p.text_dim, 0x9AA0A6);
        assert_eq!(p.border, 0xE8EAED);
        assert_eq!(p.border_soft, 0xF1F3F4);
        assert_eq!(p.brand, 0x2563EB);
        assert_eq!(p.brand_soft, 0xEFF6FF);
        assert_eq!(p.brand_border, 0xBFDBFE);
        assert_eq!(p.on_brand, 0xFFFFFF);
        assert_eq!(p.ok, 0x16A34A);
        assert_eq!(p.ok_soft, 0xDCFCE7);
        assert_eq!(p.danger, 0xDC2626);
        assert_eq!(p.danger_soft, 0xFEE2E2);
        assert_eq!(p.overlay, 0x000000);
        assert!(!p.is_dark);
    }

    /// 深色和浅色必须是两套，抄错一份（复制粘贴改一半）很难靠肉眼发现。
    #[test]
    fn dark_is_actually_dark() {
        let d = Palette::dark();
        let l = Palette::light();
        assert_ne!(d.bg_main, l.bg_main);
        // 底色亮度低于正文亮度，才成立
        let lum = |c: u32| {
            let r = (c >> 16) & 0xFF;
            let g = (c >> 8) & 0xFF;
            let b = c & 0xFF;
            0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32
        };
        assert!(lum(d.bg_main) < 64.0, "深色主背景不够深");
        assert!(lum(d.text) > 190.0, "深色主题的正文不够亮");
        assert!(lum(l.bg_main) > 200.0, "浅色主背景不够浅");
    }

    #[test]
    fn set_palette_round_trips() {
        let original = palette();
        set_palette(Palette::dark());
        assert_eq!(palette(), Palette::dark());
        set_palette(original);
        assert_eq!(palette(), original);
    }
}
