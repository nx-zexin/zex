//! 找一个可用的浏览器，或者拉起一个。
//!
//! 优先级：显式配置 > 接管已在跑的调试实例 > 拉起独立实例。
//!
//! "接管"排在"拉起"前面是有理由的：用户自己开的窗口里有登录态、
//! cookie、插件。能接管就绝不该另起一个空壳 —— 那等于让用户重新登录
//! 每一个网站。

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use zex_core::{Error, Result};

/// 约定俗成的调试端口。Chrome 自己不会挑这个，是我们拉起的实例用它。
pub const DEFAULT_PORT: u16 = 9222;

/// 用户可以用这个环境变量直接指定端点（例如远程机器上的浏览器）。
pub const ENV_ENDPOINT: &str = "ZEX_CDP_URL";

/// 一个可用的调试端点。
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// 形如 `http://127.0.0.1:9222`。
    pub http: String,
    /// 浏览器版本串，用来在报错里说清"连的是谁"。
    pub browser: String,
}

impl Endpoint {
    /// 第一个页面目标的 WebSocket 地址。
    pub async fn first_page_ws(&self) -> Result<String> {
        let url = format!("{}/json/list", self.http);
        let items: Vec<Value> = reqwest::get(&url)
            .await
            .map_err(|e| Error::Other(format!("读取页面列表失败: {e}")))?
            .json()
            .await
            .map_err(|e| Error::Other(format!("解析页面列表失败: {e}")))?;

        items
            .iter()
            .find(|t| t.get("type").and_then(Value::as_str) == Some("page"))
            .and_then(|t| t.get("webSocketDebuggerUrl").and_then(Value::as_str))
            .map(str::to_string)
            .ok_or_else(|| {
                Error::Other(
                    "浏览器里没有可用的页面标签（需要一个 about:blank 或已打开的标签）".into(),
                )
            })
    }
}

/// 探测一个 HTTP 端点是不是活的 DevTools。
async fn probe(http: &str) -> Option<Endpoint> {
    let resp = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?
        .get(format!("{http}/json/version"))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let v: Value = resp.json().await.ok()?;
    let browser = v
        .get("Browser")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();
    Some(Endpoint {
        http: http.to_string(),
        browser,
    })
}

/// 找出一个可用的浏览器端点。
///
/// 顺序：`ZEX_CDP_URL` → 本机 [`DEFAULT_PORT`] → 拉起新实例。
pub async fn find_or_launch() -> Result<Endpoint> {
    if let Ok(raw) = std::env::var(ENV_ENDPOINT) {
        let raw = raw.trim().trim_end_matches('/');
        if !raw.is_empty() {
            return probe(raw).await.ok_or_else(|| {
                Error::Other(format!(
                    "{ENV_ENDPOINT}={raw} 指向的地址不是可用的 DevTools 端点"
                ))
            });
        }
    }

    // 依次试几个端口：9222 上可能坐着一个**没开调试端口**的普通 Chrome
    // （用户自己开的那种），探测会失败但端口确实被占着 —— 这时候要往后找，
    // 而不是硬起一个必然失败的进程。
    for offset in 0..4u16 {
        let port = DEFAULT_PORT + offset;
        let http = format!("http://127.0.0.1:{port}");
        if let Some(found) = probe(&http).await {
            tracing::info!(browser = %found.browser, port, "接管已有的浏览器调试实例");
            return Ok(found);
        }
        if port_is_free(port).await {
            return launch(port).await;
        }
    }

    Err(Error::Other(format!(
        "{}~{} 都被占用，且都不是可用的调试端点。\
         关掉其中一个，或者用 {ENV_ENDPOINT} 指定端点",
        DEFAULT_PORT,
        DEFAULT_PORT + 3
    )))
}

/// 端口是否空着（连不上就是空着）。
async fn port_is_free(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .is_err()
}

/// 候选可执行文件。按常见安装位置与发行版命名依次试。
fn candidates() -> Vec<&'static str> {
    vec![
        "google-chrome-stable",
        "google-chrome",
        "chromium",
        "chromium-browser",
        "microsoft-edge",
        "brave-browser",
    ]
}

/// 拉起一个独立的浏览器实例。
///
/// `--user-data-dir` 指到一个临时目录是关键：Chrome 发现"已有实例在跑"
/// 时会直接把新命令转给那个实例然后自己退出，调试端口根本不会打开。
/// 给一个独立的数据目录，才保证这是一个真正新的进程。
async fn launch(port: u16) -> Result<Endpoint> {
    let dir = std::env::temp_dir().join(format!("zex-cdp-{port}"));
    std::fs::create_dir_all(&dir)
        .map_err(|e| Error::Other(format!("无法创建浏览器数据目录: {e}")))?;

    let mut last_error = String::from("没有找到任何 Chromium 系浏览器");
    for name in candidates() {
        let mut cmd = std::process::Command::new(name);
        cmd.arg(format!("--remote-debugging-port={port}"))
            .arg(format!("--user-data-dir={}", dir.display()))
            // 首次启动的引导页会挡在 about:blank 前面，等于没有可用标签
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-features=Translate")
            .arg("about:blank")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match cmd.spawn() {
            Ok(_child) => {
                // 进程留着不 wait：它要一直跑着。
                // 交给操作系统回收 —— 我们只负责连上去。
                tracing::info!(browser = name, port, "已拉起浏览器调试实例");
                let http = format!("http://127.0.0.1:{port}");
                // 冷启动要几秒，轮询等它把 HTTP 端点开出来
                for _ in 0..40 {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Some(found) = probe(&http).await {
                        return Ok(found);
                    }
                }
                return Err(Error::Other(format!(
                    "浏览器已启动，但 {http} 在 10 秒内没有响应。\
                     可能被已存在的实例接管了 —— 试试关掉其它 Chrome 窗口，\
                     或者用 {ENV_ENDPOINT} 指定一个调试端点"
                )));
            }
            Err(e) => last_error = format!("{name}: {e}"),
        }
    }

    Err(Error::Other(format!(
        "无法启动浏览器（{last_error}）。装一个 Chrome / Chromium / Edge，\
         或者用 {ENV_ENDPOINT} 指向一个已开启 --remote-debugging-port 的实例"
    )))
}

/// 二进制所在路径，只用于错误信息里告诉用户"我们试过什么"。
pub fn hint_paths() -> Vec<PathBuf> {
    candidates().into_iter().map(PathBuf::from).collect()
}
