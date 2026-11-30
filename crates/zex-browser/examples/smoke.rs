//! 真机冒烟：连上浏览器 → 打开一个页面 → 读出标题和正文。
//!
//! `cargo run -p zex-browser --example smoke`
//!
//! 需要本机有 Chrome / Chromium / Edge。没有调试实例时会自己拉起一个。

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (browser, endpoint) = zex_browser::attach().await?;
    println!("已连接：{} @ {}", endpoint.browser, endpoint.http);

    let url = browser.goto("example.com").await?;
    println!("导航到：{url}");

    let title = browser.title().await?;
    println!("标题：{title}");

    let text = browser.text().await?;
    let preview: String = text.chars().take(200).collect();
    println!("正文前 200 字：\n{preview}");

    let controls = browser.interactive().await?;
    println!("可交互元素 {} 个", controls.len());

    let shot = browser.screenshot(false).await?;
    println!("截图 base64 长度：{}", shot.data.len());

    Ok(())
}
