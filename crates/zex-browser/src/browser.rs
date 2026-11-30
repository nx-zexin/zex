//! 浏览器上的高层动作：导航、取正文、点击、输入、截图。
//!
//! 这一层只负责把 CDP 的原始命令翻译成"人话动作"，不做判断 ——
//! 该不该点、能不能点，由上层（工具 + 策略）决定。

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use zex_core::{Error, Result};

use crate::cdp::Cdp;

/// 一次导航最多等多久。
///
/// 25 秒：够慢站点把 DOM 铺完，又不至于让用户以为程序卡死。
/// 超时不算失败 —— 页面往往已经能读了，只是某些图片/统计脚本还没收尾。
const NAV_TIMEOUT: Duration = Duration::from_secs(25);

/// 轮询 `document.readyState` 的间隔。
const POLL: Duration = Duration::from_millis(150);

/// 正文最多返回多少字符。
///
/// 40k 约等于 20 页纯文本，够模型理解页面结构；
/// 再往上是把整个网站的导航栏和页脚反复塞进上下文。
pub const MAX_TEXT: usize = 40_000;

/// 一个已连接的浏览器页面。
pub struct Browser {
    cdp: Cdp,
    /// 页面当前地址（导航后更新，用于回显给用户）。
    url: std::sync::Mutex<String>,
}

impl Browser {
    /// 连接一个页面级端点，并打开必要的域。
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let cdp = Cdp::connect(ws_url).await?;
        let me = Browser {
            cdp,
            url: std::sync::Mutex::new(String::new()),
        };
        // 不 enable 的话 `Page.navigate` 能用，但 `Runtime.evaluate`
        // 在部分版本上会因为没有执行上下文而失败
        me.cdp.call_unit("Page.enable", json!({})).await?;
        me.cdp.call_unit("Runtime.enable", json!({})).await?;
        let current = me.eval_string("location.href").await.unwrap_or_default();
        if let Ok(mut guard) = me.url.lock() {
            *guard = current;
        }
        Ok(me)
    }

    /// 当前地址。
    pub fn current_url(&self) -> String {
        self.url
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| String::new())
    }

    /// 导航到一个地址，并等页面稳定下来。
    pub async fn goto(&self, url: &str) -> Result<String> {
        let url = normalize_url(url)?;
        let result = self.cdp.call("Page.navigate", json!({"url": url})).await?;

        // Chrome 会在 `errorText` 里回一个网络层错误（DNS 挂了、证书错）
        if let Some(err) = result.get("errorText").and_then(Value::as_str) {
            if !err.is_empty() {
                return Err(Error::ToolFailed {
                    tool: "browser_goto".into(),
                    message: format!("{url} 打不开：{err}"),
                });
            }
        }

        self.wait_ready().await;

        let final_url = self.eval_string("location.href").await.unwrap_or(url);
        if let Ok(mut guard) = self.url.lock() {
            *guard = final_url.clone();
        }
        Ok(final_url)
    }

    /// 等到 `document.readyState === "complete"`，最多 [`NAV_TIMEOUT`]。
    ///
    /// 超时不报错：页面能读到内容就还能继续，硬失败反而让一次成功的
    /// 导航变成"任务失败"。
    async fn wait_ready(&self) {
        let deadline = Instant::now() + NAV_TIMEOUT;
        while Instant::now() < deadline {
            match self.eval_string("document.readyState").await {
                Ok(state) if state == "complete" => return,
                Ok(_) => {}
                Err(_) => return,
            }
            tokio::time::sleep(POLL).await;
        }
        tracing::warn!(
            "页面在 {}s 内没有到达 complete，按当前状态继续",
            NAV_TIMEOUT.as_secs()
        );
    }

    /// 页面标题。
    pub async fn title(&self) -> Result<String> {
        self.eval_string("document.title").await
    }

    /// 页面的可读正文。
    ///
    /// 用 `innerText` 而不是 `innerHTML`：模型要的是"页面上写着什么"，
    /// 标签和属性是噪音。`innerText` 也遵守 CSS 的可见性，
    /// 被 `display:none` 藏起来的导航菜单不会混进来。
    pub async fn text(&self) -> Result<String> {
        let raw = self
            .eval_string("document.body ? document.body.innerText : ''")
            .await?;
        Ok(truncate(&raw, MAX_TEXT))
    }

    /// 求值一个 JS 表达式，返回 JSON 值。
    pub async fn eval(&self, expression: &str) -> Result<Value> {
        let result = self
            .cdp
            .call(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    // returnByValue：拿回真正的 JSON，而不是一个远程对象引用
                    "returnByValue": true,
                    // awaitPromise：页面上大量操作是 async 的，不让它 await
                    // 的话拿回来的是 Promise 对象，等于拿不到结果
                    "awaitPromise": true,
                }),
            )
            .await?;

        if let Some(ex) = result.get("exceptionDetails") {
            let text = ex
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(Value::as_str)
                .or_else(|| ex.get("text").and_then(Value::as_str))
                .unwrap_or("脚本执行出错");
            return Err(Error::ToolFailed {
                tool: "browser_eval".into(),
                message: text.lines().next().unwrap_or(text).to_string(),
            });
        }

        Ok(result
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// 求值并当成字符串用。
    pub async fn eval_string(&self, expression: &str) -> Result<String> {
        let v = self.eval(expression).await?;
        Ok(match v {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => other.to_string(),
        })
    }

    /// 点击匹配选择器的第一个元素。
    ///
    /// 走真实鼠标事件而不是 `element.click()`：后者不触发 hover / focus，
    /// 也绕过了很多站点用 pointerdown 判断"这是不是真人"的前置逻辑，
    /// 结果就是"点了没反应"。
    pub async fn click(&self, selector: &str) -> Result<()> {
        let rect = self.element_rect(selector).await?;
        let x = rect.0;
        let y = rect.1;

        self.cdp
            .call_unit(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseMoved", "x": x, "y": y}),
            )
            .await?;
        self.cdp
            .call_unit(
                "Input.dispatchMouseEvent",
                json!({"type": "mousePressed", "x": x, "y": y,
                       "button": "left", "clickCount": 1}),
            )
            .await?;
        self.cdp
            .call_unit(
                "Input.dispatchMouseEvent",
                json!({"type": "mouseReleased", "x": x, "y": y,
                       "button": "left", "clickCount": 1}),
            )
            .await?;
        Ok(())
    }

    /// 往匹配选择器的元素里输入文本。
    ///
    /// 用 `Input.insertText` 而不是逐字 `dispatchKeyEvent`：
    /// 中文、emoji 这类输入没有对应的按键序列，逐键模拟要么丢字
    /// 要么变成乱码。insertText 走的是"粘贴"路径，页面收到的是
    /// 完整的 composition 事件。
    pub async fn type_text(&self, selector: &str, text: &str) -> Result<()> {
        let sel = js_literal(selector);
        let focus = format!(
            r#"(() => {{
                const el = document.querySelector({sel});
                if (!el) return false;
                el.scrollIntoView({{block: 'center'}});
                el.focus();
                // 部分框架把输入框包在容器里，真正接收事件的不是 el 本身
                if (el.setSelectionRange) {{ el.setSelectionRange(el.value.length, el.value.length); }}
                return document.activeElement === el || el.contains(document.activeElement);
            }})()"#
        );
        if self.eval_string(&focus).await? != "true" {
            return Err(Error::ToolFailed {
                tool: "browser_type".into(),
                message: format!("找不到可以输入的元素：{selector}"),
            });
        }

        self.cdp
            .call_unit("Input.insertText", json!({"text": text}))
            .await?;

        // 受控组件（React 等）只认 input 事件，光插入文字状态不会更新。
        // 补一个冒泡的 input，让框架知道值变了。
        let notify = r#"(() => {
                const el = document.activeElement;
                if (!el) return;
                el.dispatchEvent(new Event('input', {bubbles: true}));
                el.dispatchEvent(new Event('change', {bubbles: true}));
            })()"#;
        let _ = self.eval(notify).await;
        Ok(())
    }

    /// 元素中心的视口坐标（已滚动到可见处）。
    async fn element_rect(&self, selector: &str) -> Result<(f64, f64)> {
        let sel = js_literal(selector);
        let script = format!(
            r#"(() => {{
                const el = document.querySelector({sel});
                if (!el) return null;
                el.scrollIntoView({{block: 'center', inline: 'center'}});
                const r = el.getBoundingClientRect();
                if (r.width === 0 && r.height === 0) return null;
                return {{x: r.left + r.width / 2, y: r.top + r.height / 2}};
            }})()"#
        );
        let v = self.eval(&script).await?;
        let x = v.get("x").and_then(Value::as_f64);
        let y = v.get("y").and_then(Value::as_f64);
        match (x, y) {
            (Some(x), Some(y)) => Ok((x, y)),
            _ => Err(Error::ToolFailed {
                tool: "browser_click".into(),
                message: format!("找不到可点击的元素：{selector}（或者它不在视口里、尺寸为零）"),
            }),
        }
    }

    /// 截一张 PNG（base64 编码，和 CDP 返回的一致）。
    ///
    /// `full_page` 为真时连滚动区一起截（`captureBeyondViewport`）——
    /// 长文档只看首屏等于没看。
    pub async fn screenshot(&self, full_page: bool) -> Result<String> {
        let v = self
            .cdp
            .call(
                "Page.captureScreenshot",
                json!({"format": "png", "captureBeyondViewport": full_page}),
            )
            .await?;
        v.get("data")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::Other("截图没有返回数据".into()))
    }

    /// 页面上可以点的东西（给模型看的"导航图"）。
    ///
    /// 返回"文字 + 选择器"的列表，而不是整棵 DOM：
    /// 模型需要知道"点哪儿"，不需要知道 div 套了几层。
    pub async fn interactive(&self) -> Result<Vec<(String, String)>> {
        let script = r#"(() => {
            const out = [];
            const seen = new Set();
            const nodes = document.querySelectorAll(
                'a, button, input, select, textarea, [role=button], [onclick]');
            for (const el of nodes) {
                if (out.length >= 120) break;
                const r = el.getBoundingClientRect();
                if (r.width === 0 && r.height === 0) continue;
                const style = getComputedStyle(el);
                if (style.visibility === 'hidden' || style.display === 'none') continue;
                const label = (el.innerText || el.value || el.getAttribute('aria-label')
                    || el.getAttribute('placeholder') || el.tagName).trim().slice(0, 80);
                const sel = el.id ? '#' + CSS.escape(el.id)
                    : el.tagName.toLowerCase()
                      + (el.name ? '[name="' + el.name + '"]' : '');
                const key = sel + '|' + label;
                if (seen.has(key)) continue;
                seen.add(key);
                out.push([label, sel]);
            }
            return out;
        })()"#;
        let v = self.eval(script).await?;
        let mut out = Vec::new();
        if let Some(items) = v.as_array() {
            for pair in items {
                let label = pair.get(0).and_then(Value::as_str).unwrap_or("");
                let sel = pair.get(1).and_then(Value::as_str).unwrap_or("");
                if !sel.is_empty() {
                    out.push((label.to_string(), sel.to_string()));
                }
            }
        }
        Ok(out)
    }
}

/// 补全用户可能省略的协议头。
fn normalize_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::BadArgs {
            tool: "browser_goto".into(),
            message: "url 不能为空".into(),
        });
    }
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("file://")
        || trimmed.starts_with("about:")
    {
        return Ok(trimmed.to_string());
    }
    // 用户说"打开 example.com"，不该报错让他补协议
    Ok(format!("https://{trimmed}"))
}

/// 把任意字符串变成安全的 JS 字面量。
///
/// 直接拼引号会把 `"` 和反斜杠拼进脚本里 —— 那不只是报错，
/// 是脚本注入：选择器来自模型，模型可能被网页内容诱导。
fn js_literal(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// 截断到 `max` 个字符，并留一句说明。
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}\n\n[内容超过 {max} 字符，已截断。需要更多细节请用 browser_eval 取特定部分]")
}

#[cfg(test)]
mod tests {
    use super::{js_literal, normalize_url, truncate};

    #[test]
    fn adds_scheme_when_missing() {
        assert_eq!(normalize_url("example.com").unwrap(), "https://example.com");
        assert_eq!(
            normalize_url("http://a.b/c").unwrap(),
            "http://a.b/c",
            "已经有协议的不该再套一层"
        );
    }

    #[test]
    fn rejects_empty_url() {
        assert!(normalize_url("   ").is_err());
    }

    /// 选择器来自模型，模型可能被页面内容诱导 ——
    /// 拼进 JS 前必须转义，否则是脚本注入。
    #[test]
    fn selector_is_escaped() {
        // 双引号必须转义，否则选择器能跳出字符串
        let lit = js_literal(r#"a[href="x"]"#);
        assert_eq!(lit, r#""a[href=\"x\"]""#);

        // 反斜杠也要转义：它是 JS 转义序列的开头
        assert_eq!(js_literal(r"a\b"), r#""a\\b""#);

        // 单引号不用转义 —— 整个字面量由双引号包着，里面的单引号是普通字符
        assert_eq!(js_literal("x'); alert(1); //"), r#""x'); alert(1); //""#);
    }

    #[test]
    fn truncation_keeps_whole_chars() {
        let text = "中文中文中文";
        let out = truncate(text, 3);
        assert!(out.starts_with("中文中"));
        assert!(out.contains("已截断"));
        // 没超限时不该加说明
        assert_eq!(truncate("短", 10), "短");
    }
}
