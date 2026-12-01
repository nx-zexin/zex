//! 首次运行向导。
//!
//! # 为什么需要它
//!
//! 过去没有 `config.json` 时，`main` 打印一行错误就 `exit(1)`。在终端里这没问题，
//! 但 GUI 进程在 Windows 上根本没有控制台（`windows_subsystem = "windows"`），
//! 那行字谁也看不到 —— 用户双击图标之后，窗口闪都不闪。macOS 双击 `.app`、
//! Linux 从启动器打开时是同一个结果。
//!
//! 所以"还没有配置"不该是致命错误，而是一个正常的初始状态。
//!
//! # 四步，可以少走
//!
//! 1. 选服务商 —— 必须
//! 2. 填密钥（本地模型跳过）
//! 3. 选外观 —— 有默认值，可直接下一步
//! 4. 接聊天工具 —— 默认关闭，可直接下一步
//!
//! 后两步不是配角。用户装完一个助理，最先感知到的两件事是"界面顺不顺眼"
//! 和"能不能在手机上找到它"。把它们塞进设置页，等于指望用户主动去翻；
//! 放在这里，顺手做掉或顺手跳过，都比事后找要容易。
//!
//! 每一步都给一句"这一步在干什么、不填会怎样"，因为向导本身就是说明书。

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, IntoElement, MouseButton, MouseDownEvent, Render,
    Styled, Window, WindowOptions, div, px, rgb,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::*;

use crate::config::{
    self, FileConfig, PresetGroup, ProviderPreset, ResolvedConfig, SetupReason, ThemePrefs, load,
    merge_preset, presets, save_api_key, save_file_config,
};
use crate::theme::palette;

/// 配置就绪后的回调：构造内核、打开主窗口。
///
/// 用具名类型而不是到处写 `Box<dyn FnOnce(...)>`：它在三处出现，
/// 而且签名一改就得同步改三处。
type OnReady = Box<dyn FnOnce(ResolvedConfig, &mut App)>;

/// 打开向导窗口。
///
/// `on_ready` 在用户保存成功、配置可读之后调用。
pub fn open_window(reason: SetupReason, cx: &mut App, on_ready: OnReady) {
    let options = WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
            gpui::point(px(120.0), px(80.0)),
            gpui::size(px(820.0), px(680.0)),
        ))),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("设置 Zex".into()),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(14.0), px(12.0))),
        }),
        window_decorations: Some(gpui::WindowDecorations::Client),
        // 同主窗口：不透明底会让半透明面板看着发黑
        window_background: gpui::WindowBackgroundAppearance::Transparent,
        ..Default::default()
    };

    let mut reason = Some(reason);
    let mut on_ready = Some(on_ready);
    if let Err(e) = gpui_kit::open_window(options, cx, move |window, cx| {
        // 两者都只可能被取走一次（窗口回调是 FnOnce）。万一是空着进来的，
        // 说明回调被调了第二次 —— 那时给个空向导也比 panic 好
        let reason = reason.take().unwrap_or(SetupReason::NoConfig);
        let on_ready: OnReady = on_ready.take().unwrap_or_else(|| Box::new(|_, _| {}));
        cx.new(|cx| SetupView::new(reason, on_ready, window, cx))
    }) {
        tracing::error!(target: "zex::setup", "无法打开配置向导窗口: {e}");
    }
}

/// 向导的四个步骤。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// 选服务商。
    Provider,
    /// 填密钥（自定义时还有地址与模型）。
    Credentials,
    /// 选外观。
    Theme,
    /// 接聊天工具。
    Im,
}

impl Step {
    /// 步骤序号（从 1 开始），用于"第 n / 4 步"。
    fn ordinal(self) -> usize {
        match self {
            Self::Provider => 1,
            Self::Credentials => 2,
            Self::Theme => 3,
            Self::Im => 4,
        }
    }

    /// 标题。
    fn title(self) -> &'static str {
        match self {
            Self::Provider => "选择模型服务",
            Self::Credentials => "填写访问凭证",
            Self::Theme => "选择外观",
            Self::Im => "连接聊天工具",
        }
    }

    /// 一句话说明：这一步在做什么。
    fn subtitle(self) -> &'static str {
        match self {
            Self::Provider => "Zex 通过它来思考和调用工具。选一家，稍后可随时在设置里改。",
            Self::Credentials => "密钥只保存在本机的 ~/.zex/.env，不会进入对话内容。",
            Self::Theme => "界面明暗。跟随系统会在系统切换时自动变化。",
            Self::Im => "在手机上通过飞书与同一个 Zex 对话。不需要可以跳过。",
        }
    }

    /// 下一步。
    fn next(self) -> Option<Self> {
        match self {
            Self::Provider => Some(Self::Credentials),
            Self::Credentials => Some(Self::Theme),
            Self::Theme => Some(Self::Im),
            Self::Im => None,
        }
    }

    /// 上一步。
    fn prev(self) -> Option<Self> {
        match self {
            Self::Provider => None,
            Self::Credentials => Some(Self::Provider),
            Self::Theme => Some(Self::Credentials),
            Self::Im => Some(Self::Theme),
        }
    }
}

/// 外观选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeChoice {
    /// 跟随系统。
    System,
    /// 浅色。
    Light,
    /// 深色。
    Dark,
}

impl ThemeChoice {
    fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    fn value(self) -> Option<String> {
        match self {
            Self::System => None,
            Self::Light => Some("light".to_string()),
            Self::Dark => Some("dark".to_string()),
        }
    }
}

/// 向导视图。
struct SetupView {
    reason: SetupReason,
    step: Step,
    /// 当前选中的预置档案下标。
    selected: usize,
    key_input: Entity<InputState>,
    /// 自定义服务商的接口地址。
    base_input: Entity<InputState>,
    /// 自定义服务商的模型名。
    model_input: Entity<InputState>,
    theme: ThemeChoice,
    /// 是否配置飞书。
    im_enabled: bool,
    im_app_id: Entity<InputState>,
    im_app_secret: Entity<InputState>,
    error: Option<String>,
    /// 保存成功后要做的事。取出后为 `None`，避免重复触发。
    on_ready: Option<OnReady>,
}

impl SetupView {
    fn new(
        reason: SetupReason,
        on_ready: OnReady,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            reason,
            step: Step::Provider,
            selected: 0,
            key_input: cx.new(|cx| InputState::new(window, cx).placeholder("粘贴 API Key")),
            base_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("https://api.example.com/v1")),
            model_input: cx
                .new(|cx| InputState::new(window, cx).placeholder("模型名，如 glm-4-plus")),
            theme: ThemeChoice::System,
            im_enabled: false,
            im_app_id: cx.new(|cx| InputState::new(window, cx).placeholder("cli_ 开头")),
            im_app_secret: cx.new(|cx| InputState::new(window, cx).placeholder("App Secret")),
            error: None,
            on_ready: Some(on_ready),
        }
    }

    fn current(&self) -> &'static ProviderPreset {
        let all = presets();
        &all[self.selected.min(all.len() - 1)]
    }

    /// 这一步能不能往下走。
    fn can_advance(&self, cx: &Context<Self>) -> bool {
        match self.step {
            Step::Provider => true,
            Step::Credentials => {
                let p = self.current();
                if p.custom {
                    !self.base_input.read(cx).value().trim().is_empty()
                        && !self.model_input.read(cx).value().trim().is_empty()
                } else if p.api_key_env.is_some() {
                    !self.key_input.read(cx).value().trim().is_empty()
                } else {
                    true
                }
            }
            Step::Theme | Step::Im => true,
        }
    }

    /// 保存并交给主界面。
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preset = self.current();

        // ① 密钥：先写文件，失败就不往下走
        if let Some(var) = preset.api_key_env {
            let key = self.key_input.read(cx).value().trim().to_string();
            if !preset.custom && key.is_empty() {
                self.error = Some(format!("请填写 {} 的 API Key", preset.label));
                cx.notify();
                return;
            }
            if !key.is_empty() {
                if let Err(e) = save_api_key(var, &key) {
                    self.error = Some(format!("保存密钥失败：{e}"));
                    cx.notify();
                    return;
                }
            }
        }

        // ② 汇总成配置
        let answers = Answers {
            preset,
            base_url: self.base_input.read(cx).value().trim().to_string(),
            model: self.model_input.read(cx).value().trim().to_string(),
            theme: self.theme,
            im: if self.im_enabled {
                Some((
                    self.im_app_id.read(cx).value().trim().to_string(),
                    self.im_app_secret.read(cx).value().trim().to_string(),
                ))
            } else {
                None
            },
        };
        let file = match assemble(config::read_file_config(), &answers) {
            Ok(f) => f,
            Err(e) => {
                self.error = Some(e);
                cx.notify();
                return;
            }
        };

        if let Err(e) = save_file_config(&file) {
            self.error = Some(format!("保存配置失败：{e}"));
            cx.notify();
            return;
        }

        // ③ 从磁盘重新加载，而不是直接用手里的结构：走一遍真实路径，
        // 免得向导"觉得配好了"而启动时才发现读不出来
        let loaded = match load() {
            Ok(c) => c,
            Err(e) => {
                self.error = Some(format!("配置已写入，但加载失败：{e}"));
                cx.notify();
                return;
            }
        };

        if let Some(done) = self.on_ready.take() {
            done(loaded, cx);
        }
        // 主窗口已经开出来，这个窗口可以退场了。
        // 放在最后一句：`remove_window` 之后 `self` 就不再有效。
        window.remove_window();
    }
}

/// 用户在向导里给出的全部答案。
///
/// 抽成结构体是为了让 [`assemble`] 成为纯函数：配置怎么拼是这里最容易
/// 出错、也最值得测的部分（主题、IM、自定义地址、合并旧配置四件事交织），
/// 而它不该依赖任何一个 `Entity`。
pub(crate) struct Answers<'a> {
    /// 选中的预置档案。
    pub preset: &'a ProviderPreset,
    /// 用户填的接口地址（自定义与本地模型用）。
    pub base_url: String,
    /// 用户填的模型名（自定义用）。
    pub model: String,
    /// 外观选择。
    pub theme: ThemeChoice,
    /// 飞书凭据；`None` 表示跳过。
    pub im: Option<(String, String)>,
}

/// 把答案拼成一份完整配置。
///
/// 三条规则：
/// 1. 在既有配置上合并，不整份覆盖；
/// 2. 自定义服务商的地址与模型来自用户输入；
/// 3. 聊天工具只在用户明确启用、且两个字段都非空时才写入。
pub(crate) fn assemble(
    existing: Option<FileConfig>,
    a: &Answers<'_>,
) -> Result<FileConfig, String> {
    let existing = existing.unwrap_or_default();
    let preserved_theme_name = existing.theme.name.clone();
    let mut file = merge_preset(existing, a.preset);

    if a.preset.custom {
        if a.base_url.is_empty() {
            return Err("请填写接口地址".into());
        }
        if a.model.is_empty() {
            return Err("请填写模型名".into());
        }
        if let Some(entry) = file.providers.get_mut(a.preset.name) {
            entry.base_url = a.base_url.clone();
            entry.models = vec![a.model.clone()];
        }
        file.default_model = Some(format!("{}/{}", a.preset.name, a.model));
    } else if a.preset.group == PresetGroup::Local && !a.base_url.is_empty() {
        // 本地服务的端口因机器而异，允许覆盖
        if let Some(entry) = file.providers.get_mut(a.preset.name) {
            entry.base_url = a.base_url.clone();
        }
    }

    file.theme = ThemePrefs {
        mode: a.theme.value(),
        name: preserved_theme_name,
    };

    if let Some((app_id, app_secret)) = &a.im {
        if app_id.is_empty() || app_secret.is_empty() {
            return Err("飞书需要 App ID 与 App Secret，或关掉这一项跳过".into());
        }
        file.im_channels.insert(
            "feishu".to_string(),
            zex_im::ChannelConfig::Feishu(zex_im::feishu::FeishuConfig {
                app_id: app_id.clone(),
                app_secret: app_secret.clone(),
                allowed_users: Vec::new(),
                domain: None,
                require_mention_in_group: true,
                bindings: Default::default(),
            }),
        );
    }

    Ok(file)
}

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let step = self.step;

        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg_main))
            .text_color(rgb(p.text));

        // ── 头部 ──
        root = root.child(
            div()
                .px_8()
                .pt_7()
                .pb_3()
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
                                .text_xl()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(step.title()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_dim))
                                .child(format!("第 {} / 4 步", step.ordinal())),
                        ),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(p.text_muted))
                        .child(step.subtitle()),
                )
                // 首步才强调"为什么进了向导"
                .when(step == Step::Provider, |d| {
                    d.child(
                        div()
                            .mt_2()
                            .px_3()
                            .py_2()
                            .rounded(px(6.0))
                            .bg(rgb(p.bg_tool))
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child(self.reason.summary()),
                    )
                }),
        );

        // ── 进度条 ──
        let mut bar = div().px_8().pb_3().flex().gap_1();
        for i in 1..=4 {
            let done = i <= step.ordinal();
            bar = bar.child(div().flex_1().h(px(3.0)).rounded(px(2.0)).bg(rgb(if done {
                p.brand
            } else {
                p.border
            })));
        }
        root = root.child(bar);

        // ── 主体 ──
        let body: AnyElement = match step {
            Step::Provider => self.render_provider(cx),
            Step::Credentials => self.render_credentials(cx),
            Step::Theme => self.render_theme(cx),
            Step::Im => self.render_im(cx),
        };
        root = root.child(
            div()
                .id("setup-body")
                .flex_1()
                .min_h_0()
                .px_8()
                .overflow_y_scroll()
                .child(body),
        );

        // ── 底部 ──
        let mut footer = div()
            .px_8()
            .py_4()
            .flex()
            .items_center()
            .gap_3()
            .border_t_1()
            .border_color(rgb(p.border_soft));

        if let Some(err) = &self.error {
            footer = footer.child(
                div()
                    .flex_1()
                    .text_sm()
                    .text_color(rgb(p.danger))
                    .child(err.clone()),
            );
        } else {
            footer = footer.child(div().flex_1());
        }

        // 上一步
        if let Some(prev) = step.prev() {
            footer = footer.child(Button::new("setup-prev").ghost().label("上一步").on_click(
                cx.listener(move |this, _: &ClickEvent, _w, cx| {
                    this.step = prev;
                    this.error = None;
                    cx.notify();
                }),
            ));
        }

        // 跳过（主题与 IM 有默认值，跳过等于"先用默认的"）
        if matches!(step, Step::Theme | Step::Im) {
            footer = footer.child(
                Button::new("setup-skip")
                    .ghost()
                    .label("跳过这一步")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        match this.step.next() {
                            Some(next) => {
                                this.step = next;
                                this.error = None;
                                cx.notify();
                            }
                            // 最后一步的"跳过"就是保存
                            None => this.finish(window, cx),
                        }
                    })),
            );
        }

        // 下一步 / 保存
        let ready = self.can_advance(cx);
        let is_last = step.next().is_none();
        let mut advance = Button::new("setup-next");
        if ready {
            advance = advance.primary();
        }
        advance = advance.label(if is_last {
            "保存并开始"
        } else {
            "下一步"
        });
        if ready {
            advance = advance.on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                match this.step.next() {
                    Some(next) => {
                        this.step = next;
                        this.error = None;
                        cx.notify();
                    }
                    None => this.finish(window, cx),
                }
            }));
        }
        footer = footer.child(advance);

        root.child(footer)
    }
}

impl SetupView {
    /// 第一步：服务商卡片，按分组排列。
    fn render_provider(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let all = presets();
        let mut list = div().flex().flex_col().gap_1p5().pb_2();

        let mut last_group: Option<PresetGroup> = None;
        for (i, preset) in all.iter().enumerate() {
            if last_group != Some(preset.group) {
                if last_group.is_some() {
                    list = list.child(div().h(px(8.0)));
                }
                list = list.child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_dim))
                        .child(preset.group.title()),
                );
                last_group = Some(preset.group);
            }

            let picked = i == self.selected;
            let mut card = div()
                .w_full()
                .px_4()
                .py_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(if picked { p.brand } else { p.border }))
                .bg(rgb(if picked { p.brand_soft } else { p.bg_tool }))
                .flex()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .hover(|d| d.bg(rgb(p.bg_hover)))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(if picked { p.brand } else { p.text_dim }))
                        .child(if picked { "●" } else { "○" }),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(preset.label),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_muted))
                                .child(preset.note),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(p.text_dim))
                        .child(preset.models.first().copied().unwrap_or("")),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, window, cx| {
                        this.selected = i;
                        this.error = None;
                        // 换服务商时清掉上一家的输入，免得把 A 的密钥配给 B
                        this.key_input
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        this.base_input
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        this.model_input
                            .update(cx, |st, cx| st.set_value("", window, cx));
                        cx.notify();
                    }),
                );
            if picked {
                card = card.shadow_sm();
            }
            list = list.child(card);
        }
        list.into_any_element()
    }

    /// 第二步：密钥（自定义时还要地址与模型）。
    fn render_credentials(&self, _cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let preset = self.current();
        let mut col = div().flex().flex_col().gap_4().pb_2();

        if preset.custom || preset.group == PresetGroup::Local {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child("接口地址（OpenAI 兼容，通常以 /v1 结尾）"),
                    )
                    .child(Input::new(&self.base_input)),
            );
        }

        if preset.custom {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child("模型名"),
                    )
                    .child(Input::new(&self.model_input)),
            );
        }

        if let Some(var) = preset.api_key_env {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child(format!("API Key（写入 ~/.zex/.env 的 {var}）")),
                    )
                    .child(Input::new(&self.key_input)),
            );
        }

        if preset.group == PresetGroup::Local {
            col = col.child(note(
                "本地模型不需要密钥。地址留空则用 127.0.0.1:11434（Ollama 默认端口）。",
            ));
        }

        if !preset.custom {
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child("默认模型"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .child(preset.models.first().copied().unwrap_or("")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_dim))
                            .child("保存后可在「设置 → 模型」里更换，也可以直接编辑 config.json"),
                    ),
            );
        }

        col.into_any_element()
    }

    /// 第三步：外观。
    fn render_theme(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let mut list = div().flex().flex_col().gap_2().pb_2();
        for choice in [ThemeChoice::System, ThemeChoice::Light, ThemeChoice::Dark] {
            let picked = self.theme == choice;
            let mut card = div()
                .w_full()
                .px_4()
                .py_3()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(if picked { p.brand } else { p.border }))
                .bg(rgb(if picked { p.brand_soft } else { p.bg_tool }))
                .flex()
                .items_center()
                .gap_3()
                .cursor_pointer()
                .hover(|d| d.bg(rgb(p.bg_hover)))
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(if picked { p.brand } else { p.text_dim }))
                        .child(if picked { "●" } else { "○" }),
                )
                .child(div().text_sm().child(choice.label()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.theme = choice;
                        cx.notify();
                    }),
                );
            if picked {
                card = card.shadow_sm();
            }
            list = list.child(card);
        }
        list.into_any_element()
    }

    /// 第四步：聊天工具。
    fn render_im(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let mut col = div().flex().flex_col().gap_3().pb_2();

        // 开关
        let mut toggle = div()
            .w_full()
            .px_4()
            .py_3()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(if self.im_enabled { p.brand } else { p.border }))
            .bg(rgb(if self.im_enabled {
                p.brand_soft
            } else {
                p.bg_tool
            }))
            .flex()
            .items_center()
            .gap_3()
            .cursor_pointer()
            .hover(|d| d.bg(rgb(p.bg_hover)))
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(if self.im_enabled { p.brand } else { p.text_dim }))
                    .child(if self.im_enabled { "☑" } else { "☐" }),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(div().text_sm().child("连接飞书"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child("在飞书开放平台创建自建应用，取得 App ID 与 App Secret"),
                    ),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                    this.im_enabled = !this.im_enabled;
                    this.error = None;
                    cx.notify();
                }),
            );
        if self.im_enabled {
            toggle = toggle.shadow_sm();
        }
        col = col.child(toggle);

        if self.im_enabled {
            col = col
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_muted))
                                .child("App ID"),
                        )
                        .child(Input::new(&self.im_app_id)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_muted))
                                .child("App Secret"),
                        )
                        .child(Input::new(&self.im_app_secret)),
                )
                .child(note(
                    "密钥保存在本机配置中。应用需要在飞书后台开启「事件订阅」并选择长连接模式。",
                ))
                .child(note(
                    "出于安全考虑，默认不允许任何人通过飞书操作这台电脑。首次给机器人发消息后，\
                     可在「设置 → 聊天工具」里看到你的 open_id 并加入允许列表。",
                ));
        }

        col.into_any_element()
    }
}

/// 一段灰色说明文字。
fn note(text: &str) -> AnyElement {
    let p = palette();
    div()
        .px_3()
        .py_2()
        .rounded(px(6.0))
        .bg(rgb(p.bg_tool))
        .text_xs()
        .text_color(rgb(p.text_muted))
        .child(text.to_string())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    // 精确导入而不是 `use super::*`：后者会把 gpui 的一堆 trait 带进来，
    // 与 `#[test]` 的宏展开撞车（recursion limit）
    use super::{Answers, ThemeChoice, assemble};
    use crate::config::{FileConfig, ProviderPreset, presets};

    fn preset(name: &str) -> &'static ProviderPreset {
        presets()
            .iter()
            .find(|p| p.name == name)
            .unwrap_or_else(|| panic!("没有预置 {name}"))
    }

    fn answers(p: &'static ProviderPreset) -> Answers<'static> {
        Answers {
            preset: p,
            base_url: String::new(),
            model: String::new(),
            theme: ThemeChoice::System,
            im: None,
        }
    }

    #[test]
    fn assemble_writes_theme() {
        let mut a = answers(preset("deepseek"));
        a.theme = ThemeChoice::Dark;
        let file = assemble(None, &a).unwrap();
        assert_eq!(file.theme.mode.as_deref(), Some("dark"));
    }

    #[test]
    fn assemble_keeps_existing_theme_name() {
        // 用户之前选过一套自定义主题，向导不该把它的名字抹掉
        let mut existing = FileConfig::default();
        existing.theme.name = Some("solarized".into());
        let a = answers(preset("deepseek"));
        let file = assemble(Some(existing), &a).unwrap();
        assert_eq!(file.theme.name.as_deref(), Some("solarized"));
        // 但明暗听这次的
        assert!(file.theme.mode.is_none(), "选「跟随系统」应写 None");
    }

    #[test]
    fn assemble_skips_im_when_not_enabled() {
        let a = answers(preset("deepseek"));
        let file = assemble(None, &a).unwrap();
        assert!(file.im_channels.is_empty(), "没启用就不该写进去");
    }

    #[test]
    fn assemble_writes_feishu_when_enabled() {
        let mut a = answers(preset("deepseek"));
        a.im = Some(("cli_abc".into(), "secret".into()));
        let file = assemble(None, &a).unwrap();
        match file.im_channels.get("feishu") {
            Some(zex_im::ChannelConfig::Feishu(cfg)) => {
                assert_eq!(cfg.app_id, "cli_abc");
                assert_eq!(cfg.app_secret, "secret");
                // 默认不信任任何人：允许列表是空的
                assert!(cfg.allowed_users.is_empty());
                // 群里默认要 @ 才回应，免得机器人插嘴
                assert!(cfg.require_mention_in_group);
            }
            other => panic!("没写成飞书配置: {other:?}"),
        }
    }

    #[test]
    fn assemble_rejects_half_filled_im() {
        let mut a = answers(preset("deepseek"));
        a.im = Some(("cli_abc".into(), String::new()));
        let err = assemble(None, &a).unwrap_err();
        assert!(err.contains("App Secret"), "错误信息要说清缺什么: {err}");
    }

    #[test]
    fn assemble_custom_uses_user_input() {
        let p = preset("custom");
        let mut a = answers(p);
        a.base_url = "https://api.example.com/v1".into();
        a.model = "my-model".into();
        let file = assemble(None, &a).unwrap();
        let entry = &file.providers["custom"];
        assert_eq!(entry.base_url, "https://api.example.com/v1");
        assert_eq!(entry.models, vec!["my-model".to_string()]);
        assert_eq!(file.default_model.as_deref(), Some("custom/my-model"));
    }

    #[test]
    fn assemble_custom_requires_address_and_model() {
        let p = preset("custom");
        let a = answers(p);
        assert!(assemble(None, &a).is_err(), "空地址应被拒");

        let mut a2 = answers(p);
        a2.base_url = "https://x/v1".into();
        assert!(assemble(None, &a2).is_err(), "空模型名应被拒");
    }

    #[test]
    fn assemble_local_can_override_port() {
        // 不同机器上 Ollama 未必在 11434
        let p = preset("local");
        let mut a = answers(p);
        a.base_url = "http://127.0.0.1:8080".into();
        let file = assemble(None, &a).unwrap();
        assert_eq!(file.providers["local"].base_url, "http://127.0.0.1:8080");
    }

    #[test]
    fn assemble_preserves_unrelated_settings() {
        // 老用户缺 default_model 走到向导：MCP、应用授权这些不能丢
        let mut existing = FileConfig {
            apps_collapsed: true,
            ..FileConfig::default()
        };
        existing
            .network_grants
            .insert("some-app".into(), vec!["api.example.com".into()]);
        let a = answers(preset("deepseek"));
        let file = assemble(Some(existing), &a).unwrap();
        assert!(file.apps_collapsed, "侧栏折叠状态被冲掉了");
        assert_eq!(file.network_grants["some-app"], vec!["api.example.com"]);
    }
}
