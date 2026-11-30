//! CDP 客户端与浏览器生命周期管理。
//!
//! 设计见 `docs/DECISIONS.md` 的 ADR-003：**不内嵌浏览器**，
//! 通过 Chrome DevTools Protocol 控制真实的 Chrome / Chromium / Edge。
//!
//! 这么选的核心是登录态：数字助理要操作的是用户自己那个浏览器 ——
//! 带着 cookie、插件、已保存的密码。一个内嵌的无状态 WebView
//! 需要用户把每个网站重新登录一遍，在真实工作里不可接受。
//!
//! # 分层
//!
//! - [`cdp`]：协议层。WebSocket 连接、命令按 id 配对、错误拆包。
//! - [`browser`]：动作层。导航、取正文、点击、输入、截图。
//! - [`launch`]：进程层。接管已有调试实例，或拉起一个独立的。
//!
//! 三层都只有"怎么做"，没有"该不该做"—— 该不该由 `zex-policy` 判断。

#![forbid(unsafe_code)]
// 测试代码允许 unwrap/expect：断言失败就该 panic，生产代码里才禁止。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod browser;
pub mod cdp;
pub mod launch;

pub use browser::Browser;
pub use cdp::Cdp;
pub use launch::{DEFAULT_PORT, ENV_ENDPOINT, Endpoint};

/// 连上一个可用的浏览器并返回页面句柄。
///
/// 这是给上层用的便捷入口：发现/拉起、连页面、开域，一次做完。
pub async fn attach() -> zex_core::Result<(Browser, Endpoint)> {
    let endpoint = launch::find_or_launch().await?;
    let ws = endpoint.first_page_ws().await?;
    let browser = Browser::connect(&ws).await?;
    Ok((browser, endpoint))
}
