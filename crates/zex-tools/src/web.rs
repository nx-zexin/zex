//! 网页抓取工具。
//!
//! 只做"取回并转成可读文本"，不做浏览器自动化 —— 需要点击、登录、JS 渲染
//! 的场景属于 `zex-browser`（CDP），见 ADR-003。

use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{Error, Result, Risk};

/// 抓取内容的字节上限。
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

/// 默认超时。
pub const TIMEOUT_SECS: u64 = 30;

/// 返回给模型的字符上限。
pub const MAX_CHARS: usize = 100_000;

/// `web_fetch` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FetchArgs {
    /// 完整 URL，必须包含 http:// 或 https://。
    pub url: String,
    /// 是否把 HTML 转成纯文本。默认 true；设为 false 可拿到原始 HTML（用于解析结构化数据）。
    #[serde(default)]
    pub raw: Option<bool>,
}

/// 抓取网页。
pub struct WebFetch;

#[async_trait]
impl Tool for WebFetch {
    const NAME: &'static str = "web_fetch";
    const HINT: Option<&'static str> = Some(
        "抓已知 URL 的正文用它；不要用 shell 的 curl/wget，那回来的是 HTML 源码，还得再洗一遍",
    );
    const RISK: Risk = Risk::ReadOnly;
    type Args = FetchArgs;

    fn description() -> &'static str {
        "抓取一个网页或 HTTP API，返回可读文本。只做静态抓取：\
         不执行 JavaScript、不保持登录态、不点击按钮。\
         需要你给出确切 URL；需要登录或点击才能拿到的内容，\
         做不到，请让用户把内容复制过来或另想办法。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: FetchArgs) -> Result<ToolOutput> {
        if !args.url.starts_with("http://") && !args.url.starts_with("https://") {
            return Err(Error::BadArgs {
                tool: Self::NAME.into(),
                message: "url 必须以 http:// 或 https:// 开头".into(),
            });
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            .user_agent("Mozilla/5.0 (compatible; Zex/0.1)")
            .build()
            .map_err(|e| Error::Other(format!("无法创建 HTTP 客户端: {e}")))?;

        let resp = client
            .get(&args.url)
            .send()
            .await
            .map_err(|e| Error::ToolFailed {
                tool: Self::NAME.into(),
                message: format!("请求失败: {e}"),
            })?;

        let status = resp.status();
        if !status.is_success() {
            return Ok(ToolOutput::err(format!("HTTP {status}（{}）", args.url)));
        }

        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let bytes = resp.bytes().await.map_err(|e| Error::ToolFailed {
            tool: Self::NAME.into(),
            message: format!("读取响应失败: {e}"),
        })?;

        if bytes.len() > MAX_BYTES {
            return Ok(ToolOutput::err(format!(
                "响应体 {} 字节，超过 {} 字节上限。请换用更具体的 URL 或 API 参数。",
                bytes.len(),
                MAX_BYTES
            )));
        }

        let body = String::from_utf8_lossy(&bytes).into_owned();
        let is_html = content_type.contains("html")
            || body.trim_start().starts_with("<!DOCTYPE")
            || body.trim_start().starts_with("<html");

        let use_raw = args.raw.unwrap_or(false);
        let text = if is_html && !use_raw {
            html_to_text(&body)
        } else {
            body
        };

        let truncated = text.chars().count() > MAX_CHARS;
        let text: String = if truncated {
            text.chars().take(MAX_CHARS).collect()
        } else {
            text
        };

        let mut out = format!(
            "URL: {}\nContent-Type: {}\n\n{text}",
            args.url, content_type
        );
        if truncated {
            out.push_str(&format!("\n\n[内容超过 {MAX_CHARS} 字符，已截断]"));
        }

        Ok(ToolOutput::ok(out).with_meta(serde_json::json!({
            "url": args.url,
            "status": status.as_u16(),
            "bytes": bytes.len(),
            "html": is_html,
        })))
    }
}

/// DeepSeek 搜索接口的默认地址。
pub const SEARCH_BASE_URL: &str = "https://api.deepseek.com";

/// `web_search` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// 搜索词，1～128 字符。支持 `site:` / `-site:` / `"精确短语"` / `lang:` / `after:` / `before:` 等语法。
    pub query: String,
    /// 返回条数，1～50，默认 10。
    #[serde(default)]
    pub count: Option<u32>,
    /// 是否抓取网页正文。默认 false —— 正文很占上下文，
    /// 通常先看摘要，需要深读时再用 `web_fetch` 打开具体链接。
    #[serde(default)]
    pub need_content: Option<bool>,
    /// 触发这次搜索的用户原始问题，有助于理解搜索意图。
    #[serde(default)]
    pub ori_question: Option<String>,
}

/// DeepSeek 搜索接口的一条结果。
#[derive(Debug, Clone, Deserialize)]
pub struct SearchHit {
    /// 综合排序分（0～3，≥1.5 为优质）。
    #[serde(default)]
    pub rerank_score: f64,
    /// 标题。
    pub title: String,
    /// 链接。
    pub url: String,
    /// 短摘要（100～200 字符）。
    #[serde(default)]
    pub snippet: String,
    /// 长摘要（600～800 字符）。
    #[serde(default)]
    pub summary: String,
    /// 网页正文，`need_content` 为 false 时为空。
    #[serde(default)]
    pub content: String,
    /// 站点名。
    #[serde(default)]
    pub site_name: Option<String>,
    /// 发布时间（RFC 3339）。
    #[serde(default)]
    pub date: Option<String>,
    /// 权威性 0～4，-1 表示未知。
    #[serde(default)]
    pub authority: i32,
}

/// 搜索接口的响应体。
#[derive(Debug, Deserialize)]
struct SearchResponse {
    #[serde(default)]
    results: Vec<SearchHit>,
}

/// 联网搜索（DeepSeek 搜索接口）。
///
/// 为什么需要 key：搜索在服务端完成，客户端只发一个查询。
/// 没配 key 时这个工具根本不注册（见 [`crate::default_tools`]），
/// 模型看不到它也就不会去试 —— 比挂着个"用了才发现不行"的工具诚实。
pub struct WebSearch {
    api_key: String,
    base_url: String,
}

impl WebSearch {
    /// 密钥所在的环境变量。
    pub const ENV: &'static str = "DEEPSEEK_API_KEY";

    /// 从环境变量读密钥。没有就返回 `None`。
    pub fn from_env() -> Option<Self> {
        let key = std::env::var(Self::ENV).ok()?;
        if key.trim().is_empty() {
            return None;
        }
        Some(Self::new(key))
    }

    /// 用指定的密钥构造，走默认地址。
    pub fn new(api_key: impl Into<String>) -> Self {
        WebSearch {
            api_key: api_key.into(),
            base_url: SEARCH_BASE_URL.to_string(),
        }
    }

    /// 换一个接口地址（测试、或者走代理时用）。
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }
}

#[async_trait]
impl Tool for WebSearch {
    const NAME: &'static str = "web_search";
    const HINT: Option<&'static str> = Some(
        "不知道去哪儿找、或者需要最新信息时先用它；\
         拿到 URL 之后再决定要不要 web_fetch 读正文",
    );
    const RISK: Risk = Risk::ReadOnly;
    type Args = SearchArgs;

    fn description() -> &'static str {
        "搜索网页，返回标题、链接、摘要和发布时间。\
         结果按相关度排序，附带权威性评分。\
         摘要通常够判断该不该打开，需要细节再用 web_fetch 抓那一条。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: SearchArgs) -> Result<ToolOutput> {
        let query = args.query.trim();
        if query.is_empty() {
            return Err(Error::BadArgs {
                tool: Self::NAME.into(),
                message: "query 不能为空".into(),
            });
        }
        // 接口按 Unicode 字符计，不是字节
        if query.chars().count() > 128 {
            return Err(Error::BadArgs {
                tool: Self::NAME.into(),
                message: format!("query 最多 128 个字符，现在是 {}", query.chars().count()),
            });
        }

        let count = args.count.unwrap_or(10).clamp(1, 50);
        let mut body = serde_json::json!({
            "query": query,
            "count": count,
            "need_content": args.need_content.unwrap_or(false),
        });
        if let Some(q) = args.ori_question.as_deref().map(str::trim) {
            if !q.is_empty() {
                body["ori_question"] = serde_json::json!(q);
            }
        }

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            .user_agent("Mozilla/5.0 (compatible; Zex/0.1)")
            .build()
            .map_err(|e| Error::Other(format!("无法创建 HTTP 客户端: {e}")))?;

        let url = format!("{}/v1/tools/search", self.base_url.trim_end_matches('/'));
        let resp = client
            .post(&url)
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::ToolFailed {
                tool: Self::NAME.into(),
                message: format!("请求失败: {e}"),
            })?;

        let status = resp.status();
        if !status.is_success() {
            // 把状态码翻译成"下一步该干什么"，模型才知道要不要重试
            let hint = match status.as_u16() {
                401 => "密钥无效，检查 DEEPSEEK_API_KEY",
                402 => "账户余额不足",
                429 => "请求太频繁，等一下再试",
                _ => "搜索服务返回错误",
            };
            return Ok(ToolOutput::err(format!("HTTP {status}：{hint}")));
        }

        let parsed: SearchResponse = resp.json().await.map_err(|e| Error::ToolFailed {
            tool: Self::NAME.into(),
            message: format!("解析响应失败: {e}"),
        })?;

        if parsed.results.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "没有找到与「{query}」相关的结果。换个说法、去掉引号或 site: 限制再试。"
            )));
        }

        let total = parsed.results.len();
        let text = format_results(&parsed.results);
        Ok(ToolOutput::ok(text).with_meta(serde_json::json!({
            "query": query,
            "count": total,
            "results": parsed.results.iter().map(|h| serde_json::json!({
                "title": h.title,
                "url": h.url,
                "site_name": h.site_name,
                "date": h.date,
                "authority": h.authority,
                "rerank_score": h.rerank_score,
            })).collect::<Vec<_>>(),
        })))
    }
}

/// 把搜索结果拼成给模型看的文本。
///
/// 单列出来是为了能脱离网络测：格式错了模型读起来就费劲，
/// 而这部分逻辑跟 HTTP 无关。
pub fn format_results(hits: &[SearchHit]) -> String {
    let mut out = String::new();
    for (i, h) in hits.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", i + 1, h.title.trim()));
        out.push_str(&format!("   {}\n", h.url.trim()));
        let mut meta = Vec::new();
        if let Some(site) = h
            .site_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            meta.push(site.to_string());
        }
        if let Some(date) = h.date.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            // 只保留日期部分：完整时间戳对判断时效没有额外信息
            let short = date.split('T').next().unwrap_or(date);
            meta.push(short.to_string());
        }
        let source = match h.authority {
            0..=2 => None,
            3..=4 => Some("权威站点"),
            _ => None,
        };
        if let Some(s) = source {
            meta.push(s.to_string());
        }
        if !meta.is_empty() {
            out.push_str(&format!("   {}\n", meta.join(" · ")));
        }
        let body = if h.summary.trim().is_empty() {
            h.snippet.trim()
        } else {
            h.summary.trim()
        };
        if !body.is_empty() {
            out.push_str(&format!("   {}\n", body.replace('\n', " ")));
        }
        if !h.content.trim().is_empty() {
            let chars: String = h.content.chars().take(MAX_CHARS / 3).collect();
            out.push_str(&format!("   正文：{}\n", chars.replace('\n', " ")));
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

/// 把 HTML 粗转成纯文本。
///
/// 刻意保持简单：目的是让模型能读，不是给人类看的排版。
/// 真正需要结构化提取时应传 `raw: true` 由模型自己解析。
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let bytes: Vec<char> = html.chars().collect();
    let mut i = 0usize;
    let n = bytes.len();

    while i < n {
        let c = bytes[i];
        if c == '<' {
            // 找到标签结束
            let mut j = i + 1;
            while j < n && bytes[j] != '>' {
                j += 1;
            }
            let tag: String = bytes[i + 1..j.min(n)].iter().collect();
            let tag_lower = tag.to_ascii_lowercase();
            let tag_name = tag_lower
                .split_whitespace()
                .next()
                .unwrap_or("")
                .trim_start_matches('/')
                .to_string();

            // script / style 整段丢弃
            if (tag_name == "script" || tag_name == "style") && !tag_lower.starts_with('/') {
                let close = format!("</{tag_name}");
                let rest: String = bytes[j.min(n)..].iter().collect();
                if let Some(pos) = rest.to_ascii_lowercase().find(&close) {
                    let skip_chars = rest[..pos].chars().count();
                    i = j.min(n) + skip_chars;
                    i = skip_chars_and_find_gt(&bytes, i);
                    continue;
                }
                break;
            }

            // 块级标签换成换行。
            // 闭合标签不加：`<div>a</div><div>b</div>` 只应产生一个换行，
            // 否则每个块会多出一个空行。
            let is_closing = tag_lower.starts_with('/');
            if !is_closing
                && matches!(
                    tag_name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "section"
                        | "article"
                        | "header"
                        | "footer"
                        | "blockquote"
                        | "pre"
                        | "table"
                )
            {
                out.push('\n');
            }
            i = j + 1;
            continue;
        }

        if c == '&' {
            // 实体解码
            let mut j = i + 1;
            while j < n && j - i < 10 && bytes[j] != ';' {
                j += 1;
            }
            if j < n && bytes[j] == ';' {
                let ent: String = bytes[i + 1..j].iter().collect();
                if let Some(decoded) = decode_entity(&ent) {
                    out.push_str(decoded);
                    i = j + 1;
                    continue;
                }
            }
            out.push('&');
            i += 1;
            continue;
        }

        out.push(c);
        i += 1;
    }

    // 压缩连续空行
    let mut result = String::with_capacity(out.len());
    let mut blank_run = 0;
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        result.push_str(trimmed);
        result.push('\n');
    }
    result.trim().to_string()
}

/// 从 `i` 开始找到下一个 `>` 之后的位置。
fn skip_chars_and_find_gt(chars: &[char], mut i: usize) -> usize {
    while i < chars.len() && chars[i] != '>' {
        i += 1;
    }
    (i + 1).min(chars.len())
}

fn decode_entity(ent: &str) -> Option<&'static str> {
    Some(match ent {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use zex_core::SessionId;

    struct Ctx;
    impl ToolCtx for Ctx {
        fn cwd(&self) -> &Path {
            Path::new("/tmp")
        }
        fn session_id(&self) -> &SessionId {
            static ID: std::sync::OnceLock<SessionId> = std::sync::OnceLock::new();
            ID.get_or_init(|| SessionId::new("ses_test"))
        }
        fn resolve_path(&self, raw: &str) -> Result<PathBuf> {
            Ok(PathBuf::from(raw))
        }
    }

    #[test]
    fn strips_tags() {
        assert_eq!(html_to_text("<p>hello</p>"), "hello");
    }

    #[test]
    fn keeps_block_structure() {
        let t = html_to_text("<div>a</div><div>b</div>");
        assert_eq!(t, "a\nb");
    }

    #[test]
    fn drops_script_and_style() {
        let t = html_to_text("<p>x</p><script>var a=1;</script><style>.a{}</style><p>y</p>");
        assert!(!t.contains("var a"));
        assert!(!t.contains(".a{"));
        assert!(t.contains('x'));
        assert!(t.contains('y'));
    }

    #[test]
    fn decodes_entities() {
        assert_eq!(html_to_text("a &amp; b &lt;c&gt;"), "a & b <c>");
    }

    #[test]
    fn unknown_entity_is_kept_literally() {
        assert!(html_to_text("&unknown;").contains("&unknown;"));
    }

    #[test]
    fn collapses_blank_lines() {
        let t = html_to_text("<p>a</p>\n\n\n\n<p>b</p>");
        assert!(!t.contains("\n\n\n"));
    }

    #[test]
    fn handles_chinese() {
        let t = html_to_text("<p>你好，世界</p>");
        assert_eq!(t, "你好，世界");
    }

    #[test]
    fn malformed_html_does_not_hang() {
        // 未闭合标签不应死循环
        let t = html_to_text("<p>unclosed <div>text");
        assert!(t.contains("unclosed"));
    }

    #[tokio::test]
    async fn rejects_non_http_url() {
        let e = WebFetch
            .call(
                &Ctx,
                FetchArgs {
                    url: "file:///etc/passwd".into(),
                    raw: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(e, Error::BadArgs { .. }));
    }

    #[test]
    fn risk_is_read_only() {
        assert_eq!(WebFetch::RISK, Risk::ReadOnly);
    }

    // ── web_search ────────────────────────────────────────────

    /// 接口的真实响应形态（截自官方 schema）。
    const SAMPLE: &str = r#"{
      "results": [
        {
          "rerank_score": 2.4,
          "title": "DeepSeek V4 model released",
          "url": "https://example.com/v4",
          "snippet": "短摘要",
          "summary": "长摘要，说明 V4 支持工具调用。",
          "content": "",
          "site_name": "Example News",
          "site_icon": "https://example.com/favicon.ico",
          "date": "2026-06-01T00:00:00+00:00",
          "authority": 3
        }
      ]
    }"#;

    #[test]
    fn parses_search_response() {
        let r: SearchResponse = serde_json::from_str(SAMPLE).unwrap();
        assert_eq!(r.results.len(), 1);
        let h = &r.results[0];
        assert_eq!(h.title, "DeepSeek V4 model released");
        assert_eq!(h.authority, 3);
        assert!((h.rerank_score - 2.4).abs() < f64::EPSILON);
    }

    /// 接口会在字段缺失时给 null，甚至整段省略——不能因此整条解析失败。
    #[test]
    fn tolerates_missing_optional_fields() {
        let r: SearchResponse =
            serde_json::from_str(r#"{"results":[{"title":"t","url":"u"}]}"#).unwrap();
        let h = &r.results.first().unwrap();
        assert_eq!(h.site_name, None);
        assert_eq!(h.date, None);
        assert_eq!(h.authority, 0);
        assert!(h.snippet.is_empty());
    }

    #[test]
    fn formats_hits_for_the_model() {
        let r: SearchResponse = serde_json::from_str(SAMPLE).unwrap();
        let text = format_results(&r.results);
        assert!(text.contains("1. DeepSeek V4 model released"));
        assert!(text.contains("https://example.com/v4"));
        assert!(text.contains("Example News"));
        // 日期只留日期部分，时间戳对判断时效没有额外价值
        assert!(text.contains("2026-06-01"));
        assert!(!text.contains("T00:00:00"));
        // 权威站点要标出来
        assert!(text.contains("权威站点"));
        // 有长摘要就不重复短摘要
        assert!(text.contains("长摘要"));
        assert!(!text.contains("短摘要"));
    }

    #[test]
    fn falls_back_to_snippet_without_summary() {
        let hits = vec![SearchHit {
            rerank_score: 1.0,
            title: "t".into(),
            url: "https://e.com".into(),
            snippet: "只有短摘要".into(),
            summary: String::new(),
            content: String::new(),
            site_name: None,
            date: None,
            authority: -1,
        }];
        let text = format_results(&hits);
        assert!(text.contains("只有短摘要"));
        // authority 未知时不写这一项，别让模型以为它被评过级
        assert!(!text.contains("权威站点"));
    }

    #[test]
    fn without_key_the_tool_is_absent() {
        // 只在没有 key 的环境下断言；CI 里若配了 key 就不该走这条分支
        if std::env::var(WebSearch::ENV).map_or(true, |v| v.trim().is_empty()) {
            assert!(WebSearch::from_env().is_none());
        }
    }

    #[test]
    fn search_risk_is_read_only() {
        assert_eq!(WebSearch::RISK, Risk::ReadOnly);
    }

    #[tokio::test]
    async fn search_rejects_empty_query() {
        let e = WebSearch::new("k")
            .call(
                &Ctx,
                SearchArgs {
                    query: "   ".into(),
                    count: None,
                    need_content: None,
                    ori_question: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(e, Error::BadArgs { .. }));
    }

    #[tokio::test]
    async fn search_rejects_overlong_query() {
        let e = WebSearch::new("k")
            .call(
                &Ctx,
                SearchArgs {
                    query: "字".repeat(129),
                    count: None,
                    need_content: None,
                    ori_question: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(e, Error::BadArgs { .. }));
    }
}
