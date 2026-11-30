//! 飞书渠道。
//!
//! # 为什么用长连接而不是 Webhook
//!
//! Webhook 要一个公网地址，意味着域名、备案、内网穿透三选一。
//! 长连接是**客户端主动连出去**的，什么都不需要配 —— 这是 Zex 这种
//! 跑在用户自己电脑上的程序唯一现实的选择。
//!
//! 代价是飞书侧要选「使用长连接接收事件」，且只支持企业自建应用。
//!
//! # 协议两段
//!
//! 1. `POST /callback/ws/endpoint`（带 AppID/AppSecret）换一个 wss 地址；
//! 2. 连上之后收 protobuf 帧，数据帧的载荷是 JSON 事件。
//!
//! 第 1 步每次重连都要重做 —— 地址不是长期有效的。

mod frame;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::{SinkExt, StreamExt};
use prost::Message as _;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use frame::Frame;

use crate::{Capabilities, ChannelKind, Error, ImChannel, ImEvent, InboundMessage, Result};

/// 默认开放平台域名。国际版 Lark 换成 `open.larksuite.com`。
const DEFAULT_DOMAIN: &str = "https://open.feishu.cn";

/// 飞书渠道配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeishuConfig {
    /// 应用 App ID（`cli_` 开头）。
    pub app_id: String,
    /// 应用 App Secret。
    pub app_secret: String,
    /// 允许操作的用户 open_id。
    ///
    /// **空表示谁都不许用**，不是"谁都可以"。这是个有意图的选择：
    /// 机器人被拉进群之后，群里任何人都能对它说话；默认放行等于
    /// 把电脑的控制权交给不认识的人。新用户第一次发消息时，
    /// 程序会在日志和界面里显示他的 open_id，用户自己加进来。
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// 开放平台域名。留空用飞书公有云。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// 群里要不要 @ 机器人才回应。
    ///
    /// 默认要。群里别人聊自己的事，机器人插嘴是最讨厌的行为。
    #[serde(default = "default_true")]
    pub require_mention_in_group: bool,
    /// 群 → 会话的绑定：`chat_id -> session_id`。
    ///
    /// 一个群绑一个会话，绑了之后两边就是**同一段对话**：
    ///
    /// - 飞书里说的话进这个会话；
    /// - 这个会话在 PC 上说的话，也会发到这个群。
    ///
    /// 不绑的群仍然能用，只是各自走 `im-<chat_id>` 的独立会话
    /// （手机说什么就是什么，PC 上看不到）。
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub bindings: std::collections::BTreeMap<String, String>,
}

fn default_true() -> bool {
    true
}

impl Default for FeishuConfig {
    fn default() -> Self {
        FeishuConfig {
            app_id: String::new(),
            app_secret: String::new(),
            allowed_users: Vec::new(),
            domain: None,
            require_mention_in_group: true,
            bindings: std::collections::BTreeMap::new(),
        }
    }
}

impl FeishuConfig {
    /// 配置是否够用。
    pub fn validate(&self) -> Result<()> {
        if self.app_id.trim().is_empty() {
            return Err(Error::Config("缺少 App ID".into()));
        }
        if self.app_secret.trim().is_empty() {
            return Err(Error::Config("缺少 App Secret".into()));
        }
        Ok(())
    }

    fn base(&self) -> &str {
        self.domain
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or(DEFAULT_DOMAIN)
            .trim_end_matches('/')
    }
}

/// 渠道专用的 tokio 运行时。
///
/// 不跟内核共用一个：内核那个 runtime 的 handle 没有暴露到 UI 层，
/// 而渠道**必须**有自己的 tokio 上下文才能建 `reqwest::Client`。
///
/// 用全局 + `OnceLock` 而不是让每个渠道各持一个 `Runtime`：
/// `Runtime` 在 drop 时会阻塞等待所有任务结束，而长连接任务永远不会
/// 自己结束 —— 退出时就会卡死。全局的活到进程结束，由操作系统回收。
fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RT.get_or_init(|| {
        match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("zex-im")
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => panic!("无法创建 IM 运行时：{e}"),
        }
    })
}

/// 装一次进程级 crypto provider。
///
/// rustls 0.23 不再自己挑后端，第一次 TLS 握手时找不到就 panic：
///
/// ```text
/// Could not automatically determine the process-level CryptoProvider
/// ```
///
/// 正常情况它会从 cargo feature 自动推断，但**只走 tungstenite 这条路径时
/// 推断不出来** —— reqwest 自己显式传了 provider，所以以前从没暴露过。
/// 长连接是纯 WebSocket，正好踩上。
fn ensure_crypto() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // 已经装过就返回 Err，不是错误；两个后端都被启用时也靠这里定死一个
        if rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .is_err()
        {
            tracing::debug!("crypto provider 已安装，跳过");
        }
    });
}

/// 建 HTTP 客户端。
///
/// `reqwest::Client` 必须在 tokio 上下文里初始化 —— 这是那个崩溃的根源。
/// 但反过来，**已经在** tokio 上下文里时不能再 `block_on`（会报
/// "Cannot start a runtime from within a runtime"），所以两条路都要走通。
fn build_http() -> Result<reqwest::Client> {
    let make = || {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
    };
    let built = if tokio::runtime::Handle::try_current().is_ok() {
        make()
    } else {
        runtime().block_on(async { make() })
    };
    built.map_err(|e| Error::Transport(format!("无法创建 HTTP 客户端：{e}")))
}

/// 飞书渠道。
pub struct FeishuChannel {
    cfg: FeishuConfig,
    http: reqwest::Client,
    /// 缓存的 tenant_access_token。有效期内复用，过期前主动换。
    token: Mutex<Option<(String, Instant)>>,
    /// 已经处理过的事件 id，用来挡重推。
    seen: Mutex<VecDeque<String>>,
    /// 事件通道。`start` 时填上，发消息失败要往这里报。
    events: Mutex<Option<mpsc::Sender<ImEvent>>>,
    /// chat_id → 群名。查过一次就记住，别每条消息都打一次 API。
    chat_names: Mutex<std::collections::HashMap<String, Option<String>>>,
}

/// 记住多少条事件 id 用来去重。
///
/// 飞书的重推窗口是分钟级，几百条足够；再多只是白占内存。
const SEEN_CAPACITY: usize = 512;

/// 拿锁，被毒化也照样用。
///
/// 这几处护的都是"丢了能重建"的缓存（token、去重表）。为了让一次
/// 无关的 panic 不把整条长连接拖死，这里不传播毒化 ——
/// 报个日志继续用，比直接断线对用户好。
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(poisoned) => {
            tracing::warn!("锁被毒化，沿用内部状态继续");
            poisoned.into_inner()
        }
    }
}

/// token 提前多久换新的。
const TOKEN_MARGIN: Duration = Duration::from_secs(300);

impl FeishuChannel {
    /// 新建。配置不完整会直接报错，而不是等到连的时候才发现。
    pub fn new(cfg: FeishuConfig) -> Result<Self> {
        cfg.validate()?;
        // 必须在任何 TLS 之前
        ensure_crypto();
        let http = build_http()?;
        Ok(FeishuChannel {
            cfg,
            http,
            token: Mutex::new(None),
            seen: Mutex::new(VecDeque::new()),
            events: Mutex::new(None),
            chat_names: Mutex::new(std::collections::HashMap::new()),
        })
    }

    /// 这个事件处理过没有。没处理过就记下来并返回 `false`。
    fn already_seen(&self, id: &str) -> bool {
        let mut seen = lock(&self.seen);
        if seen.iter().any(|s| s == id) {
            return true;
        }
        if seen.len() >= SEEN_CAPACITY {
            seen.pop_front();
        }
        seen.push_back(id.to_string());
        false
    }

    /// 拿 tenant_access_token（带缓存）。
    async fn token(&self) -> Result<String> {
        {
            let guard = lock(&self.token);
            if let Some((tok, expires)) = guard.as_ref() {
                if Instant::now() + TOKEN_MARGIN < *expires {
                    return Ok(tok.clone());
                }
            }
        }

        let url = format!(
            "{}/open-apis/auth/v3/tenant_access_token/internal",
            self.cfg.base()
        );
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "app_id": self.cfg.app_id,
                "app_secret": self.cfg.app_secret,
            }))
            .send()
            .await
            .map_err(|e| Error::Transport(format!("取 token 失败：{e}")))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Transport(format!("取 token 的回包读不出来：{e}")))?;

        let code = body
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("msg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未知错误");
            // 凭证错是最常见的失败，把话说清楚，别让用户去猜
            return Err(Error::Remote(format!(
                "App ID / Secret 可能不正确（code={code}）：{msg}"
            )));
        }

        let tok = body
            .get("tenant_access_token")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| Error::Remote("回包里没有 tenant_access_token".into()))?
            .to_string();
        let ttl = body
            .get("expire")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(7200);

        let mut guard = lock(&self.token);
        *guard = Some((tok.clone(), Instant::now() + Duration::from_secs(ttl)));
        Ok(tok)
    }

    /// 换长连接地址。
    async fn ws_endpoint(&self) -> Result<String> {
        let url = format!("{}/callback/ws/endpoint", self.cfg.base());
        let resp = self
            .http
            .post(&url)
            .json(&serde_json::json!({
                "AppID": self.cfg.app_id,
                "AppSecret": self.cfg.app_secret,
            }))
            .send()
            .await
            .map_err(|e| Error::Transport(format!("取长连接地址失败：{e}")))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Transport(format!("长连接地址的回包读不出来：{e}")))?;

        let code = body
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("msg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未知错误");
            return Err(Error::Remote(format!(
                "建立长连接被拒（code={code}）：{msg}。\
                 请确认应用已开启「使用长连接接收事件」，且只支持企业自建应用"
            )));
        }
        body.pointer("/data/URL")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| Error::Remote("回包里没有长连接地址".into()))
    }

    /// 把一个事件信封解析成入站消息。不是用户消息就返回 `None`。
    fn parse_event(&self, raw: &serde_json::Value) -> Option<InboundMessage> {
        let event_type = raw.pointer("/header/event_type")?.as_str()?;
        if event_type != "im.message.receive_v1" {
            return None;
        }

        let event = raw.get("event")?;
        let message = event.get("message")?;

        // 只处理文本。图片/文件/富文本等后续再说 —— 猜错了就是给模型
        // 喂一段 JSON 垃圾
        let msg_type = message.get("message_type")?.as_str()?;
        if msg_type != "text" {
            tracing::debug!(msg_type, "忽略非文本消息");
            return None;
        }

        // content 是**字符串**，里面再套一层 JSON
        let content = message.get("content")?.as_str()?;
        let parsed: serde_json::Value = serde_json::from_str(content).ok()?;
        let text = parsed.get("text")?.as_str()?.to_string();

        let sender_id = event
            .pointer("/sender/sender_id/open_id")?
            .as_str()?
            .to_string();

        let chat_id = message.get("chat_id")?.as_str()?.to_string();
        let is_group =
            message.get("chat_type").and_then(serde_json::Value::as_str) == Some("group");

        // 群消息里把 @机器人 的占位符去掉，否则模型会看到一串 @_user_1
        let mut cleaned = text.clone();
        if let Some(mentions) = message
            .get("mentions")
            .and_then(serde_json::Value::as_array)
        {
            for m in mentions {
                if let Some(key) = m.get("key").and_then(serde_json::Value::as_str) {
                    cleaned = cleaned.replace(key, "");
                }
            }
        }
        let cleaned = cleaned.trim().to_string();

        if cleaned.is_empty() {
            return None;
        }

        Some(InboundMessage {
            kind: ChannelKind::Feishu,
            channel: self.cfg.app_id.clone(),
            chat_id,
            thread: None,
            user_id: sender_id,
            user_name: String::new(),
            // 群名要另发一次 API，这里先留空，调用方补上
            chat_name: None,
            text: cleaned,
            is_group,
            raw: raw.clone(),
        })
    }

    /// 查群/会话的显示名。
    ///
    /// 只是为了让会话标题能认人（`飞书 · Manjaro管家` 比
    /// `飞书 · 8e8fe2` 好认太多）。查不到就返回 `None`，绝不因此
    /// 影响消息本身 —— 少一个 `im:chat:readonly` 权限不该让整个
    /// 通道不可用。
    async fn chat_name(&self, chat_id: &str) -> Option<String> {
        if let Some(hit) = lock(&self.chat_names).get(chat_id) {
            return hit.clone();
        }

        let name = async {
            let token = self.token().await.ok()?;
            let url = format!("{}/open-apis/im/v1/chats/{chat_id}", self.cfg.base());
            let resp = self.http.get(&url).bearer_auth(token).send().await.ok()?;
            let body: serde_json::Value = resp.json().await.ok()?;
            if body.get("code").and_then(serde_json::Value::as_i64) != Some(0) {
                return None;
            }
            body.pointer("/data/name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
        }
        .await;

        // 查不到也记下来：没权限的话每次消息都白打一次 API
        lock(&self.chat_names).insert(chat_id.to_string(), name.clone());
        name
    }

    /// 这个用户允许操作吗。
    fn allowed(&self, user_id: &str) -> bool {
        self.cfg.allowed_users.iter().any(|u| u.trim() == user_id)
    }

    /// 发一条文本。
    async fn post_text(&self, target: &str, text: &str) -> Result<()> {
        let token = self.token().await?;
        // 收件人可以是"会话"也可以是"某个人"，飞书用**不同的 id 类型**区分：
        //   oc_… = chat_id（群聊、单聊会话）
        //   ou_… = open_id（用户）
        // 写死成 chat_id 的话，绑到某个人的会话永远发不出去。
        let id_type = if target.starts_with("ou_") {
            "open_id"
        } else {
            "chat_id"
        };
        let url = format!(
            "{}/open-apis/im/v1/messages?receive_id_type={id_type}",
            self.cfg.base()
        );
        // content 必须是**字符串化的 JSON**，这是飞书的格式要求
        let content = serde_json::json!({ "text": text }).to_string();
        let resp = self
            .http
            .post(&url)
            .bearer_auth(token)
            .json(&serde_json::json!({
                "receive_id": target,
                "msg_type": "text",
                "content": content,
            }))
            .send()
            .await
            .map_err(|e| Error::Transport(format!("发消息失败：{e}")))?;

        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Transport(format!("发消息的回包读不出来：{e}")))?;
        let code = body
            .get("code")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(-1);
        if code != 0 {
            let msg = body
                .get("msg")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("未知错误");
            return Err(Error::Remote(format!("发消息被拒（code={code}）：{msg}")));
        }
        Ok(())
    }
}

impl ImChannel for FeishuChannel {
    fn name(&self) -> &str {
        &self.cfg.app_id
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::Feishu
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // 卡片能做，但这一版还没实现 —— 声明成 false 会让上层
            // 走纯文本路径，那是现在确实能工作的东西
            cards: false,
            threads: false,
            edit: false,
            images: false,
            // 飞书的文本消息上限是 30KB，按字符数保守取 4000
            max_text: 4000,
        }
    }

    fn start(self: Arc<Self>, events: mpsc::Sender<ImEvent>) {
        // 记下事件通道：发消息失败要往上报，否则用户只觉得"机器人不吭声"
        *lock(&self.events) = Some(events.clone());
        runtime().spawn(async move {
            self.run_loop(events).await;
        });
    }

    fn send_text(self: Arc<Self>, chat_id: String, text: String) {
        runtime().spawn(async move {
            if let Err(e) = self.send_chunked(&chat_id, &text).await {
                tracing::warn!(error = %e, "发消息失败");
                let st = crate::ChannelStatus {
                    channel: self.cfg.app_id.clone(),
                    online: !matches!(e, Error::Transport(_)),
                    detail: format!("发消息失败：{e}"),
                };
                let sender = lock(&self.events).clone();
                if let Some(tx) = sender {
                    let _ = tx.send(ImEvent::Status(st)).await;
                }
            }
        });
    }
}

impl FeishuChannel {
    /// 长连接主循环，自带重连退避。
    async fn run_loop(self: Arc<Self>, events: mpsc::Sender<ImEvent>) {
        let mut backoff = 1u64;
        loop {
            let status = |online: bool, detail: String| {
                ImEvent::Status(crate::ChannelStatus {
                    channel: self.cfg.app_id.clone(),
                    online,
                    detail,
                })
            };

            match self.connect_once(&events).await {
                Ok(()) => {
                    // 正常断开（服务端关连接）：马上重连，不用退避
                    tracing::info!("飞书长连接断开，重连中");
                    let _ = events
                        .send(status(false, "连接已断开，正在重连".into()))
                        .await;
                    backoff = 1;
                }
                Err(e) => {
                    tracing::warn!(error = %e, backoff, "飞书长连接出错");
                    let _ = events.send(status(false, e.to_string())).await;
                    backoff = (backoff * 2).min(120);
                }
            }

            // 被主动停止时不该睡完整个退避
            tokio::time::sleep(Duration::from_secs(backoff)).await;
        }
    }

    /// 按平台的单条上限切段后逐条发出去。
    async fn send_chunked(&self, chat_id: &str, text: &str) -> Result<()> {
        // 超长就切段：飞书会直接拒掉超限的整条消息，
        // 用户看到的是"没反应"，很难查
        let max = self.capabilities().max_text;
        let mut rest = text;
        while !rest.is_empty() {
            let (chunk, tail) = if rest.chars().count() <= max {
                (rest, "")
            } else {
                // 按字符边界切，不能按字节 —— 中文会切出乱码
                let idx = rest
                    .char_indices()
                    .nth(max)
                    .map(|(i, _)| i)
                    .unwrap_or(rest.len());
                (&rest[..idx], &rest[idx..])
            };
            self.post_text(chat_id, chunk).await?;
            rest = tail;
        }
        Ok(())
    }
}

impl FeishuChannel {
    /// 连一次，直到断开。
    async fn connect_once(&self, events: &mpsc::Sender<ImEvent>) -> Result<()> {
        let url = self.ws_endpoint().await?;
        tracing::info!(%url, "飞书长连接建立中");

        let (stream, _) = tokio_tungstenite::connect_async(&url)
            .await
            .map_err(|e| Error::Transport(format!("连不上长连接地址：{e}")))?;
        let (mut sink, mut source) = stream.split();
        // 这条是"真的连上了"，和上面那条"建立中"要能分开看 ——
        // 排查时最常见的问题是卡在建连阶段（TLS、代理、防火墙）
        tracing::info!("飞书长连接已建立，可以收消息了");

        let _ = events
            .send(ImEvent::Status(crate::ChannelStatus {
                channel: self.cfg.app_id.clone(),
                online: true,
                detail: "已连接".into(),
            }))
            .await;

        while let Some(msg) = source.next().await {
            match msg {
                Ok(WsMessage::Binary(data)) => {
                    let frame = match Frame::decode(data.as_ref()) {
                        Ok(f) => f,
                        Err(e) => {
                            tracing::debug!(error = %e, len = data.len(), "帧解码失败，跳过");
                            continue;
                        }
                    };
                    if !frame.is_data() {
                        continue;
                    }

                    // 先 ACK 再处理：处理慢一点（模型要跑几秒）就会
                    // 触发飞书的 3 秒超时重推，同一条消息会进内核两遍
                    if let Err(e) = sink
                        .send(WsMessage::Binary(frame.ack().encode_to_vec().into()))
                        .await
                    {
                        tracing::warn!(error = %e, "回 ACK 失败");
                    }

                    let Some(text) = frame.payload_text() else {
                        continue;
                    };
                    let raw: serde_json::Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(e) => {
                            tracing::debug!(error = %e, "载荷不是 JSON，跳过");
                            continue;
                        }
                    };

                    // 事件 id 去重：重推 + 我们自己的重连都可能送同一条
                    if let Some(id) = raw.pointer("/header/event_id").and_then(|v| v.as_str()) {
                        if self.already_seen(id) {
                            tracing::debug!(event_id = id, "重复事件，忽略");
                            continue;
                        }
                    }

                    let Some(mut msg) = self.parse_event(&raw) else {
                        continue;
                    };
                    // 补上群名。放在 ACL 判定之前：拒绝提示里也该能
                    // 看出是哪个群在说话
                    msg.chat_name = self.chat_name(&msg.chat_id).await;

                    if !self.allowed(&msg.user_id) {
                        // 第一次见到这个人，把他的 id 报出来，用户才知道该往
                        // 白名单里填什么。这条提示本身也要发回去，否则对方
                        // 只会看到机器人"不搭理人"
                        tracing::info!(
                            open_id = %msg.user_id,
                            chat_id = %msg.chat_id,
                            "收到未授权用户的消息"
                        );
                        let hint = format!(
                            "你还没有被授权使用这个助理。\n\
                             请把下面这行加入 Zex 设置 → 飞书 → 允许的用户：\n\n{}",
                            msg.user_id
                        );
                        if let Err(e) = self.post_text(&msg.chat_id, &hint).await {
                            tracing::warn!(error = %e, "发授权提示失败");
                        }
                        continue;
                    }

                    if events.send(ImEvent::Message(Box::new(msg))).await.is_err() {
                        // 接收端没了（程序在退出），不必再收
                        return Ok(());
                    }
                }
                Ok(WsMessage::Ping(data)) => {
                    let _ = sink.send(WsMessage::Pong(data)).await;
                }
                Ok(WsMessage::Close(_)) => return Ok(()),
                Err(e) => return Err(Error::Transport(format!("长连接出错：{e}"))),
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel() -> FeishuChannel {
        FeishuChannel::new(FeishuConfig {
            app_id: "cli_test".into(),
            app_secret: "s".into(),
            allowed_users: vec!["ou_ok".into()],
            ..Default::default()
        })
        .unwrap()
    }

    fn event(text: &str) -> serde_json::Value {
        serde_json::json!({
            "schema": "2.0",
            "header": { "event_id": "ev_1", "event_type": "im.message.receive_v1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_ok" } },
                "message": {
                    "chat_id": "oc_1",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": serde_json::json!({ "text": text }).to_string()
                }
            }
        })
    }

    #[test]
    fn parses_a_text_message() {
        let c = channel();
        let msg = c.parse_event(&event("你好")).expect("应该解析出来");
        assert_eq!(msg.text, "你好");
        assert_eq!(msg.chat_id, "oc_1");
        assert_eq!(msg.user_id, "ou_ok");
        assert!(!msg.is_group);
        assert_eq!(msg.kind, ChannelKind::Feishu);
    }

    #[test]
    fn strips_mention_placeholders() {
        // 群里 @机器人 会被飞书替换成 @_user_1，不去掉模型会看到垃圾
        let c = channel();
        let mut e = event("@_user_1 帮我看看磁盘");
        e["event"]["message"]["mentions"] = serde_json::json!([{ "key": "@_user_1" }]);
        let msg = c.parse_event(&e).unwrap();
        assert_eq!(msg.text, "帮我看看磁盘");
    }

    #[test]
    fn ignores_non_text_and_other_events() {
        let c = channel();
        let mut e = event("x");
        e["event"]["message"]["message_type"] = serde_json::json!("image");
        assert!(c.parse_event(&e).is_none(), "图片消息这版不处理");

        let mut e2 = event("x");
        e2["header"]["event_type"] = serde_json::json!("im.chat.updated_v1");
        assert!(c.parse_event(&e2).is_none(), "别的类型事件要忽略");
    }

    #[test]
    fn empty_after_stripping_is_ignored() {
        let c = channel();
        let mut e = event("@_user_1");
        e["event"]["message"]["mentions"] = serde_json::json!([{ "key": "@_user_1" }]);
        assert!(c.parse_event(&e).is_none(), "只剩 @ 的消息不该进内核");
    }

    #[test]
    fn allowlist_defaults_to_nobody() {
        // 空名单 = 谁都不许，不是谁都可以。这是安全默认值
        let c = FeishuChannel::new(FeishuConfig {
            app_id: "a".into(),
            app_secret: "b".into(),
            ..Default::default()
        })
        .unwrap();
        assert!(!c.allowed("ou_anyone"));
    }

    #[test]
    fn allowlist_matches_exactly() {
        let c = channel();
        assert!(c.allowed("ou_ok"));
        assert!(!c.allowed("ou_other"));
        // 前缀相同不该放行
        assert!(!c.allowed("ou_o"));
    }

    #[test]
    fn duplicate_events_are_dropped_once() {
        let c = channel();
        assert!(!c.already_seen("ev_1"), "第一次见");
        assert!(c.already_seen("ev_1"), "第二次要挡住");
        assert!(!c.already_seen("ev_2"));
    }

    #[test]
    fn tls_provider_is_available() {
        // 回归：长连接第一次握手时 rustls 找不到 crypto provider 会直接 panic
        // （"Could not automatically determine the process-level CryptoProvider"）。
        // 这里不联网，只要求能建出一个 ClientConfig —— 没有 provider 就 panic
        ensure_crypto();
        let _ = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
    }

    #[test]
    fn validation_names_the_missing_field() {
        let Err(err) = FeishuChannel::new(FeishuConfig::default()) else {
            panic!("缺 App ID 却建成功了");
        };
        assert!(err.to_string().contains("App ID"), "实际：{err}");
    }

    #[test]
    fn long_text_is_split_on_char_boundaries() {
        // 按字节切中文会切出乱码；这里只验证"不 panic 且不丢字"
        let c = channel();
        let text = "中".repeat(9000);
        let max = c.capabilities().max_text;
        let mut pieces = Vec::new();
        let mut rest: &str = &text;
        while !rest.is_empty() {
            let (chunk, tail) = if rest.chars().count() <= max {
                (rest, "")
            } else {
                let idx = rest.char_indices().nth(max).map(|(i, _)| i).unwrap();
                (&rest[..idx], &rest[idx..])
            };
            pieces.push(chunk);
            rest = tail;
        }
        assert_eq!(pieces.len(), 3);
        assert_eq!(pieces.concat(), text);
    }
}
