//! 在信息流里展示图片。
//!
//! 这不是"给模型看图片"的工具（模型的视觉输入走消息里的 image block），
//! 而是**给用户看**：模型找到一张图、画了一张图、或者指着一份图片文件，
//! 让它出现在对话里，比让模型用文字描述"这是一张蓝色的柱状图"强得多。
//!
//! 工具自己不加载图片 —— 真正的解码和渲染在 UI 侧（`zex-app`）。
//! 这里只做三件事：确认源可用、把路径归一化、把展示意图写进 `meta`。

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{Error, Result, Risk};

/// `show_image` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShowImageArgs {
    /// 本地文件路径（支持 `~`）或 http(s) 图片地址。
    pub source: String,
    /// 一句话说明这是什么图。会显示在图片下方。
    #[serde(default)]
    pub caption: Option<String>,
}

/// 在信息流中展示一张图片。
pub struct ShowImage;

/// 按扩展名判断是不是图片。UI 侧解码时还要再验一次，这里只是早点拦错。
fn is_image_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

#[async_trait]
impl Tool for ShowImage {
    const NAME: &'static str = "show_image";
    const HINT: Option<&'static str> = Some(
        "用户提到图片、或者你找到了一张图想给他看时用它 —— \
         直接把图放进对话，不要用文字描述图里有什么",
    );
    const RISK: Risk = Risk::ReadOnly;
    type Args = ShowImageArgs;

    fn description() -> &'static str {
        "把一个图片展示到对话里，用户能直接看到。\
         支持本地文件路径和 http(s) 图片地址。\
         打开图片地址的页面不算，要传图片本身的 URL（一般以 .png/.jpg/.gif/.webp/.svg 结尾）。\
         展示之后不要再用文字复述图里的内容。"
    }

    async fn call(&self, cx: &dyn ToolCtx, args: ShowImageArgs) -> Result<ToolOutput> {
        let raw = args.source.trim();
        if raw.is_empty() {
            return Err(Error::BadArgs {
                tool: Self::NAME.into(),
                message: "source 不能为空".into(),
            });
        }

        let caption = args
            .caption
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        // 远程图片：这里不下载。下载和缓存由 UI 做 —— 工具里取一遍再交给界面
        // 等于同一张图传两遍，而且模型看不到字节，白花时间。
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Ok(ToolOutput::ok(format!(
                "图片已展示在对话里：{raw}\n用户能直接看到。不要再用文字描述这张图。"
            ))
            .with_meta(serde_json::json!({
                "kind": "image",
                "source": raw,
                "caption": caption,
            })));
        }

        // 本地图片：路径要归一化，UI 侧拿到的必须是绝对路径
        // （相对路径在界面上没法和进程的 cwd 对上）。
        let abs = cx.resolve_path(raw)?;
        if !abs.exists() {
            return Ok(ToolOutput::err(format!("文件不存在：{}", abs.display())));
        }
        let shown = abs.to_string_lossy().to_string();
        if !is_image_path(&shown) {
            return Ok(ToolOutput::err(format!(
                "不是图片文件：{shown}。支持的格式：png / jpg / gif / webp / bmp / svg。"
            )));
        }

        Ok(ToolOutput::ok(format!(
            "图片已展示在对话里：{shown}\n用户能直接看到。不要再用文字描述这张图。"
        ))
        .with_meta(serde_json::json!({
            "kind": "image",
            "source": shown,
            "caption": caption,
        })))
    }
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

    fn args(source: &str) -> ShowImageArgs {
        ShowImageArgs {
            source: source.into(),
            caption: None,
        }
    }

    #[test]
    fn recognises_image_extensions() {
        for p in [
            "a.png", "A.JPG", "b.jpeg", "c.gif", "d.webp", "e.bmp", "f.svg",
        ] {
            assert!(is_image_path(p), "{p} 应该算图片");
        }
        for p in ["a.txt", "b.pdf", "c", "d.png.exe"] {
            assert!(!is_image_path(p), "{p} 不该算图片");
        }
    }

    #[tokio::test]
    async fn rejects_empty_source() {
        let e = ShowImage.call(&Ctx, args("  ")).await.unwrap_err();
        assert!(matches!(e, Error::BadArgs { .. }));
    }

    #[tokio::test]
    async fn remote_url_passes_through() {
        let out = ShowImage
            .call(&Ctx, args("https://example.com/a.png"))
            .await
            .unwrap();
        assert!(!out.is_error);
        // 远程源原样保留，UI 拿它去下载
        let meta = out.meta.unwrap();
        assert_eq!(meta["kind"], "image");
        assert_eq!(meta["source"], "https://example.com/a.png");
        // 工具要明确告诉模型"别再描述这张图了"，否则它会复述一遍
        assert!(out.content.contains("不要再用文字描述"));
    }

    #[tokio::test]
    async fn missing_local_file_is_an_error() {
        let out = ShowImage
            .call(&Ctx, args("/nonexistent/x.png"))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("文件不存在"));
    }

    #[tokio::test]
    async fn non_image_local_file_is_an_error() {
        let f = tempfile::NamedTempFile::new().unwrap();
        let out = ShowImage
            .call(&Ctx, args(&f.path().to_string_lossy()))
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("不是图片文件"));
    }

    #[tokio::test]
    async fn existing_image_is_reported_with_caption() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("shot.png");
        std::fs::write(&p, b"not really a png").unwrap();
        let out = ShowImage
            .call(
                &Ctx,
                ShowImageArgs {
                    source: p.to_string_lossy().to_string(),
                    caption: Some("构建产物截图".into()),
                },
            )
            .await
            .unwrap();
        assert!(!out.is_error);
        let meta = out.meta.unwrap();
        assert_eq!(meta["caption"], "构建产物截图");
        // 本地路径必须是绝对路径：界面侧没法用相对路径。
        // 判据要用 `Path::is_absolute`，不能写死 `/` 开头 ——
        // Windows 上是 `C:\...`，写死 `/` 会让这条断言在那边恒假
        let src = meta["source"].as_str().unwrap();
        assert!(
            std::path::Path::new(src).is_absolute(),
            "source 应是绝对路径，实际 {src}"
        );
    }

    #[test]
    fn risk_is_read_only() {
        assert_eq!(ShowImage::RISK, Risk::ReadOnly);
    }
}
