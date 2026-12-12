//! 端到端：`update_user_profile` 真的会写进配置文件。
//!
//! 单独成文件是为了**进程隔离**：`ZEX_CONFIG_DIR` 是进程级环境变量，
//! 放在 `src/` 的单测里会污染同进程跑的其他配置测试。
//!
//! 所有场景合写在一个 `#[test]` 里：集成测试文件内的多个用例是**同进程
//! 并行**跑的，各自改 `ZEX_CONFIG_DIR` 等于互相拆台（实测会撞成
//! "No such file or directory"）。顺序执行是本文件能用环境变量的前提。

// 沿用项目里测试代码的惯例：断言失败就该 panic，测试里 unwrap/expect
// 是表达"这里必须成立"最直接的方式。`lib.rs` 里的同名放行写在
// `#![cfg_attr(test, ...)]` 上，管不到 `tests/` 这种独立 crate。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use zex_app::profile_tools::UpdateUserProfile;
use zex_core::tool::ErasedTool;

struct Ctx;

impl zex_core::tool::ToolCtx for Ctx {
    fn cwd(&self) -> &Path {
        Path::new("/tmp")
    }
    fn session_id(&self) -> &zex_core::SessionId {
        static ID: std::sync::OnceLock<zex_core::SessionId> = std::sync::OnceLock::new();
        ID.get_or_init(|| zex_core::SessionId::new("ses_profile_e2e"))
    }
    fn resolve_path(&self, raw: &str) -> zex_core::Result<std::path::PathBuf> {
        Ok(std::path::PathBuf::from(raw))
    }
}

/// 把配置目录指向一个不存在的临时路径。
///
/// 故意**不**创建它：顺带验证工具会自己建目录。
#[allow(unsafe_code)]
fn set_config_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("zex-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // SAFETY: 本文件只有一个测试，且它是这个二进制里唯一读写
    // `ZEX_CONFIG_DIR` 的地方 —— 不存在并发改环境。
    unsafe { std::env::set_var("ZEX_CONFIG_DIR", &dir) };
    dir
}

fn read_profile(dir: &Path) -> String {
    let text = std::fs::read_to_string(dir.join("config.json")).expect("配置文件应存在");
    let cfg: serde_json::Value = serde_json::from_str(&text).expect("应是合法 JSON");
    cfg.get("user_profile")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn profile_tool_roundtrip() {
    let tool = UpdateUserProfile;

    // ── 1. 首次使用：没有配置目录，也要能写出来 ──────────────
    let dir = set_config_dir("roundtrip");
    assert!(!dir.exists(), "起始状态不应有目录");

    let out = tool
        .call_json(
            &Ctx,
            serde_json::json!({ "content": "偏好简洁回复，不要客套" }),
        )
        .await
        .unwrap();
    assert!(!out.is_error, "调用应成功：{}", out.content);
    assert_eq!(read_profile(&dir), "偏好简洁回复，不要客套");

    // ── 2. 再写一条：追加，不覆盖 ────────────────────────────
    tool.call_json(&Ctx, serde_json::json!({ "content": "主用 Rust" }))
        .await
        .unwrap();
    assert_eq!(
        read_profile(&dir),
        "偏好简洁回复，不要客套\n主用 Rust",
        "两条应各占一行"
    );

    // ── 3. 重复内容：文件不该变动 ────────────────────────────
    let before = std::fs::read_to_string(dir.join("config.json")).unwrap();
    let out = tool
        .call_json(&Ctx, serde_json::json!({ "content": "主用 Rust" }))
        .await
        .unwrap();
    let after = std::fs::read_to_string(dir.join("config.json")).unwrap();
    assert_eq!(before, after, "重复写入不该改变文件");
    assert!(out.content.contains("已经在画像里"), "应告知模型没重复添加");

    // ── 4. 重新加载：字段名对不上会静默丢数据 ────────────────
    let cfg = zex_app::config::read_file_config().expect("应能重新读出配置");
    assert_eq!(
        cfg.user_profile.as_deref(),
        Some("偏好简洁回复，不要客套\n主用 Rust")
    );

    // ── 5. 超长条目：拒绝，且不写坏已有内容 ──────────────────
    let long = "字".repeat(500);
    let err = tool
        .call_json(&Ctx, serde_json::json!({ "content": long }))
        .await;
    assert!(err.is_err(), "超长应报错");
    assert_eq!(
        read_profile(&dir),
        "偏好简洁回复，不要客套\n主用 Rust",
        "失败后原内容必须完好"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
