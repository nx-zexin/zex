//! 首次运行向导。
//!
//! # 为什么需要它
//!
//! 过去没有 `config.json` 时，`main` 打印一行错误就 `exit(1)`。在终端里这没问题，
//! 但 GUI 进程在 Windows 上根本没有控制台（`windows_subsystem = "windows"`），
//! 那行字谁也看不到 —— 用户双击图标之后，窗口闪都不闪。macOS 双击 `.app`、
//! Linux 从启动器打开时是同一个结果。
//!
//! 所以"还没有配置"不该是致命错误，而是一个正常的初始状态：进向导，
//! 选一份预置档案，填密钥，保存完直接进主界面。
//!
//! # 两步而不是五步
//!
//! 用户此刻要决定的事只有两件：用哪家服务、密钥是什么。其余字段
//! （协议类型、接口地址、变量名）由预置档案填好，用户不该被要求知道这些。
//! 多出来的步骤只增加放弃的概率。

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, IntoElement, MouseButton, MouseDownEvent, Render,
    Styled, Window, WindowOptions, div, px, rgb,
};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::*;

use crate::config::{
    ProviderPreset, ResolvedConfig, SetupReason, load, presets, save_api_key, save_file_config,
};
use crate::theme::palette;

/// 配置就绪后的回调：构造内核、打开主窗口。
///
/// 用具名类型而不是到处写 `Box<dyn FnOnce(...)>`：它在三处出现，
/// 而且签名一改就得同步改三处。
type OnReady = Box<dyn FnOnce(ResolvedConfig, &mut App)>;

/// 打开向导窗口。
///
/// `on_ready` 在用户保存成功、配置可读之后调用，参数是一份**已经重新加载过**
/// 的配置。调用方应当在里面构造内核并打开主窗口。
pub fn open_window(reason: SetupReason, cx: &mut App, on_ready: OnReady) {
    let options = WindowOptions {
        window_bounds: Some(gpui::WindowBounds::Windowed(gpui::Bounds::new(
            gpui::point(px(120.0), px(90.0)),
            gpui::size(px(760.0), px(600.0)),
        ))),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("设置 Zex".into()),
            appears_transparent: true,
            traffic_light_position: Some(gpui::point(px(14.0), px(12.0))),
        }),
        window_decorations: Some(gpui::WindowDecorations::Client),
        ..Default::default()
    };

    // 两个值只能被 move 进闭包一次，用 Option 兜住：gpui 的窗口回调
    // 签名是 FnOnce，正常只会调用一次，但写起来必须显式表达这一点。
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

/// 向导当前停在哪一步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// 选服务商。
    Pick,
    /// 填密钥。
    Key,
}

/// 向导视图。
struct SetupView {
    reason: SetupReason,
    step: Step,
    /// 当前选中的预置档案下标。
    selected: usize,
    key_input: Entity<InputState>,
    /// 保存失败的原因，显示在底部。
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
        let key_input = cx.new(|cx| InputState::new(window, cx).placeholder("sk-…"));
        Self {
            reason,
            step: Step::Pick,
            selected: 0,
            key_input,
            error: None,
            on_ready: Some(on_ready),
        }
    }

    fn current(&self) -> &'static ProviderPreset {
        &presets()[self.selected.min(presets().len() - 1)]
    }

    /// 保存并把控制权交给主界面。
    fn finish(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preset = self.current();
        if let Some(var) = preset.api_key_env {
            let key = self.key_input.read(cx).value().trim().to_string();
            if key.is_empty() {
                self.error = Some(format!("请填写 {} 的 API Key", preset.label));
                cx.notify();
                return;
            }
            if let Err(e) = save_api_key(var, &key) {
                self.error = Some(format!("保存密钥失败：{e}"));
                cx.notify();
                return;
            }
        }

        // 合并而不是覆盖：用户可能已经配了好几组 provider，
        // 只是缺 default_model（那样的配置能解析，会被走到这里）。
        // 整份覆盖等于把人家攒的设置删了。
        // 解析不出来的情况（文件损坏）已经被 `startup_state` 备份走了，
        // 这里读到的就是空的，合并等同于新建。
        let existing = crate::config::read_file_config().unwrap_or_default();
        let file = crate::config::merge_preset(existing, preset);

        if let Err(e) = save_file_config(&file) {
            self.error = Some(format!("保存配置失败：{e}"));
            cx.notify();
            return;
        }

        // 从磁盘重新加载，而不是直接用手里的 `cfg`：走一遍真实路径，
        // 免得向导"觉得配好了"而启动时才发现读不出来。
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

impl Render for SetupView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = palette();
        let preset = self.current();
        let needs_key = preset.api_key_env.is_some();

        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg_main))
            .text_color(rgb(p.text));

        // ── 头部：品牌 + 进度 ──
        let mut header = div()
            .px_8()
            .pt_8()
            .pb_4()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .text_xl()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(match self.step {
                        Step::Pick => "欢迎使用 Zex",
                        Step::Key => "填写密钥",
                    }),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(p.text_muted))
                    .child(match self.step {
                        Step::Pick => self.reason.summary(),
                        Step::Key => format!("{} · {}", preset.label, preset.note),
                    }),
            );
        if !self.reason.summary().is_empty() && self.step == Step::Pick {
            // 损坏配置的备份路径等细节放在折叠位置，避免首屏吓到人
            if let SetupReason::BrokenConfig { detail, .. } = &self.reason {
                header = header.child(
                    div()
                        .mt_2()
                        .text_xs()
                        .text_color(rgb(p.text_dim))
                        .child(format!("原始错误：{detail}")),
                );
            }
        }
        root = root.child(header);

        // ── 主体 ──
        let body = match self.step {
            Step::Pick => self.render_pick(cx),
            Step::Key => self.render_key(cx),
        };
        root = root.child(div().flex_1().px_8().child(body));

        // ── 底部：错误 + 操作 ──
        let mut footer = div()
            .px_8()
            .py_5()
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

        footer = match self.step {
            Step::Pick => footer.child(
                Button::new("setup-next")
                    .primary()
                    .label(if needs_key { "下一步" } else { "完成" })
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        if this.current().api_key_env.is_some() {
                            this.step = Step::Key;
                            cx.notify();
                        } else {
                            this.finish(window, cx);
                        }
                    })),
            ),
            Step::Key => footer
                .child(
                    Button::new("setup-back")
                        .ghost()
                        .label("上一步")
                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.step = Step::Pick;
                            this.error = None;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("setup-apply")
                        .primary()
                        .label("保存并开始")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.finish(window, cx);
                        })),
                ),
        };
        root.child(footer)
    }
}

impl SetupView {
    /// 第一步：服务商卡片。
    fn render_pick(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let mut list = div().flex().flex_col().gap_2();
        for (i, preset) in presets().iter().enumerate() {
            let picked = i == self.selected;
            let mut card = div()
                .w_full()
                .px_4()
                .py_3()
                .rounded(px(10.0))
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
                        .gap_1()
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
                        .child(preset.model),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                        this.selected = i;
                        this.error = None;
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

    /// 第二步：密钥与（可选的）模型名。
    fn render_key(&self, _cx: &mut Context<Self>) -> AnyElement {
        let p = palette();
        let preset = self.current();
        let var = preset.api_key_env.unwrap_or_default();

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child(format!("API Key（保存到 ~/.zex/.env 的 {var}）")),
                    )
                    .child(Input::new(&self.key_input)),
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
                            .child("默认模型"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .child(format!("{}/{}", preset.name, preset.model)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_dim))
                            .child("保存后可在「设置 → 模型」里更换，或直接编辑 config.json"),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(p.text_dim))
                    .child(format!("接口地址：{}", preset.base_url)),
            )
            .into_any_element()
    }
}
