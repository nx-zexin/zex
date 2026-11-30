//! IM 通道：把 Zex 接到飞书、钉钉这类聊天平台上。
//!
//! # 为什么先抽象再实现
//!
//! 第一个实现是飞书，但飞书不是唯一目标。如果直接写一个 `feishu` 模块，
//! 半年后接钉钉时会出现两种坏结果：要么复制一份改改（两份逻辑各自腐烂），
//! 要么在上层写 `match channel { Feishu => …, DingTalk => … }` ——
//! 那就是抽象漏了，接第三个平台时要改的是**业务代码**。
//!
//! 所以这里的边界是：**渠道差异只允许出现在 [`ImChannel`] 的实现里**。
//! 上层拿到的永远是 [`InboundMessage`] 和 [`Capabilities`]，
//! 它不该知道飞书的消息体长什么样。
//!
//! # 三条设计约束
//!
//! 1. **能力和渠道解耦。** 不要问"你是不是飞书"，要问"你支不支持卡片"
//!    （[`Capabilities`]）。飞书支持、Telegram 不支持，这件事应该由数据
//!    表达，而不是由类型分支表达。
//! 2. **入站消息是规范化的。** 各平台的时间戳、`chat_id`、@ 提及格式
//!    全不一样，在实现里抹平，别漏到上层。
//! 3. **出站先只承诺文本。** 卡片、图片这些是"有能力才做"的增强，
//!    声明在 [`Capabilities`] 里，但接口上不承诺 —— 承诺了就要每个渠道
//!    都实现，那会把后面接新渠道的成本抬到不可接受。

#![forbid(unsafe_code)]
#![warn(missing_docs)]
// 测试代码允许 unwrap/expect：断言失败就该 panic，生产代码里才禁止。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod feishu;

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

/// 渠道种类。
///
/// 只用来**显示**和**序列化**，业务逻辑不许依赖它做分支 ——
/// 需要区分行为时用 [`Capabilities`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    /// 飞书 / Lark。
    Feishu,
}

impl ChannelKind {
    /// 给人看的名字。
    pub fn label(self) -> &'static str {
        match self {
            ChannelKind::Feishu => "飞书",
        }
    }
}

/// 渠道能力。
///
/// 上层用它决定**怎么呈现**：能发卡片就用卡片，不能就退化成纯文本；
/// 能开话题就带话题，不能就平铺。这样一来接新渠道不用改上层。
#[derive(Debug, Clone, Copy)]
pub struct Capabilities {
    /// 支持富文本卡片（带按钮的交互卡）。
    pub cards: bool,
    /// 支持话题/线程，多个讨论可以分叉。
    pub threads: bool,
    /// 支持把一条消息原地编辑掉（流式输出靠它）。
    pub edit: bool,
    /// 支持发图片。
    pub images: bool,
    /// 单条消息的文本上限（字符数）。超了要切段。
    pub max_text: usize,
}

impl Capabilities {
    /// 只有纯文本的最小能力集。新渠道先按这个实现，再逐项打开。
    pub const TEXT_ONLY: Capabilities = Capabilities {
        cards: false,
        threads: false,
        edit: false,
        images: false,
        max_text: 4000,
    };
}

/// 一条进来的消息，已经抹平了平台差异。
#[derive(Debug, Clone)]
pub struct InboundMessage {
    /// 哪个渠道来的。
    pub kind: ChannelKind,
    /// 渠道实例的名字（配置里那份的名字，用来区分同名渠道的多个实例）。
    pub channel: String,
    /// 会话 id。回复时原样带回去。
    pub chat_id: String,
    /// 话题 id（仅当渠道支持话题时有值）。
    pub thread: Option<String>,
    /// 发送者的稳定 id（open_id / user_id），鉴权看它。
    pub user_id: String,
    /// 发送者显示名。只用于展示，**不做鉴权**。
    pub user_name: String,
    /// 会话的显示名（群名、对方昵称）。拿不到就是 `None`。
    ///
    /// 只用于展示。路由一律靠 [`InboundMessage::chat_id`] ——
    /// 名字会改，id 不会。
    pub chat_name: Option<String>,
    /// 消息文本。已经去掉 @机器人 的部分和首尾空白。
    pub text: String,
    /// 是不是群里发的（决定要不要 @ 才回应）。
    pub is_group: bool,
    /// 原始事件，排障时打日志用。不参与业务。
    pub raw: serde_json::Value,
}

/// 连接状态。
#[derive(Debug, Clone)]
pub struct ChannelStatus {
    /// 哪个渠道。
    pub channel: String,
    /// 现在通不通。
    pub online: bool,
    /// 一句话说明。连上了是服务端地址，断了是原因。
    pub detail: String,
}

/// 渠道往上抛的事件。
#[derive(Debug, Clone)]
pub enum ImEvent {
    /// 收到一条消息。
    Message(Box<InboundMessage>),
    /// 连接状态变了。
    Status(ChannelStatus),
}

/// 一个 IM 渠道。
///
/// 实现者负责：把平台的入站事件转成 [`ImEvent`]、把文本发出去、
/// 断线自己重连。上层只做「消息进内核 / 内核结果出渠道」。
pub trait ImChannel: Send + Sync {
    /// 渠道实例名（配置里那份的名字）。
    fn name(&self) -> &str;

    /// 这是哪一类渠道。
    fn kind(&self) -> ChannelKind;

    /// 有什么能力。
    fn capabilities(&self) -> Capabilities;

    /// 跑起来。**同步返回**，内部自己起运行时。
    ///
    /// # 为什么不是 `async fn`
    ///
    /// 这个 trait 的实现要创建 `reqwest::Client`，而它必须在 tokio 上下文里
    /// 初始化。调用方是 gpui 世界（smol executor）—— 在那里 poll 一个
    /// async fn 会直接 panic：
    ///
    /// ```text
    /// there is no reactor running, must be called from the context of a Tokio 1.x runtime
    /// ```
    ///
    /// 所以运行时由**实现自己持有**，调用方只管 fire-and-forget。
    /// 这条约束是踩过一次崩溃之后写下的，别改回 async。
    ///
    /// 实现里必须自己处理重连 —— 上层不重建渠道实例。
    /// 连接状态通过 `events` 推 [`ImEvent::Status`]，上层据此显示。
    fn start(self: Arc<Self>, events: mpsc::Sender<ImEvent>);

    /// 发一条文本。不阻塞调用线程。
    ///
    /// `target` 是这个渠道的**收件地址**：可能是会话（飞书的 `oc_…`），
    /// 也可能是某个人（`ou_…`）。上层的绑定表两种都允许，具体怎么
    /// 发由实现自己按格式判断 —— 让上层去分辨"这是群还是人"
    /// 等于把平台细节漏出去了。
    ///
    /// 取 `Arc<Self>` 而不是 `&self`：要把发送任务扔进自己的运行时，
    /// 需要 `'static` 的所有权。失败通过 `events` 推 [`ImEvent::Status`]
    /// 报出来 —— 只在日志里记一笔的话，用户看到的就是"机器人不吭声"。
    ///
    /// 太长时由实现自己切段（按 [`Capabilities::max_text`]）——
    /// 上层不该关心某个平台单条能发多少字。
    fn send_text(self: Arc<Self>, target: String, text: String);
}

/// 渠道配置。每个平台一个变体。
///
/// 用 enum + tag 而不是 `Box<dyn Any>`：配置要落盘成人能读的 JSON，
/// 用户手改一个字段名就坏了的东西不能进这里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChannelConfig {
    /// 飞书。
    Feishu(feishu::FeishuConfig),
}

impl ChannelConfig {
    /// 这是哪一类渠道。
    pub fn kind(&self) -> ChannelKind {
        match self {
            ChannelConfig::Feishu(_) => ChannelKind::Feishu,
        }
    }
}

/// 按配置造一个渠道实例。
///
/// 接新平台时只需要在这里加一个分支 —— 这是**唯一**允许按种类分支的地方，
/// 因为这是个工厂，它的职责就是这件事。
pub fn build(config: &ChannelConfig) -> Result<Arc<dyn ImChannel>> {
    match config {
        ChannelConfig::Feishu(cfg) => Ok(Arc::new(feishu::FeishuChannel::new(cfg.clone())?)),
    }
}

/// 渠道层的错误。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 配置不完整（缺 app_id 之类）。
    #[error("配置不完整：{0}")]
    Config(String),
    /// 网络或协议错误。
    #[error("通信失败：{0}")]
    Transport(String),
    /// 平台返回了业务错误。
    #[error("平台返回错误：{0}")]
    Remote(String),
}

/// 结果别名。
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrips_through_json() {
        // 配置是要写进 config.json 的，用户也可能手改。
        // 序列化格式一变，老配置就读不出来了
        let cfg = ChannelConfig::Feishu(feishu::FeishuConfig {
            app_id: "cli_xxx".into(),
            app_secret: "secret".into(),
            ..Default::default()
        });
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"kind\":\"feishu\""), "要带种类标签：{json}");
        let back: ChannelConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn building_outside_a_tokio_runtime_works() {
        // 回归：在 gpui 线程里建渠道曾经直接崩溃 ——
        // "there is no reactor running"。reqwest 客户端必须在 tokio
        // 上下文里初始化，而界面线程没有。
        //
        // cargo test 的测试线程天然没有运行时，正好复现这个场景：
        // 实现一旦开始依赖调用方的执行器，这个测试立刻 panic
        let cfg = ChannelConfig::Feishu(feishu::FeishuConfig {
            app_id: "cli_x".into(),
            app_secret: "s".into(),
            ..Default::default()
        });
        let ch = build(&cfg).expect("建渠道不该依赖调用方有没有运行时");
        assert_eq!(ch.name(), "cli_x");
        assert_eq!(ch.kind(), ChannelKind::Feishu);
    }

    #[test]
    fn unknown_kind_is_a_clear_error() {
        // 手改配置写错名，要给能看懂的错误，而不是 "expected value"
        let err = serde_json::from_str::<ChannelConfig>(r#"{"kind":"slack"}"#).unwrap_err();
        assert!(
            err.to_string().contains("slack"),
            "错误里要提到那个认不出的种类：{err}"
        );
    }
}
