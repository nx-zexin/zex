//! 浏览器工具：让模型真的去点一个网页，而不是猜它长什么样。
//!
//! 背后是 `zex-browser` 的 CDP 客户端，操作的是**用户自己的**
//! Chrome / Chromium / Edge —— 带着登录态和插件。
//!
//! # 为什么工具之间共享一个连接
//!
//! 一次任务里模型会连着调 `goto` → `read` → `click` → `read`。
//! 每个工具各连一次的话，每步都要重新握手，而且**页面状态会丢** ——
//! 点完之后的页面已经不是导航前那个页面了。

use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use zex_browser::Browser;
use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{Error, Result, Risk};

/// 浏览器工具共享的连接。
///
/// 懒连接：第一次用浏览器时才去找/拉起浏览器。一个从没用过浏览器的
/// 会话不该在启动时白起一个 Chrome 进程。
pub struct BrowserHub {
    slot: tokio::sync::Mutex<Option<Browser>>,
}

impl Default for BrowserHub {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserHub {
    /// 建一个空 hub。
    pub fn new() -> Self {
        BrowserHub {
            slot: tokio::sync::Mutex::new(None),
        }
    }

    /// 拿出来用，没有就连。
    async fn ensure(&self) -> Result<tokio::sync::MutexGuard<'_, Option<Browser>>> {
        let mut guard = self.slot.lock().await;
        if guard.is_none() {
            let (browser, endpoint) = zex_browser::attach().await?;
            tracing::info!(browser = %endpoint.browser, "浏览器已连接");
            *guard = Some(browser);
        }
        Ok(guard)
    }
}

/// 在共享连接上跑一个动作；失败就把连接丢掉，下次重新连。
///
/// 不清理的话，页面崩了或者用户关掉窗口之后，后续每次调用都会
/// 卡在一条已经断掉的 WebSocket 上等超时。
///
/// 用宏而不是 `async fn run(f: impl FnOnce(&Browser) -> Fut)`：
/// 后者拿不到 `Fut` 借用 `&Browser` 的生命周期（要 HRTB + boxed future，
/// 调用处会写成一堆 `Box::pin`）。宏展开成直白的顺序代码，借用检查器
/// 看得懂。
macro_rules! with_browser {
    ($hub:expr, |$b:ident| $body:expr) => {{
        let mut guard = $hub.ensure().await?;
        let out = match guard.as_ref() {
            Some($b) => $body.await,
            None => return Err(Error::Other("浏览器未连接".into())),
        };
        if out.is_err() {
            // 出错就当这条连接不可信了：可能是页面崩了、也可能是用户关了窗口
            *guard = None;
        }
        out
    }};
}

/// `browser_goto` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GotoArgs {
    /// 目标地址。可以省略 `https://`。
    pub url: String,
}

/// 打开一个网址。
pub struct BrowserGoto {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserGoto {
    const NAME: &'static str = "browser_goto";
    const HINT: Option<&'static str> = Some(
        "需要登录态、需要点击、或者页面是 JS 渲染出来的，用它 —— \
         web_fetch 只能拿到静态 HTML",
    );
    const RISK: Risk = Risk::ReadOnly;
    type Args = GotoArgs;

    fn description() -> &'static str {
        "在用户的浏览器里打开一个网址，等页面加载完成。\
         返回最终地址（可能因为重定向而不同）。\
         打开之后用 browser_read 看页面上有什么。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: GotoArgs) -> Result<ToolOutput> {
        let url = args.url.clone();
        let final_url = with_browser!(self.hub, |b| b.goto(&url))?;
        let title = with_browser!(self.hub, |b| b.title()).unwrap_or_default();
        Ok(ToolOutput::ok(format!(
            "已打开：{final_url}\n标题：{title}"
        )))
    }
}

/// `browser_read` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadArgs {
    /// 是否同时列出页面上可以点的元素。默认 true。
    #[serde(default)]
    pub with_controls: Option<bool>,
}

/// 读页面内容。
pub struct BrowserRead {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserRead {
    const NAME: &'static str = "browser_read";
    const RISK: Risk = Risk::ReadOnly;
    type Args = ReadArgs;

    fn description() -> &'static str {
        "读取当前页面的正文，并列出可点击/可输入的元素。\
         返回的选择器可以直接给 browser_click 和 browser_type 用。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: ReadArgs) -> Result<ToolOutput> {
        let text = with_browser!(self.hub, |b| b.text())?;
        let url = {
            let guard = self.hub.ensure().await?;
            guard.as_ref().map(Browser::current_url).unwrap_or_default()
        };

        let mut out = format!("地址：{url}\n\n{text}");

        if args.with_controls.unwrap_or(true) {
            let controls = with_browser!(self.hub, |b| b.interactive()).unwrap_or_default();
            if !controls.is_empty() {
                out.push_str("\n\n可操作元素（文字 → 选择器）：\n");
                for (label, selector) in controls.iter().take(60) {
                    let label = if label.trim().is_empty() {
                        "（无文字）"
                    } else {
                        label
                    };
                    out.push_str(&format!("- {label} → `{selector}`\n"));
                }
                if controls.len() > 60 {
                    out.push_str(&format!("…（还有 {} 个）\n", controls.len() - 60));
                }
            }
        }
        Ok(ToolOutput::ok(out))
    }
}

/// `browser_click` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClickArgs {
    /// CSS 选择器，通常来自 browser_read 的输出。
    pub selector: String,
}

/// 点击页面元素。
pub struct BrowserClick {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserClick {
    const NAME: &'static str = "browser_click";
    const HINT: Option<&'static str> = Some(
        "选择器从 browser_read 的输出里抄，不要自己猜 —— \
         猜错的话要么点不到，要么点到旁边的链接",
    );
    const RISK: Risk = Risk::Impactful;
    type Args = ClickArgs;

    fn description() -> &'static str {
        "点击页面上匹配选择器的第一个元素。发的是真实鼠标事件，\
         会触发 hover 和 focus。点完之后用 browser_read 看结果。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: ClickArgs) -> Result<ToolOutput> {
        let selector = args.selector.clone();
        with_browser!(self.hub, |b| b.click(&selector))?;
        // 点击常常触发跳转/渲染，给页面一点时间再让模型去读
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        Ok(ToolOutput::ok(format!("已点击 {selector}")))
    }
}

/// `browser_type` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TypeArgs {
    /// 输入框的 CSS 选择器。
    pub selector: String,
    /// 要输入的文本。
    pub text: String,
}

/// 往输入框里打字。
pub struct BrowserType {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserType {
    const NAME: &'static str = "browser_type";
    const RISK: Risk = Risk::Impactful;
    type Args = TypeArgs;

    fn description() -> &'static str {
        "往匹配选择器的输入框里填入文本（支持中文和粘贴）。\
         填完不会自动提交，需要提交的话再 browser_click 那个按钮。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: TypeArgs) -> Result<ToolOutput> {
        let selector = args.selector.clone();
        let text = args.text.clone();
        with_browser!(self.hub, |b| b.type_text(&selector, &text))?;
        Ok(ToolOutput::ok(format!(
            "已在 {selector} 填入 {} 个字符",
            args.text.chars().count()
        )))
    }
}

/// `browser_eval` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EvalArgs {
    /// 要执行的 JS 表达式。
    pub expression: String,
}

/// 在页面里执行 JS。
pub struct BrowserEval {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserEval {
    const NAME: &'static str = "browser_eval";
    const HINT: Option<&'static str> =
        Some("上面的工具做不到时才用它 —— 它能改页面状态，而且模型写错了很难察觉");
    const RISK: Risk = Risk::Impactful;
    type Args = EvalArgs;

    fn description() -> &'static str {
        "在页面里执行一段 JavaScript 并把结果取回来（会等 Promise）。\
         用来读特定元素、滚到底、提取结构化数据。返回值必须是可 JSON 化的。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: EvalArgs) -> Result<ToolOutput> {
        let expr = args.expression.clone();
        let value = with_browser!(self.hub, |b| b.eval(&expr))?;
        let rendered = serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
        // 页面可能返回一个巨大的数组，截断到能读的量级
        let trimmed = if rendered.chars().count() > 8000 {
            let cut: String = rendered.chars().take(8000).collect();
            format!("{cut}\n\n[结果超过 8000 字符，已截断]")
        } else {
            rendered
        };
        Ok(ToolOutput::ok(trimmed))
    }
}

/// 截图结果的开头约定。
///
/// 历史回放时图片路径只存在工具输出文本里（`Message::Tool` 没有
/// 存 meta 的字段），所以这句话成了一个契约：`zex-app` 靠它把
/// 老会话里的截图重新认出来。改这句话 = 之前的会话不再显示图，
/// 要改就两边一起改。
pub const SHOT_SAVED_PREFIX: &str = "截图已保存并显示在对话里：";

/// `browser_screenshot` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShotArgs {
    /// 是否截整页（默认只截可视区域）。
    #[serde(default)]
    pub full_page: Option<bool>,
}

/// 截图当前页面，并贴进对话里。
pub struct BrowserScreenshot {
    /// 共享连接。
    pub hub: Arc<BrowserHub>,
}

#[async_trait]
impl Tool for BrowserScreenshot {
    const NAME: &'static str = "browser_screenshot";
    const HINT: Option<&'static str> = Some(
        "页面上的信息用文字讲不清时用它 —— 布局、图表、验证码这类，\
         截图比描述准确得多",
    );
    const RISK: Risk = Risk::ReadOnly;
    type Args = ShotArgs;

    fn description() -> &'static str {
        "截取当前页面并显示在对话里，用户能直接看到。\
         默认只截可视区域；要整页传 full_page: true。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: ShotArgs) -> Result<ToolOutput> {
        let full = args.full_page.unwrap_or(false);
        let shot = with_browser!(self.hub, |b| b.screenshot(full))?;
        let bytes = base64_decode(&shot.data)
            .ok_or_else(|| Error::Other("截图数据不是合法的 base64".into()))?;
        if bytes.is_empty() {
            return Ok(ToolOutput::err("截图返回了空数据"));
        }

        let path = save_shot(&bytes)?;
        let mut text = format!(
            "{SHOT_SAVED_PREFIX}{}\n用户能直接看到，不用再描述画面内容。",
            path.display()
        );
        if shot.truncated {
            // 截短了必须说：否则模型会以为"页面就这么长"，
            // 对着半张图讲一个不存在的结论
            text.push_str(&format!(
                "\n\n注意：页面总高 {}px，只截了前 {}px（再长会让图片大到打不开）。\
                 想看后面，先滚动过去再截可视区域。",
                shot.page_height, shot.captured_height
            ));
        }
        Ok(ToolOutput::ok(text).with_meta(serde_json::json!({
            "kind": "image",
            "source": path.to_string_lossy(),
        })))
    }
}

/// 截图存哪儿。
///
/// `~/.zex/shots/` 而不是临时目录：临时目录会被系统清理，
/// 而用户经常是"过一会儿回头再看那张图"。
fn shots_dir() -> Result<std::path::PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .ok_or_else(|| Error::Other("找不到用户主目录，无法保存截图".into()))?;
    let dir = std::path::PathBuf::from(home).join(".zex").join("shots");
    std::fs::create_dir_all(&dir)
        .map_err(|e| Error::Other(format!("无法创建截图目录 {}: {e}", dir.display())))?;
    Ok(dir)
}

/// 落盘并返回绝对路径。
fn save_shot(bytes: &[u8]) -> Result<std::path::PathBuf> {
    let dir = shots_dir()?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = dir.join(format!("shot-{stamp}.png"));
    std::fs::write(&path, bytes)
        .map_err(|e| Error::Other(format!("写入截图失败 {}: {e}", path.display())))?;
    Ok(path)
}

/// 标准 base64 解码。CDP 的截图就是这一种，不需要 base64url 变体。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            // 换行：CDP 有时会把长 base64 折行
            b'\n' | b'\r' => return None,
            _ => return None,
        })
    }
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let trimmed = cleaned.trim_end_matches('=');
    let bytes = trimmed.as_bytes();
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

/// 一次性装配全部浏览器工具（共享同一个连接）。
pub fn browser_tools() -> Vec<Arc<dyn zex_core::tool::ErasedTool>> {
    let hub = Arc::new(BrowserHub::new());
    vec![
        Arc::new(BrowserGoto {
            hub: Arc::clone(&hub),
        }),
        Arc::new(BrowserRead {
            hub: Arc::clone(&hub),
        }),
        Arc::new(BrowserClick {
            hub: Arc::clone(&hub),
        }),
        Arc::new(BrowserType {
            hub: Arc::clone(&hub),
        }),
        Arc::new(BrowserEval {
            hub: Arc::clone(&hub),
        }),
        Arc::new(BrowserScreenshot { hub }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_have_distinct_names() {
        let tools = browser_tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t.spec().name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "工具名重复会让模型调用到错误的那个");
    }

    /// 只读动作不该要审批，会改页面状态的动作该要。
    #[test]
    fn risk_reflects_side_effects() {
        assert_eq!(BrowserGoto::RISK, Risk::ReadOnly);
        assert_eq!(BrowserRead::RISK, Risk::ReadOnly);
        assert_eq!(BrowserClick::RISK, Risk::Impactful);
        assert_eq!(BrowserType::RISK, Risk::Impactful);
        assert_eq!(BrowserEval::RISK, Risk::Impactful);
        // 截图不改变页面状态，不该要审批
        assert_eq!(BrowserScreenshot::RISK, Risk::ReadOnly);
    }

    #[test]
    fn decodes_base64_with_padding_and_newlines() {
        // "PNG" 的 base64 是 "UE5H"，带折行也要能解
        assert_eq!(super::base64_decode("UE5H").unwrap(), b"PNG");
        assert_eq!(super::base64_decode("UE5H\n").unwrap(), b"PNG");
        // 可能被折成多行
        assert_eq!(super::base64_decode("UE5\nH").unwrap(), b"PNG");
    }

    #[test]
    fn rejects_garbage_base64() {
        assert!(super::base64_decode("!!!!").is_none());
    }

    struct Ctx;
    impl zex_core::tool::ToolCtx for Ctx {
        fn cwd(&self) -> &std::path::Path {
            std::path::Path::new("/tmp")
        }
        fn session_id(&self) -> &zex_core::SessionId {
            static ID: std::sync::OnceLock<zex_core::SessionId> = std::sync::OnceLock::new();
            ID.get_or_init(|| zex_core::SessionId::new("ses_test"))
        }
        fn resolve_path(&self, raw: &str) -> zex_core::Result<std::path::PathBuf> {
            Ok(std::path::PathBuf::from(raw))
        }
    }

    /// 真机：截一张图，确认落盘到 shots 目录、meta 里带上了路径。
    ///
    /// `cargo test -p zex-tools screenshot_lands -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn screenshot_lands_in_shots_dir() {
        use zex_core::tool::Tool as _;
        let hub = Arc::new(BrowserHub::new());
        let tool = BrowserScreenshot { hub };
        let out = tool.call(&Ctx, ShotArgs { full_page: None }).await.unwrap();
        assert!(!out.is_error, "截图失败：{}", out.content);

        let meta = out.meta.expect("结果里要带 meta，界面靠它显示图");
        assert_eq!(meta["kind"], "image");
        let path = meta["source"].as_str().unwrap();
        assert!(path.contains("shots"), "应该落在 shots 目录里：{path}");
        let size = std::fs::metadata(path).unwrap().len();
        assert!(size > 1000, "截出来的文件太小，多半是空的：{size} 字节");
    }

    /// 真机：内部滚动容器（后台管理页的典型结构）也要能整页截到。
    ///
    /// 造一个 `body` 锁死、内容区自己滚的页面，截图高度必须覆盖
    /// 内容高度而不是视口高度 —— 之前这里截出来只有一屏。
    /// 顺带确认截完把容器还原了，没把页面改残。
    ///
    /// `cargo test -p zex-tools inner_scroller -- --ignored`
    #[tokio::test]
    #[ignore]
    async fn inner_scroller_is_expanded() {
        let dir = std::env::temp_dir().join("zex-scroller-test");
        std::fs::create_dir_all(&dir).unwrap();
        let page = dir.join("page.html");
        std::fs::write(
            &page,
            r#"<!doctype html><meta charset=utf-8>
<style>
  html, body { height: 100%; margin: 0; overflow: hidden; }
  #box { height: 100%; overflow-y: auto; }
  .tall { height: 3000px; background: linear-gradient(#f00, #00f); }
</style>
<div id=box><div class=tall></div></div>"#,
        )
        .unwrap();

        let (browser, _) = zex_browser::attach().await.unwrap();
        browser
            .goto(&format!("file://{}", page.display()))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // 前提：这个页面的文档高度确实只有视口那么高
        let doc = browser
            .eval("document.documentElement.scrollHeight")
            .await
            .unwrap()
            .as_u64()
            .unwrap();
        assert!(doc < 1500, "测试页面没造对，文档高度应该约等于视口：{doc}");

        let shot = browser.screenshot(true).await.unwrap();
        assert!(
            shot.page_height >= 3000,
            "整页高度应该覆盖 3000px 的内容，实际 {}",
            shot.page_height
        );

        // 还原：不许留下撑开的痕迹
        let after = browser
            .eval(
                r#"(() => ({
                h: document.documentElement.scrollHeight,
                left: document.querySelectorAll('[data-zex-style]').length
            }))()"#,
            )
            .await
            .unwrap();
        assert_eq!(after["left"], 0, "截完要清掉临时样式标记");
        assert!(
            after["h"].as_u64().unwrap() < 1500,
            "截完要还原容器高度，实际 {}",
            after["h"]
        );
    }
}
