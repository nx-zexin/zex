//! Zex 的工具实现。
//!
//! 每个工具只声明 `NAME` / `RISK` / `Args` / `description` / `call`，
//! Schema 由 `schemars` 从 `Args` 自动生成（见 `zex_core::tool`）。
//!
//! **工具不自己判权限。** 风险等级由 `Tool::RISK` 声明，实际放行/审批由
//! `zex-policy` 决定。在工具里写 `if allowed { ... }` 是分层破坏。

#![forbid(unsafe_code)]
// 测试代码允许 unwrap/expect：断言失败就该 panic，生产代码里才禁止。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]
#![warn(missing_docs)]

pub mod browser;
pub mod clipboard;
pub mod fs;
pub mod grep;
pub mod image;
pub mod shell;
pub mod web;

use std::sync::Arc;

use zex_core::tool::ErasedTool;

/// 构建 M0 的工具集。
///
/// 能读、能写、能跑命令、能上网、能看剪贴板。
/// 这已经足够完成"帮我看看这个项目怎么跑起来"这类真实任务 —— 先窄后宽。
pub fn default_tools() -> Vec<Arc<dyn ErasedTool>> {
    let mut tools: Vec<Arc<dyn ErasedTool>> = vec![
        Arc::new(fs::FsRead),
        Arc::new(fs::FsWrite),
        Arc::new(shell::Shell),
        Arc::new(web::WebFetch),
        // 搜内容：自带 ripgrep 的引擎，不指望用户装过 rg
        Arc::new(grep::Grep),
        // 剪贴板：用户说「我复制了一段…」时，比让他再贴一遍靠谱。
        // 读是 L0（静默），写是 L2（覆盖掉的东西找不回来）。
        Arc::new(clipboard::ClipboardRead),
        Arc::new(clipboard::ClipboardWrite),
        // 把图放进对话里给用户看。不需要任何密钥：
        // 本地图直接读，远程图由界面去下载。
        Arc::new(image::ShowImage),
    ];
    // 浏览器：操作的是用户自己的 Chrome（登录态、插件都在），
    // 走 CDP。懒连接 —— 第一次用浏览器时才去起进程。
    tools.extend(browser::browser_tools());
    // 联网搜索要 DeepSeek 的密钥（搜索在服务端跑，客户端只发一个查询）。
    // 没配就不注册：一个"点了才知道用不了"的工具，比没有更糟 ——
    // 模型会反复去试，用户看到的是一次次失败。
    if let Some(search) = web::WebSearch::from_env() {
        tools.push(Arc::new(search));
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 有 key 才有搜索工具：这条不变式两头都要成立，
    /// 不然要么用户搜不了网，要么模型反复调用一个必然 401 的工具。
    #[test]
    fn search_present_iff_key_configured() {
        let configured = std::env::var(crate::web::WebSearch::ENV)
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false);
        let registered = default_tools()
            .iter()
            .any(|t| t.spec().name == "web_search");
        assert_eq!(registered, configured);
    }

    /// 抓取是本地能力，不依赖任何密钥。
    #[test]
    fn fetch_is_always_present() {
        assert!(default_tools().iter().any(|t| t.spec().name == "web_fetch"));
    }
}
