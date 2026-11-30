//! 长页面截图的三项实测：懒加载、极限高度、像素代价。
//!
//! `cargo run -p zex-browser --example longpage -- <url>`

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "https://en.wikipedia.org/wiki/Rust_(programming_language)".into());
    let (browser, _) = zex_browser::attach().await?;
    browser.goto(&url).await?;
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;

    // ① 懒加载：只截一次（不滚动），有多少图根本没加载？
    let lazy = browser
        .eval(
            r#"(() => {
        const imgs = [...document.images];
        const missing = imgs.filter(i => !i.complete || i.naturalWidth === 0);
        return {total: imgs.length, missing: missing.length};
    })()"#,
        )
        .await?;
    println!("① 懒加载检查: {lazy}");

    let h = browser
        .eval("document.documentElement.scrollHeight")
        .await?
        .as_u64()
        .unwrap_or(0);
    println!("   页面高度 {h}px");

    // ② 整页截图的实际像素
    let shot = browser.screenshot(true).await?;
    let bytes = decode(&shot.data);
    if bytes.len() > 24 {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let hh = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        println!(
            "② 整页截图 {w} x {hh}（{:.1} MB PNG，显存约 {} MB）",
            bytes.len() as f64 / 1024.0 / 1024.0,
            (w as u64 * hh as u64 * 4) / 1024 / 1024
        );
    }

    // 预滚之后再看：懒加载的图应该都被触发过了
    let after = browser
        .eval(
            r#"(() => {
        const imgs = [...document.images];
        return {missing: imgs.filter(i => !i.complete || i.naturalWidth === 0).length};
    })()"#,
        )
        .await?;
    println!(
        "   预滚后缺图: {after}（截断 {}，页面 {}px，截了 {}px）",
        shot.truncated, shot.page_height, shot.captured_height
    );

    // ③ 极限：造一个 8 万像素高的页面
    browser
        .eval(
            r#"(() => {
        document.body.innerHTML =
            '<div style="height:80000px;background:linear-gradient(#fff,#333)"></div>';
        document.body.style.margin = '0';
    })()"#,
        )
        .await?;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    match browser.screenshot(true).await {
        Ok(s) => {
            let b = decode(&s.data);
            if b.len() > 24 {
                let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
                let hh = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
                println!(
                    "③ 80000px 页面: {w} x {hh}（{:.1} MB）",
                    b.len() as f64 / 1024.0 / 1024.0
                );
            }
        }
        Err(e) => println!("③ 80000px 页面失败: {e}"),
    }
    Ok(())
}

fn decode(s: &str) -> Vec<u8> {
    fn val(c: u8) -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => (c - b'A') as u32,
            b'a'..=b'z' => (c - b'a') as u32 + 26,
            b'0'..=b'9' => (c - b'0') as u32 + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    }
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let b = s.trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(b.len() / 4 * 3);
    for ch in b.chunks(4) {
        let mut n = 0u32;
        for (i, &c) in ch.iter().enumerate() {
            if let Some(v) = val(c) {
                n |= v << (18 - 6 * i);
            }
        }
        out.push((n >> 16) as u8);
        if ch.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if ch.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}
