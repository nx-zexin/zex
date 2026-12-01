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

/// 主题的背景图。
///
/// 只铺在主区域（消息流）上，侧栏和面板保持实色 —— 整窗铺图需要把
/// 界面改成半透明，而 GPUI 没有背景模糊，半透明面板会让图直接压在
/// 字后面，读起来很吃力。
#[derive(Debug, Clone, PartialEq)]
pub struct BackgroundSpec {
    /// 图片路径。相对路径的基准是主题文件所在目录。
    pub image: std::path::PathBuf,
    /// 图与底色混合的比例，0.0–1.0。解析时已夹到范围内。
    pub opacity: f32,
    /// 铺法。
    pub fit: BgFit,
    /// 铺到哪些区域。
    pub scope: BgScope,
    /// 高斯模糊半径（像素）。`0` = 不模糊。
    ///
    /// 只作用在**侧栏那一层**：主区域始终用清晰的图。GPUI 没有实时
    /// backdrop blur，做不了真正的毛玻璃，所以侧栏的模糊版是加载时
    /// 预先算好的另一张图。
    pub blur: f32,
}

/// 背景图铺到哪些区域。
///
/// 往侧栏铺不是"把侧栏也画一遍图"：侧栏底色改成透明，背景层挂在
/// 侧栏和主区域的共同容器上，图从下面透上来。这样两边的图是同一张、
/// 位置连续 —— 各画一遍会在侧栏边界处错位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BgScope {
    /// 只铺主区域（消息流）。侧栏和右侧面板保持原色。
    #[default]
    Main,
    /// 主区域 + 左侧栏。侧栏的底色改由背景图接替。
    Sidebar,
    /// 主区域 + 左侧栏 + 右侧面板。侧栏和面板都可以再模糊
    /// （见 [`BackgroundSpec::blur`]）。
    All,
    /// 整个窗口：在 `All` 的基础上把标题栏也铺上，做出无边框的沉浸感。
    ///
    /// 标题栏本身有底色（和侧栏同色），所以这一档要把它转成透明，
    /// 否则图会在标题栏下沿被切开。
    Window,
}

impl BgScope {
    /// 认配置文件里的写法。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "main" => Some(Self::Main),
            "sidebar" => Some(Self::Sidebar),
            "all" => Some(Self::All),
            "window" => Some(Self::Window),
            _ => None,
        }
    }

    /// 写回配置用的名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Sidebar => "sidebar",
            Self::All => "all",
            Self::Window => "window",
        }
    }

    /// 背景层是否要挂在侧栏和主区域的共同容器上。
    pub fn covers_sidebar(self) -> bool {
        matches!(self, Self::Sidebar | Self::All | Self::Window)
    }

    /// 右侧面板是否也要透出背景（并且可以被模糊）。
    ///
    /// 面板是「应用和工具的地盘」，默认保持实色：它上面跑的是别人写的
    /// 界面，底下透一张照片会让那些界面显得飘。
    pub fn covers_panel(self) -> bool {
        matches!(self, Self::All | Self::Window)
    }

    /// 背景图是否要铺到标题栏（即挂在最外层、盖住整个窗口）。
    pub fn covers_titlebar(self) -> bool {
        matches!(self, Self::Window)
    }
}

/// 背景图的铺法。
///
/// 只有两种：GPUI 的 `ObjectFit` 不支持平铺，做不出重复纹理。想要纹理感，
/// 把图本身画成一张大图用 `cover`，比在半成品上堆网格稳。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BgFit {
    /// 铺满，超出的部分裁掉。照片类图片用这个。
    #[default]
    Cover,
    /// 完整放进可见区，剩下的露出底色。不想裁掉画面时用。
    Contain,
}

impl BgFit {
    /// 认配置文件里的写法。认不出返回 `None`，由调用处决定怎么报。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cover" => Some(Self::Cover),
            "contain" => Some(Self::Contain),
            _ => None,
        }
    }

    /// 写回配置用的名字。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Contain => "contain",
        }
    }
}

/// 没写 `opacity` 时的默认值。
///
/// 取 0.55 而不是更高：正文是直接画在底色上的（助手回复没有气泡），
/// 图再重一点，浅色主题下深色照片会把字压得看不清。
pub const DEFAULT_BG_OPACITY: f32 = 0.55;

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
/// 当前生效的背景图。与配色分开存：`Palette` 是 `Copy` 的 `u32` 表，
/// 塞进去会让 89 处 `palette().bg_*` 全部退化成非 `Copy`。
static BG: OnceLock<RwLock<Option<BackgroundSpec>>> = OnceLock::new();

fn bg_cell() -> &'static RwLock<Option<BackgroundSpec>> {
    BG.get_or_init(|| RwLock::new(None))
}

/// 当前生效的背景图。`None` 表示纯色界面。
pub fn background() -> Option<BackgroundSpec> {
    match bg_cell().read() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

fn set_background(next: Option<BackgroundSpec>) {
    let cell = bg_cell();
    match cell.write() {
        Ok(mut g) => *g = next,
        Err(poisoned) => *poisoned.into_inner() = next,
    }
}

/// 换一套配色。下一次渲染生效。
pub fn set_palette(next: Palette) {
    match cell().write() {
        Ok(mut guard) => *guard = next,
        Err(poisoned) => *poisoned.into_inner() = next,
    }
}

// ─── 主题文件 ───

/// 用户写的主题文件（`~/.zex/themes/*.json`）。
///
/// 一个文件里放深浅两套，系统切换明暗时自动挑对应那套。缺哪一套就回退
/// 内置的对应配色 —— 只想要深色、或者只想改浅色的几个颜色，都允许。
///
/// 字段名和 [`Palette`] 完全一致：看代码和看配置文件是同一套词汇，
/// 不用维护一张映射表。
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ThemeFile {
    /// 主题名，显示在设置页里。
    pub name: String,
    /// 作者，纯展示。
    #[serde(default)]
    pub author: Option<String>,
    /// 浅色那一套。
    #[serde(default)]
    pub light: Option<RawPalette>,
    /// 深色那一套。
    #[serde(default)]
    pub dark: Option<RawPalette>,
}

/// 主题文件里的一套配色：字段全部可选，没写的沿用内置默认。
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RawPalette {
    /// 主背景。
    pub bg_main: Option<String>,
    /// 侧栏背景。
    pub bg_sidebar: Option<String>,
    /// 悬停底色。
    pub bg_hover: Option<String>,
    /// 次级容器。
    pub bg_tool: Option<String>,
    /// 结果区。
    pub bg_result: Option<String>,
    /// 输入框底色。
    pub bg_input: Option<String>,
    /// 正文。
    pub text: Option<String>,
    /// 次级文字。
    pub text_muted: Option<String>,
    /// 三级文字。
    pub text_dim: Option<String>,
    /// 主线。
    pub border: Option<String>,
    /// 弱线。
    pub border_soft: Option<String>,
    /// 品牌色。
    pub brand: Option<String>,
    /// 品牌浅底。
    pub brand_soft: Option<String>,
    /// 品牌描边。
    pub brand_border: Option<String>,
    /// 品牌底上的前景。
    pub on_brand: Option<String>,
    /// 成功。
    pub ok: Option<String>,
    /// 成功浅底。
    pub ok_soft: Option<String>,
    /// 危险。
    pub danger: Option<String>,
    /// 危险浅底。
    pub danger_soft: Option<String>,
    /// 遮罩。
    pub overlay: Option<String>,
    /// 主区域的背景图。不写就是纯色。
    pub background: Option<RawBackground>,
}

/// 主题文件里 `background` 段的原始写法。
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RawBackground {
    /// 图片路径。相对路径以主题文件所在目录为基准。
    pub image: Option<String>,
    /// 与底色的混合比例，0.0–1.0。
    pub opacity: Option<f32>,
    /// `cover` / `contain`。
    pub fit: Option<String>,
    /// `main` / `sidebar`：铺到哪些区域。
    pub scope: Option<String>,
    /// 侧栏的模糊半径（像素），`0` 表示不模糊。
    pub blur: Option<f32>,
}

/// 解析 `#rrggbb` / `#rgb` / `rrggbb`。带 alpha 的八位形式只取前六位。
fn parse_hex(raw: &str) -> Option<u32> {
    let t = raw.trim().trim_start_matches('#');
    match t.len() {
        // #abc → aabbcc：三位简写逐位翻倍，和 CSS 一致
        3 => {
            let mut out = String::with_capacity(6);
            for ch in t.chars() {
                out.push(ch);
                out.push(ch);
            }
            u32::from_str_radix(&out, 16).ok()
        }
        6 => u32::from_str_radix(t, 16).ok(),
        // 透明度丢弃：Palette 存的是不透明色，需要半透明的地方
        // 由调用处自己叠（遮罩就是这么用的）
        8 => u32::from_str_radix(&t[..6], 16).ok(),
        _ => None,
    }
}

/// 把文件里写的那几个字段盖到 `base` 上。
///
/// 写错一个字段不该让整套主题作废：错的那个跳过、记一条问题，其余照常生效。
/// 用户改配色时最常见的状态就是"改了一半、其中一个手滑打错"。
fn overlay_raw(base: &mut Palette, raw: &RawPalette, problems: &mut Vec<String>) {
    macro_rules! apply {
        ($($field:ident),* $(,)?) => {
            $(
                if let Some(v) = raw.$field.as_deref() {
                    match parse_hex(v) {
                        Some(c) => base.$field = c,
                        None => problems.push(format!(
                            "`{}` 的值 `{}` 看不懂（要 #rrggbb 这种），已跳过",
                            stringify!($field), v
                        )),
                    }
                }
            )*
        };
    }
    apply!(
        bg_main,
        bg_sidebar,
        bg_hover,
        bg_tool,
        bg_result,
        bg_input,
        text,
        text_muted,
        text_dim,
        border,
        border_soft,
        brand,
        brand_soft,
        brand_border,
        on_brand,
        ok,
        ok_soft,
        danger,
        danger_soft,
        overlay,
    );
}

/// 一套已经解析好、可以直接用的主题。
#[derive(Debug, Clone)]
pub struct ResolvedTheme {
    /// 主题名。
    pub name: String,
    /// 浅色那套。
    pub light: Palette,
    /// 深色那套。
    pub dark: Palette,
    /// 浅色那套的背景图。
    pub light_bg: Option<BackgroundSpec>,
    /// 深色那套的背景图。
    pub dark_bg: Option<BackgroundSpec>,
    /// 解析过程中跳过的东西（颜色值写错之类）。非空时应该让用户看见。
    pub problems: Vec<String>,
}

impl ResolvedTheme {
    /// 按深浅取对应的那套。
    pub fn palette(&self, dark: bool) -> Palette {
        if dark { self.dark } else { self.light }
    }

    /// 按深浅取对应的背景图。没配就是 `None`（纯色界面）。
    ///
    /// 深浅各配各的：深色主题配一张浅色照片，正文会被压得发灰。
    pub fn background(&self, dark: bool) -> Option<BackgroundSpec> {
        if dark {
            self.dark_bg.clone()
        } else {
            self.light_bg.clone()
        }
    }
}

/// 把一份主题文件解析成可用的主题。
///
/// 不带基准目录的版本：背景图的相对路径原样保留，交给调用方解析。
/// 真正加载主题请用 [`resolve_in`]，它知道文件在哪。
pub fn resolve(file: &ThemeFile) -> ResolvedTheme {
    resolve_in(file, None)
}

/// 同 [`resolve`]，但知道主题文件所在目录，可以用来解析背景图的相对路径。
pub fn resolve_in(file: &ThemeFile, base: Option<&std::path::Path>) -> ResolvedTheme {
    let mut problems = Vec::new();
    let mut light = Palette::light();
    let mut dark = Palette::dark();
    let mut light_bg = None;
    let mut dark_bg = None;
    if let Some(raw) = &file.light {
        overlay_raw(&mut light, raw, &mut problems);
        light_bg = resolve_background(raw.background.as_ref(), base, "light", &mut problems);
    }
    if let Some(raw) = &file.dark {
        overlay_raw(&mut dark, raw, &mut problems);
        dark_bg = resolve_background(raw.background.as_ref(), base, "dark", &mut problems);
    }
    // 深浅标记不跟着文件走：它由"这是 light 段还是 dark 段"决定，
    // 让用户在颜色里写一个 is_dark 只会自相矛盾
    light.is_dark = false;
    dark.is_dark = true;
    ResolvedTheme {
        name: file.name.clone(),
        light,
        dark,
        light_bg,
        dark_bg,
        problems,
    }
}

/// 解析 `background` 段。没写 image 就当没配背景（不是错误）。
fn resolve_background(
    raw: Option<&RawBackground>,
    base: Option<&std::path::Path>,
    label: &str,
    problems: &mut Vec<String>,
) -> Option<BackgroundSpec> {
    let raw = raw?;
    let name = raw
        .image
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;

    let path = std::path::Path::new(name);
    let image = match (path.is_absolute(), base) {
        (true, _) => path.to_path_buf(),
        (false, Some(dir)) => dir.join(path),
        // 没有基准目录时原样留着：调用方（测试、手动构造）自己知道怎么解析
        (false, None) => path.to_path_buf(),
    };

    let opacity = match raw.opacity {
        Some(v) if v.is_finite() => v.clamp(0.0, 1.0),
        Some(v) => {
            problems.push(format!(
                "`{label}.background.opacity` 的值 `{v}` 不是有效数字，已用默认 {DEFAULT_BG_OPACITY}"
            ));
            DEFAULT_BG_OPACITY
        }
        None => DEFAULT_BG_OPACITY,
    };

    let fit = match raw.fit.as_deref() {
        None => BgFit::default(),
        Some(s) => match BgFit::parse(s) {
            Some(f) => f,
            None => {
                problems.push(format!(
                    "`{label}.background.fit` 的值 `{s}` 不认识（只有 cover / contain），已用 cover"
                ));
                BgFit::Cover
            }
        },
    };

    let scope = match raw.scope.as_deref() {
        None => BgScope::default(),
        Some(s) => match BgScope::parse(s) {
            Some(v) => v,
            None => {
                problems.push(format!(
                    "`{label}.background.scope` 的值 `{s}` 不认识（只有 main / sidebar / all / window），已用 main"
                ));
                BgScope::Main
            }
        },
    };

    // 上限 64：再大就等于整块糊成一片色，没有意义，还会让预计算
    // 明显变慢。负数和 NaN 一律当 0（不模糊）。
    let blur = match raw.blur {
        Some(v) if v.is_finite() && v > 0.0 => v.min(64.0),
        _ => 0.0,
    };

    Some(BackgroundSpec {
        image,
        opacity,
        fit,
        scope,
        blur,
    })
}

/// 主题文件放在哪：`~/.zex/themes/`。
pub fn themes_dir() -> std::path::PathBuf {
    crate::config::config_dir().join("themes")
}

/// 读一个目录下的全部主题文件。
///
/// 坏文件跳过并记一条问题，不中断其余主题的加载：一个写错的 JSON 不该
/// 让用户其他几套主题一起消失。
pub fn load_dir(dir: &std::path::Path) -> (Vec<ResolvedTheme>, Vec<String>) {
    let mut themes = Vec::new();
    let mut problems = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        // 目录不存在是正常状态：用户还没建过主题
        Err(_) => return (themes, problems),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                problems.push(format!("{name}: 读不了（{e}）"));
                continue;
            }
        };
        match serde_json::from_str::<ThemeFile>(&text) {
            Ok(file) => {
                let mut resolved = resolve_in(&file, Some(dir));
                // 问题前面挂上文件名，用户才知道该去改哪个
                for p in resolved.problems.drain(..) {
                    problems.push(format!("{name}: {p}"));
                }
                // 背景图写错路径的话，界面上只会"看起来没生效"。加载前
                // 先 stat 一次，让问题在设置页里就看得见，不用去翻日志
                for (label, bg) in [("light", &resolved.light_bg), ("dark", &resolved.dark_bg)] {
                    if let Some(bg) = bg {
                        if !bg.image.exists() {
                            problems.push(format!(
                                "{name}: {label}.background.image 找不到文件（{}）",
                                bg.image.display()
                            ));
                        }
                    }
                }
                themes.push(resolved);
            }
            Err(e) => problems.push(format!("{name}: JSON 解析失败（{e}）")),
        }
    }
    themes.sort_by(|a, b| a.name.cmp(&b.name));
    (themes, problems)
}

// ─── 运行时状态 ───

use crate::config::{ThemeModePref, ThemePrefs};

/// 当前生效的外观设置 + 已加载的用户主题。
#[derive(Default)]
struct State {
    prefs: ThemePrefs,
    themes: Vec<ResolvedTheme>,
    problems: Vec<String>,
}

static STATE: OnceLock<RwLock<State>> = OnceLock::new();

fn state() -> &'static RwLock<State> {
    STATE.get_or_init(|| RwLock::new(State::default()))
}

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    match state().write() {
        Ok(mut guard) => f(&mut guard),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// 启动时初始化：记住偏好，扫一遍主题目录。返回加载过程中发现的问题。
pub fn init(prefs: ThemePrefs) -> Vec<String> {
    with_state(|st| {
        st.prefs = prefs;
        reload_locked(st)
    })
}

/// 重新扫主题目录（热加载和"用户点了刷新"都走这里）。返回问题列表。
pub fn reload() -> Vec<String> {
    with_state(reload_locked)
}

fn reload_locked(st: &mut State) -> Vec<String> {
    let (themes, problems) = load_dir(&themes_dir());
    st.themes = themes;
    st.problems = problems.clone();
    problems
}

/// 主题目录的"指纹"：文件名 + 修改时间 + 大小。
///
/// 热加载每秒都要问一次"变了没"，全量解析太浪费；比对指纹便宜得多，
/// 而且能在用户存盘的瞬间就发现变化。
pub fn signature() -> String {
    let dir = themes_dir();
    let mut parts: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let meta = entry.metadata().ok();
            let mtime = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let len = meta.map(|m| m.len()).unwrap_or(0);
            parts.push(format!(
                "{}:{mtime}:{len}",
                path.file_name().and_then(|n| n.to_str()).unwrap_or("?")
            ));
        }
    }
    parts.sort();
    parts.join("|")
}

/// 当前可选的用户主题名（不含内置那两套）。
pub fn available() -> Vec<String> {
    match state().read() {
        Ok(g) => g.themes.iter().map(|t| t.name.clone()).collect(),
        Err(p) => p
            .into_inner()
            .themes
            .iter()
            .map(|t| t.name.clone())
            .collect(),
    }
}

/// 当前加载过程中出现的问题（颜色写错、JSON 坏掉之类）。
pub fn problems() -> Vec<String> {
    match state().read() {
        Ok(g) => g.problems.clone(),
        Err(p) => p.into_inner().problems.clone(),
    }
}

/// 现在是哪套偏好。
pub fn prefs() -> ThemePrefs {
    match state().read() {
        Ok(g) => g.prefs.clone(),
        Err(p) => p.into_inner().prefs.clone(),
    }
}

/// 换一套偏好（设置页改完调它），返回重新扫描时的问题。
pub fn set_prefs(next: ThemePrefs) -> Vec<String> {
    with_state(|st| {
        st.prefs = next;
        reload_locked(st)
    })
}

/// 算出该用哪套配色，并把它设为当前。
///
/// `system_dark` 是窗口当前的系统外观。用户显式选了固定深浅时它以参数
/// 身份进来但会被忽略 —— 这个判断只在这里做一次，别让调用方各判各的。
pub fn apply(system_dark: bool) -> Palette {
    let chosen = with_state(|st| {
        let dark = match st.prefs.mode() {
            ThemeModePref::Dark => true,
            ThemeModePref::Light => false,
            ThemeModePref::System => system_dark,
        };
        // 选中的主题找不到就退回内置：可能是名字写错了，也可能是那个文件
        // 刚被删掉。都不该让界面没颜色可用
        let theme = st
            .prefs
            .name
            .as_ref()
            .and_then(|n| st.themes.iter().find(|t| &t.name == n));
        let picked = theme.map(|t| t.palette(dark));
        let bg = theme.and_then(|t| t.background(dark));
        (picked.unwrap_or_else(|| Palette::for_dark(dark)), bg)
    });
    set_palette(chosen.0);
    // 内置配色没有背景图，这里一并清掉：换回内置主题时不该留着上一套的图
    set_background(chosen.1.clone());
    // 背景图出问题（路径写错、文件被删）时界面上只会"看起来没生效"，
    // 没有任何提示。留一行日志，至少能查
    match &chosen.1 {
        Some(bg) => tracing::info!(
            "背景图：{}（不透明度 {:.2}，{}，铺到 {}，侧栏模糊 {:.0}px）",
            bg.image.display(),
            bg.opacity,
            bg.fit.as_str(),
            bg.scope.as_str(),
            bg.blur
        ),
        None => tracing::debug!("当前主题没有背景图"),
    }
    chosen.0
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
    fn parse_hex_accepts_the_usual_forms() {
        assert_eq!(parse_hex("#2563eb"), Some(0x2563EB));
        assert_eq!(parse_hex("2563eb"), Some(0x2563EB));
        assert_eq!(parse_hex("  #2563EB  "), Some(0x2563EB));
        // 三位简写逐位翻倍
        assert_eq!(parse_hex("#abc"), Some(0xAABBCC));
        // 八位只取前六位，alpha 丢掉
        assert_eq!(parse_hex("#2563eb80"), Some(0x2563EB));
        assert_eq!(parse_hex("#12345"), None);
        assert_eq!(parse_hex("nope"), None);
        assert_eq!(parse_hex(""), None);
    }

    #[test]
    fn partial_theme_only_overrides_what_it_mentions() {
        let file: ThemeFile =
            serde_json::from_str(r##"{ "name": "半个", "light": { "brand": "#ff0000" } }"##)
                .expect("应该能解析");
        let resolved = resolve(&file);
        assert_eq!(resolved.light.brand, 0xFF0000);
        // 没写的沿用内置
        assert_eq!(resolved.light.bg_main, Palette::light().bg_main);
        assert_eq!(resolved.light.text, Palette::light().text);
        // 没给 dark 段就整套回退内置深色
        assert_eq!(resolved.dark, Palette::dark());
        assert!(resolved.problems.is_empty());
    }

    #[test]
    fn a_typo_in_one_color_does_not_kill_the_theme() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "手滑", "light": { "brand": "blue", "text": "#111111" } }"##,
        )
        .expect("应该能解析");
        let resolved = resolve(&file);
        // 好的那个生效
        assert_eq!(resolved.light.text, 0x111111);
        // 坏的那个跳过，保留默认
        assert_eq!(resolved.light.brand, Palette::light().brand);
        assert_eq!(resolved.problems.len(), 1);
        assert!(resolved.problems[0].contains("brand"));
    }

    /// 字段名写错要报错，不能静默忽略——否则用户改了半天以为生效了，
    /// 其实是改了一个不存在的字段。
    #[test]
    fn unknown_field_is_rejected_loudly() {
        let err = serde_json::from_str::<ThemeFile>(
            r##"{ "name": "拼错", "light": { "brnad": "#ff0000" } }"##,
        );
        assert!(err.is_err(), "拼错的字段名应该直接报错");
    }

    #[test]
    fn palette_picks_the_right_half() {
        let file: ThemeFile = serde_json::from_str(
            r##"{
                "name": "两套",
                "light": { "bg_main": "#ffffff" },
                "dark":  { "bg_main": "#000000" }
            }"##,
        )
        .expect("应该能解析");
        let resolved = resolve(&file);
        assert_eq!(resolved.palette(false).bg_main, 0xFFFFFF);
        assert_eq!(resolved.palette(true).bg_main, 0x000000);
        assert!(!resolved.palette(false).is_dark);
        assert!(resolved.palette(true).is_dark);
    }

    /// 背景图的相对路径要按主题文件所在目录解析 —— 写 `paper.png`
    /// 的用户指的是和主题 json 放在一起的那张。
    #[test]
    fn background_relative_path_is_resolved_against_theme_dir() {
        let file: ThemeFile = serde_json::from_str(
            r##"{
                "name": "带图",
                "light": { "background": { "image": "paper.png" } }
            }"##,
        )
        .expect("应该能解析");
        let base = std::path::Path::new("/home/someone/.zex/themes");
        let resolved = resolve_in(&file, Some(base));
        let bg = resolved.background(false).expect("应该解析出背景");
        assert_eq!(bg.image, base.join("paper.png"));
        // 没写 opacity / fit 时给默认值
        assert!((bg.opacity - DEFAULT_BG_OPACITY).abs() < f32::EPSILON);
        assert_eq!(bg.fit, BgFit::Cover);
        // 只配了 light，dark 不该跟着一起有
        assert!(resolved.background(true).is_none());
    }

    /// 绝对路径原样保留，不往主题目录上拼。
    #[test]
    fn background_absolute_path_is_left_alone() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "绝对", "light": { "background": { "image": "/usr/share/bg.png" } } }"##,
        )
        .expect("应该能解析");
        let resolved = resolve_in(&file, Some(std::path::Path::new("/tmp")));
        let bg = resolved.background(false).expect("应该解析出背景");
        assert_eq!(bg.image, std::path::Path::new("/usr/share/bg.png"));
    }

    /// 深浅可以各配一张：深色主题配浅色照片会把正文压灰。
    #[test]
    fn light_and_dark_can_have_different_backgrounds() {
        let file: ThemeFile = serde_json::from_str(
            r##"{
                "name": "两张",
                "light": { "background": { "image": "day.jpg", "opacity": 0.3 } },
                "dark":  { "background": { "image": "night.jpg", "opacity": 0.7 } }
            }"##,
        )
        .expect("应该能解析");
        let resolved = resolve_in(&file, None);
        assert_eq!(
            resolved.background(false).unwrap().image,
            std::path::PathBuf::from("day.jpg")
        );
        assert_eq!(
            resolved.background(true).unwrap().image,
            std::path::PathBuf::from("night.jpg")
        );
        assert!((resolved.background(false).unwrap().opacity - 0.3).abs() < 1e-6);
        assert!((resolved.background(true).unwrap().opacity - 0.7).abs() < 1e-6);
    }

    /// opacity 越界要夹回来，不是拒绝整个主题：用户手写成 1.5 只是想"更明显"。
    #[test]
    fn background_opacity_is_clamped() {
        for (raw, want) in [("1.5", 1.0), ("-0.2", 0.0), ("0.4", 0.4)] {
            let json = format!(
                r#"{{ "name": "夹取", "light": {{ "background": {{ "image": "a.png", "opacity": {raw} }} }} }}"#
            );
            let file: ThemeFile = serde_json::from_str(&json).expect("应该能解析");
            let bg = resolve_in(&file, None)
                .background(false)
                .expect("应该有背景");
            assert!(
                (bg.opacity - want).abs() < 1e-6,
                "opacity {raw} 应该夹到 {want}，实际 {}",
                bg.opacity
            );
        }
    }

    /// 只写了 `background` 段却没给 image：当作没配背景，不算错误。
    #[test]
    fn background_without_image_is_ignored() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "空段", "light": { "background": { "opacity": 0.4 } } }"##,
        )
        .expect("应该能解析");
        let resolved = resolve_in(&file, None);
        assert!(resolved.background(false).is_none());
        assert!(resolved.problems.is_empty(), "缺 image 不是错误");
    }

    /// fit 写错只影响这一项，主题其余部分照常生效。
    #[test]
    fn unknown_fit_falls_back_and_reports() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "铺法写错", "light": { "background": { "image": "a.png", "fit": "拉伸" } } }"##,
        )
        .expect("应该能解析");
        let resolved = resolve_in(&file, None);
        assert_eq!(resolved.background(false).unwrap().fit, BgFit::Cover);
        assert_eq!(resolved.problems.len(), 1);
        assert!(resolved.problems[0].contains("fit"));
    }

    #[test]
    fn bg_fit_parses_both_names() {
        assert_eq!(BgFit::parse("cover"), Some(BgFit::Cover));
        assert_eq!(BgFit::parse("  CONTAIN "), Some(BgFit::Contain));
        assert_eq!(BgFit::parse("tile"), None, "平铺做不到，不能假装认");
        assert_eq!(BgFit::parse(""), None);
        // 写出去的名字要能再读回来
        for f in [BgFit::Cover, BgFit::Contain] {
            assert_eq!(BgFit::parse(f.as_str()), Some(f));
        }
    }

    /// 不写 scope 就只铺主区域：侧栏保持原色是保守的默认——
    /// 一旦透明的默认值改错，所有老主题的观感都会跟着变。
    #[test]
    fn background_scope_defaults_to_main() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "默认", "light": { "background": { "image": "a.png" } } }"##,
        )
        .expect("应该能解析");
        let bg = resolve_in(&file, None)
            .background(false)
            .expect("应该有背景");
        assert_eq!(bg.scope, BgScope::Main);
        assert!(!bg.scope.covers_sidebar());
    }

    #[test]
    fn background_scope_sidebar_is_recognized() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "铺侧栏", "light": { "background": { "image": "a.png", "scope": "sidebar" } } }"##,
        )
        .expect("应该能解析");
        let bg = resolve_in(&file, None)
            .background(false)
            .expect("应该有背景");
        assert_eq!(bg.scope, BgScope::Sidebar);
        assert!(bg.scope.covers_sidebar());
    }

    /// scope 写错不影响背景本身：图还是要铺的，只是退回只铺主区域。
    #[test]
    fn unknown_scope_falls_back_to_main_and_reports() {
        let file: ThemeFile = serde_json::from_str(
            r##"{ "name": "写错", "light": { "background": { "image": "a.png", "scope": "everything" } } }"##,
        )
        .expect("应该能解析");
        let resolved = resolve_in(&file, None);
        assert_eq!(resolved.background(false).unwrap().scope, BgScope::Main);
        assert_eq!(resolved.problems.len(), 1);
        assert!(resolved.problems[0].contains("scope"));
    }

    /// 四档是递进关系：window 覆盖得最多，main 最少。
    /// 写反了会出现"选了 window 但标题栏还是实色"这种查不出原因的问题。
    #[test]
    fn window_scope_covers_everything() {
        let w = BgScope::Window;
        assert!(w.covers_titlebar(), "window 必须覆盖标题栏");
        assert!(w.covers_sidebar());
        assert!(w.covers_panel());

        // 其余三档都不碰标题栏
        for s in [BgScope::Main, BgScope::Sidebar, BgScope::All] {
            assert!(!s.covers_titlebar(), "{s:?} 不该铺到标题栏");
        }
    }

    #[test]
    fn bg_scope_round_trips() {
        for s in [BgScope::Main, BgScope::Sidebar, BgScope::All] {
            assert_eq!(BgScope::parse(s.as_str()), Some(s));
        }
        assert_eq!(BgScope::parse("  ALL "), Some(BgScope::All));
        assert_eq!(BgScope::parse("full"), None, "没实现的范围不能假装认");
    }

    /// 覆盖范围是三层关系：`all` 含侧栏和面板，`sidebar` 只含侧栏。
    /// 写反了会出现"选了 all 但面板还是实色"这种查不出原因的怪事。
    #[test]
    fn scope_coverage_rules() {
        assert!(!BgScope::Main.covers_sidebar());
        assert!(!BgScope::Main.covers_panel());

        assert!(BgScope::Sidebar.covers_sidebar());
        assert!(
            !BgScope::Sidebar.covers_panel(),
            "侧栏档不该顺带把面板也透了"
        );

        assert!(BgScope::All.covers_sidebar());
        assert!(BgScope::All.covers_panel());
    }

    /// 没配背景时界面是纯色，`background()` 给 `None` 而不是某种空结构。
    #[test]
    fn no_background_configured_means_none() {
        let file: ThemeFile = serde_json::from_str(r##"{ "name": "纯色" }"##).expect("应该能解析");
        let resolved = resolve_in(&file, None);
        assert!(resolved.background(false).is_none());
        assert!(resolved.background(true).is_none());
    }

    /// 背景图路径写错时要在设置页里看得见 —— 否则用户只会觉得
    /// "我明明配了，怎么没反应"。
    #[test]
    fn missing_background_file_is_reported() {
        let dir = std::env::temp_dir().join(format!("zex-bg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(
            dir.join("t.json"),
            r##"{ "name": "缺图", "light": { "background": { "image": "nope.png" } } }"##,
        )
        .expect("写文件");

        let (themes, problems) = load_dir(&dir);
        assert_eq!(themes.len(), 1, "主题本身还是要加载的");
        assert!(
            problems.iter().any(|p| p.contains("nope.png")),
            "缺文件要报出来，实际：{problems:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 文件存在时不该误报。
    #[test]
    fn existing_background_file_is_not_reported() {
        let dir = std::env::temp_dir().join(format!("zex-bg-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(dir.join("here.png"), b"fake").expect("写文件");
        std::fs::write(
            dir.join("t.json"),
            r##"{ "name": "有图", "light": { "background": { "image": "here.png" } } }"##,
        )
        .expect("写文件");

        let (themes, problems) = load_dir(&dir);
        assert_eq!(themes.len(), 1);
        assert!(problems.is_empty(), "文件在，不该报警：{problems:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_is_not_an_error() {
        let (themes, problems) = load_dir(std::path::Path::new("/nonexistent/zex/themes"));
        assert!(themes.is_empty());
        assert!(problems.is_empty(), "目录不存在是正常状态，不该报警");
    }

    #[test]
    fn loads_theme_files_and_reports_broken_ones() {
        let dir = std::env::temp_dir().join(format!("zex-theme-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        std::fs::write(
            dir.join("good.json"),
            r##"{ "name": "好主题", "light": { "brand": "#112233" } }"##,
        )
        .expect("写文件");
        std::fs::write(dir.join("bad.json"), "{ 这不是 json").expect("写文件");
        // 非 json 文件应该被直接忽略，不算问题
        std::fs::write(dir.join("note.txt"), "随手记的东西").expect("写文件");

        let (themes, problems) = load_dir(&dir);
        assert_eq!(themes.len(), 1, "只有 good.json 是一个主题");
        assert_eq!(themes[0].name, "好主题");
        assert_eq!(themes[0].light.brand, 0x112233);
        assert_eq!(problems.len(), 1, "坏文件要报出来，而且只报那一个");
        assert!(problems[0].contains("bad.json"));

        let _ = std::fs::remove_dir_all(&dir);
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
