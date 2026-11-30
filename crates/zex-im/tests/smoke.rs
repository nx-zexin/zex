//! 在**没有 tokio 运行时**的线程里建渠道并 start，验证不 panic。

// 测试代码允许 unwrap/expect：断言失败就该 panic。
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[test]
#[ignore = "要连飞书服务器，需手动跑：cargo test -p zex-im --test smoke -- --ignored --nocapture"]
fn start_outside_runtime_does_not_panic() {
    let cfg = zex_im::ChannelConfig::Feishu(zex_im::feishu::FeishuConfig {
        app_id: "cli_invalid".into(),
        app_secret: "invalid".into(),
        allowed_users: vec!["ou_x".into()],
        ..Default::default()
    });
    let ch = zex_im::build(&cfg).expect("建渠道失败");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    // 这就是点击"保存并连接"时发生的事
    ch.start(tx);
    // 等一会儿，让它去连飞书（会失败，但必须是"报错"不是"崩溃"）
    std::thread::sleep(std::time::Duration::from_millis(3000));
    let ev = rx.blocking_recv();
    println!("首个事件: {ev:?}");
    assert!(ev.is_some(), "至少要有一条状态事件");
}
