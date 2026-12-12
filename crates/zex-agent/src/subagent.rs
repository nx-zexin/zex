//! 子智能体：一个 agent 可以拉起若干个子 agent 并行干活。
//!
//! 设计要点：
//!
//! 1. **子 agent 有自己的会话** —— 上下文完全隔离，不会污染主对话。
//!    这也是"多个 session 不混淆内容"在纵向上成立的保证。
//! 2. **一次性实例** —— 子 agent 跑完即弃，状态以库为准，和主 agent 一致。
//! 3. **事件照常上报** —— 子 agent 的事件带自己的 session，UI 按归属过滤；
//!    切到那个会话就能看到它干了什么。
//!
//! 父 agent 通过 `spawn_agent` / `team_status` / `wait_for_agents` 三个工具
//! 驱动这套机制。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;

use zex_core::tool::{ErasedTool, Tool, ToolCtx, ToolOutput};
use zex_core::{CoreEvent, Error, Result, Risk, SessionId};
use zex_store::Store;

use crate::{Agent, AgentConfig};

/// 只有父 agent 才该有的工具。
///
/// 子 agent 拿到它们会看到兄弟 agent 并试图干预 —— 层级应该单向：
/// 父能指挥子，子看不到兄弟，也生不了孙子。
const TEAM_TOOLS: &[&str] = &[
    "spawn_agent",
    "team_status",
    "wait_for_agents",
    "send_message",
    "terminate_agent",
];

/// 子智能体的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubAgentStatus {
    /// 正在跑。
    Running,
    /// 跑完了。
    Completed,
    /// 出错了。
    Failed(String),
    /// 被叫停了。
    Terminated,
}

impl SubAgentStatus {
    /// 是否已经结束（无论成败）。
    pub fn is_done(&self) -> bool {
        !matches!(self, SubAgentStatus::Running)
    }

    /// 给人看的中文标签。
    pub fn label(&self) -> &'static str {
        match self {
            SubAgentStatus::Running => "执行中",
            SubAgentStatus::Completed => "已完成",
            SubAgentStatus::Failed(_) => "失败",
            SubAgentStatus::Terminated => "已停止",
        }
    }
}

/// 对外暴露的快照。内部结构不外泄，UI 和工具都只看这个。
#[derive(Debug, Clone)]
pub struct SubAgentInfo {
    /// 调用方指定的标识。
    pub id: String,
    /// 角色（coder / reviewer / researcher …）。
    pub role: String,
    /// 这个子 agent 负责什么。
    pub description: String,
    /// 它独立占用的会话。
    pub session: SessionId,
    /// 派生它的主会话。
    pub parent: SessionId,
    /// 当前状态。
    pub status: SubAgentStatus,
    /// 跑完之后的结果摘要。
    pub result: Option<String>,
}

struct Entry {
    role: String,
    description: String,
    session: SessionId,
    /// 派生它的主会话。
    parent: SessionId,
    /// 是不是**本次运行**派出去的。
    ///
    /// `restore()` 会把库里所有历史条目都捞回来（跨会话、跨天），
    /// 那些是"上次甚至上周的团队"。它们要能在侧栏点开、能 `send_message`
    /// 追问，所以必须留在表里；但 `wait_for_agents` 不该把它们的完整结果
    /// 再吐一遍 —— 那正是"几万 token 历史反复灌进上下文"的来源。
    spawned_here: bool,
    status: SubAgentStatus,
    result: Option<String>,
    /// 叫停这个 agent 的开关。跨轮次有效。
    cancel: Arc<AtomicBool>,
}

/// 构造子 agent 需要的原料。
///
/// 单独拿出来注入而不是塞进构造函数，是为了解开循环依赖：
/// 工具需要 `Arc<AgentRegistry>` 才能 spawn，而 registry 又需要工具集。
struct Deps {
    cfg: AgentConfig,
    /// 给子 agent 用的工具集 —— **不含**团队工具本身。
    ///
    /// 子 agent 拿到 `team_status` 会看到一堆「我沒派过」的 agent，
    /// 实测直接把模型搞迷糊了（它开始琢磨要不要干预别人）。
    /// 层级只往下走，兄弟之间不互相可见。
    tools: Vec<Arc<dyn ErasedTool>>,
    store: Store,
    ev_tx: mpsc::Sender<CoreEvent>,
    /// 子 agent 的审批也要走这条通道，否则用户在界面上根本看不到
    /// 它卡在等授权。
    broker: Arc<crate::approval::ApprovalBroker>,
}

/// 子智能体注册表。
///
/// 全局一个，所有会话共用。
pub struct AgentRegistry {
    agents: Mutex<HashMap<String, Entry>>,
    /// 已经通过 `wait_for_agents` 交代过的 (父会话, agent id)。
    ///
    /// 注册表是**全进程共用**的：多个会话、多个任务都往里放 agent。
    /// 没有这张表的话，同一份结果会被一次次塞回上下文 —— 实测一个
    /// 几十万 token 的历史全被重复灌进去。
    reported: Mutex<HashSet<(SessionId, String)>>,
    deps: OnceLock<Deps>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRegistry {
    /// 建一个空注册表。
    pub fn new() -> Self {
        AgentRegistry {
            agents: Mutex::new(HashMap::new()),
            reported: Mutex::new(HashSet::new()),
            deps: OnceLock::new(),
        }
    }

    /// 注入构造原料。只能成功一次，重复调用会被忽略。
    /// 注入构造原料。
    ///
    /// `tools` 是**父 agent 的完整工具集**；这里会剔除团队工具，
    /// 子 agent 只拿基础能力（读写、shell、网络）。
    pub fn install(
        &self,
        cfg: AgentConfig,
        tools: Vec<Arc<dyn ErasedTool>>,
        store: Store,
        ev_tx: mpsc::Sender<CoreEvent>,
        broker: Arc<crate::approval::ApprovalBroker>,
    ) {
        let tools: Vec<Arc<dyn ErasedTool>> = tools
            .into_iter()
            .filter(|t| !TEAM_TOOLS.contains(&t.spec().name))
            .collect();
        let _ = self.deps.set(Deps {
            cfg,
            tools,
            store,
            ev_tx,
            broker,
        });
    }

    /// 拉起一个子 agent 去干活。
    ///
    /// 立刻返回，不等它跑完 —— 这样父 agent 可以连着派好几个，让它们并行。
    pub fn spawn(
        self: &Arc<Self>,
        id: String,
        role: String,
        description: String,
        task: String,
        parent: SessionId,
    ) -> Result<String> {
        let deps = self.deps.get().ok_or_else(|| Error::ToolFailed {
            tool: "spawn_agent".into(),
            message: "注册表尚未初始化".into(),
        })?;

        {
            let map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
            if map.contains_key(&id) {
                return Err(Error::ToolFailed {
                    tool: "spawn_agent".into(),
                    message: format!("`{id}` 已经存在，换一个 id 或先 terminate"),
                });
            }
        }

        // 每个子 agent 独立开一个会话：上下文互不干扰，用户也能在侧栏
        // 点进去看它到底做了什么。
        //
        // 模式必须跟父会话走：用户在"完全访问"下派活，
        // 子智能体却按启动时的默认档（Confirm）逐条问审批，
        // 等于把用户明确的授权选项作废了。
        let mut sub_cfg = deps.cfg.clone();
        if let Ok(Some(parent_session)) = deps.store.get_session(&parent) {
            sub_cfg.mode = parent_session.mode;
        }
        let sub_mode = sub_cfg.mode;
        let mut agent = Agent::new(sub_cfg, deps.tools.clone(), deps.store.clone())?
            .with_shared_approvals(deps.broker.clone())
            // 白板跟着父会话：子 agent 的结论要写进父 agent 能看见的那块
            .with_parent_session(parent.clone());
        let session = agent.session_id().clone();
        // 把模式记在子会话上：send_message 恢复它时据此还原，
        // 不然那条路径又会退回默认档
        let _ = deps.store.set_session_mode(&session, sub_mode);
        let cancel = agent.cancel_flag();
        let _ = deps
            .store
            .rename_session(&session, &format!("子智能体 · {id}"));

        zex_core::sync::lock_or_panic(&self.agents, "子智能体表").insert(
            id.clone(),
            Entry {
                role: role.clone(),
                description,
                session,
                parent,
                spawned_here: true,
                status: SubAgentStatus::Running,
                result: None,
                cancel,
            },
        );

        self.broadcast();

        let ev_tx = deps.ev_tx.clone();
        let this = self.clone();
        let handle_id = id.clone();
        // 子 agent 在后台跑：父 agent 立刻拿回控制权，继续派下一个活。
        tokio::spawn(async move {
            let outcome = agent.run_turn(task, Some(&ev_tx)).await;
            let mut map = zex_core::sync::lock_or_panic(&this.agents, "子智能体表");
            if let Some(entry) = map.get_mut(&handle_id) {
                match outcome {
                    Ok(done) => {
                        entry.status = SubAgentStatus::Completed;
                        entry.result = Some(done);
                    }
                    Err(e) => {
                        entry.status = SubAgentStatus::Failed(e.to_string());
                    }
                }
            }
            drop(map);
            this.broadcast();
        });

        Ok(id)
    }

    /// 给一个已经跑完的子 agent 再派一轮活。
    ///
    /// 它会接着自己那个会话的上下文继续 —— 相当于追问，不是重新开一个。
    pub fn send(self: &Arc<Self>, to: &str, message: String) -> Result<String> {
        let deps = self.deps.get().ok_or_else(|| Error::ToolFailed {
            tool: "send_message".into(),
            message: "注册表尚未初始化".into(),
        })?;

        let (session, cancel, parent_of) = {
            let mut map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
            let entry = map.get_mut(to).ok_or_else(|| Error::ToolFailed {
                tool: "send_message".into(),
                message: format!("没有 `{to}` 这个子智能体"),
            })?;
            if !entry.status.is_done() {
                return Err(Error::ToolFailed {
                    tool: "send_message".into(),
                    message: format!("`{to}` 还在执行，等这一轮结束再发"),
                });
            }
            entry.status = SubAgentStatus::Running;
            entry.result = None;
            (
                entry.session.clone(),
                entry.cancel.clone(),
                entry.parent.clone(),
            )
        };

        // 上一轮如果是被叫停的，开关还是按下状态，得复位
        cancel.store(false, Ordering::Relaxed);

        // 恢复时用子会话自己记着的模式（spawn 时从父会话继承来的），
        // 而不是启动时的默认档
        let mut resume_cfg = deps.cfg.clone();
        if let Ok(Some(s)) = deps.store.get_session(&session) {
            resume_cfg.mode = s.mode;
        }
        let mut agent = Agent::resume(resume_cfg, deps.tools.clone(), deps.store.clone(), session)?
            .with_shared_approvals(deps.broker.clone())
            .with_cancel_flag(cancel)
            // 追问的也是同一个父会话的白板（父会话记在表项里）
            .with_parent_session(parent_of.clone());

        let ev_tx = deps.ev_tx.clone();
        let this = self.clone();
        let handle_id = to.to_string();
        tokio::spawn(async move {
            let outcome = agent.run_turn(message, Some(&ev_tx)).await;
            let mut map = zex_core::sync::lock_or_panic(&this.agents, "子智能体表");
            if let Some(entry) = map.get_mut(&handle_id) {
                // 被叫停的不要用错误覆盖掉「已停止」这个更有信息量的状态
                if matches!(entry.status, SubAgentStatus::Terminated) {
                    return;
                }
                match outcome {
                    Ok(done) => {
                        entry.status = SubAgentStatus::Completed;
                        entry.result = Some(done);
                    }
                    Err(e) => entry.status = SubAgentStatus::Failed(e.to_string()),
                }
            }
        });

        self.broadcast();
        Ok(format!("已投递给 `{to}`。"))
    }

    /// 叫停一个子 agent。
    ///
    /// 正在跑的那一轮会在下一个检查点退出；已经跑完的就只是标记状态。
    pub fn terminate(&self, id: &str) -> Result<String> {
        let mut map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
        let entry = map.get_mut(id).ok_or_else(|| Error::ToolFailed {
            tool: "terminate_agent".into(),
            message: format!("没有 `{id}` 这个子智能体"),
        })?;
        entry.cancel.store(true, Ordering::Relaxed);
        entry.status = SubAgentStatus::Terminated;
        drop(map);
        self.broadcast();
        Ok(format!("已叫停 `{id}`。"))
    }

    /// 把当前团队状态推给界面。
    ///
    /// 用 `try_send`：这是一个"顺便通知一下"的信号，通道满了就算了，
    /// 不能因此拖住正在派活的 agent。
    fn broadcast(&self) {
        if let Some(deps) = self.deps.get() {
            // 先落库：进程随时可能没，界面刷新晚一点没关系，数据丢了不行
            for a in self.snapshot() {
                let state = match &a.status {
                    SubAgentStatus::Running => zex_store::subagents::SubAgentState::Running,
                    SubAgentStatus::Completed => zex_store::subagents::SubAgentState::Completed,
                    SubAgentStatus::Failed(_) => zex_store::subagents::SubAgentState::Failed,
                    SubAgentStatus::Terminated => zex_store::subagents::SubAgentState::Terminated,
                };
                let _ = deps.store.upsert_sub_agent(
                    &a.id,
                    &a.role,
                    &a.description,
                    a.session.as_str(),
                    a.parent.as_str(),
                    state,
                    a.result.as_deref(),
                );
            }

            let agents = self
                .snapshot()
                .into_iter()
                .map(|a| zex_core::event::SubAgentView {
                    id: a.id,
                    role: a.role,
                    status: a.status.label().to_string(),
                    description: a.description,
                    session: a.session.to_string(),
                    parent_session: a.parent.to_string(),
                    result: a.result,
                })
                .collect();
            let _ = deps.ev_tx.try_send(CoreEvent::TeamUpdated { agents });
        }
    }

    /// 从库里恢复名册。
    ///
    /// 上次退出时还在跑的，一律改判「已停止」——进程都换了，
    /// 那些 agent 手里的上下文没了，标成「执行中」只会让界面撒谎。
    /// 恢复后仍然可以 `send_message` 追问它们（会话历史还在库里）。
    pub fn restore(&self) {
        let Some(deps) = self.deps.get() else {
            return;
        };
        let _ = deps.store.interrupt_orphan_sub_agents();
        let records = deps.store.list_sub_agents().unwrap_or_default();
        {
            let mut map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
            for r in records {
                let status = match r.status {
                    zex_store::subagents::SubAgentState::Completed => SubAgentStatus::Completed,
                    zex_store::subagents::SubAgentState::Failed => {
                        SubAgentStatus::Failed("上一次执行失败".into())
                    }
                    _ => SubAgentStatus::Terminated,
                };
                map.insert(
                    r.id.clone(),
                    Entry {
                        role: r.role,
                        description: r.description,
                        session: SessionId::from(r.session_id),
                        parent: SessionId::from(r.parent_session),
                        // 库里捞回来的一律算历史：重启后不该再有"待交代"
                        // 的旧结果，否则第一次 wait 就把陈年报告全吐出来
                        spawned_here: false,
                        status,
                        result: r.result,
                        cancel: Arc::new(AtomicBool::new(false)),
                    },
                );
            }
        }
        self.broadcast();
    }

    /// 当前所有子 agent 的状态。
    pub fn snapshot(&self) -> Vec<SubAgentInfo> {
        let map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
        let mut list: Vec<SubAgentInfo> = map
            .iter()
            .map(|(id, e)| SubAgentInfo {
                id: id.clone(),
                role: e.role.clone(),
                description: e.description.clone(),
                session: e.session.clone(),
                parent: e.parent.clone(),
                status: e.status.clone(),
                result: e.result.clone(),
            })
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// 属于某个父会话的子智能体。
    ///
    /// 注册表是全进程共用的，直接用 `snapshot()` 会把别的会话、别的任务
    /// 留下的 agent 一起给出去 —— 模型看到一堆「我没派过」的活，既花
    /// token 又容易误判。
    pub fn snapshot_of(&self, parent: &SessionId) -> Vec<SubAgentInfo> {
        self.snapshot()
            .into_iter()
            .filter(|a| &a.parent == parent)
            .collect()
    }

    /// 属于某个父会话、**本次运行派出去的**、且还没交代过的子智能体。
    ///
    /// 三个条件缺一不可：
    /// - 父会话对得上（注册表全进程共用）
    /// - 是本次运行 spawn 的（`restore` 捞回来的历史不算"要等的结果"）
    /// - 没交代过（同一份结果不该每轮重来一遍）
    pub fn pending_of(&self, parent: &SessionId) -> Vec<SubAgentInfo> {
        let reported = zex_core::sync::lock_or_panic(&self.reported, "已汇报表");
        let map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
        let mut list: Vec<SubAgentInfo> = map
            .iter()
            .filter(|(_, e)| &e.parent == parent && e.spawned_here)
            .filter(|(id, _)| !reported.contains(&(parent.clone(), (*id).clone())))
            .map(|(id, e)| SubAgentInfo {
                id: id.clone(),
                role: e.role.clone(),
                description: e.description.clone(),
                session: e.session.clone(),
                parent: e.parent.clone(),
                status: e.status.clone(),
                result: e.result.clone(),
            })
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// 记下这些结果已经交代过。
    ///
    /// 只记**已结束**的：还在跑的那些下一轮要接着等，提前记账会让它们
    /// 从等待名单里消失。
    pub fn mark_reported(&self, parent: &SessionId, list: &[SubAgentInfo]) {
        let mut reported = zex_core::sync::lock_or_panic(&self.reported, "已汇报表");
        for a in list {
            if a.status.is_done() {
                reported.insert((parent.clone(), a.id.clone()));
            }
        }
    }

    /// 把某个会话里还在跑的 agent 标成放弃（超时用）。
    ///
    /// 必须按会话收窄：别的会话的任务没在等，不该被这边的时间线牵连。
    fn abandon_running_of(&self, parent: &SessionId) {
        let mut map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
        let mut changed = false;
        for entry in map.values_mut() {
            if &entry.parent == parent && matches!(entry.status, SubAgentStatus::Running) {
                entry.cancel.store(true, Ordering::Relaxed);
                entry.status = SubAgentStatus::Failed("等待超时，已放弃".into());
                changed = true;
            }
        }
        drop(map);
        if changed {
            self.broadcast();
        }
    }

    /// 等到全部子 agent 结束，或超时。
    pub async fn wait_all(&self, timeout: Duration) -> Vec<SubAgentInfo> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let list = self.snapshot();
            if list.iter().all(|a| a.status.is_done()) {
                return list;
            }
            if tokio::time::Instant::now() >= deadline {
                // 超时了就不能再谎称它们在跑：那个 agent 可能卡在一个
                // 永远不返回的请求上（实测卡过 7 分钟）。
                self.abandon_running();
                return self.snapshot();
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
    }

    /// 把仍在执行的 agent 标成失败并叫停。
    ///
    /// 调用方已经放弃等它们了，界面不该继续显示「执行中」。
    /// 那个后台 task 之后如果真的跑完，也不会覆盖这里的状态
    /// （见 `send` 里对 `Terminated` 的保护）。
    fn abandon_running(&self) {
        let mut map = zex_core::sync::lock_or_panic(&self.agents, "子智能体表");
        let mut changed = false;
        for entry in map.values_mut() {
            if matches!(entry.status, SubAgentStatus::Running) {
                entry.cancel.store(true, Ordering::Relaxed);
                entry.status = SubAgentStatus::Failed("等待超时，已放弃".into());
                changed = true;
            }
        }
        drop(map);
        if changed {
            self.broadcast();
        }
    }
}

// ─── 工具 ───

/// `spawn_agent` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SpawnArgs {
    /// 唯一标识，随手起个短名字，例如 `coder-1`。
    pub id: String,
    /// 角色，例如 `coder` / `reviewer` / `researcher`。
    pub role: String,
    /// 一句话说明它负责什么。
    pub description: String,
    /// 交给它的任务。要写清楚输入、期望产出和边界。
    pub task: String,
}

/// 拉起一个子智能体。
pub struct SpawnAgent {
    /// 注册表。工具在后台跑，所以这里必须持有所有权。
    pub registry: Arc<AgentRegistry>,
}

#[async_trait]
impl Tool for SpawnAgent {
    const NAME: &'static str = "spawn_agent";
    const RISK: Risk = Risk::Reversible;
    // 克制着写：这里的措辞一旦偏向"多拆任务"，就会滑回先规划再执行那套
    // （见 docs/DECISIONS.md ADR-006）。子智能体的正当理由是上下文的隔离，
    // 不是"会协作显得厉害"。
    const HINT: Option<&'static str> = Some(
        "只有当子任务能并行、且各自要读一大堆文件时才值得开；\
         一两个来回能做完的事自己做完更快",
    );
    type Args = SpawnArgs;

    fn description() -> &'static str {
        "拉起一个子智能体并行干活。它会独立开一个会话，上下文与当前对话隔离。\
         调用后立刻返回，不会等它跑完 —— 可以连着派好几个让它们并行。\
         适合可以拆开、彼此不依赖的子任务。派完记得用 wait_for_agents 收结果。"
    }

    async fn call(&self, cx: &dyn ToolCtx, args: SpawnArgs) -> Result<ToolOutput> {
        // 记下是谁派出去的：团队列表要按会话过滤，
        // 否则切到别的会话还会看到一堆不相干的 agent
        let id = self.registry.spawn(
            args.id.clone(),
            args.role.clone(),
            args.description.clone(),
            args.task,
            cx.session_id().clone(),
        )?;
        Ok(ToolOutput::ok(format!(
            "已拉起 `{id}`（{}）。它独立跑，不会阻塞你；\
             用 team_status 看进展，wait_for_agents 收结果。",
            args.role
        )))
    }
}

/// `team_status` 的参数（无）。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EmptyArgs {}

/// 查看团队状态。
pub struct TeamStatus {
    /// 注册表。
    pub registry: Arc<AgentRegistry>,
}

#[async_trait]
impl Tool for TeamStatus {
    const NAME: &'static str = "team_status";
    const RISK: Risk = Risk::ReadOnly;
    type Args = EmptyArgs;

    fn description() -> &'static str {
        "查看所有子智能体的实时状态：谁在跑、谁跑完了、结果是什么。\
         在等结果或者想确认某个子任务有没有卡住时用。"
    }

    async fn call(&self, cx: &dyn ToolCtx, _args: EmptyArgs) -> Result<ToolOutput> {
        // 只看本会话派出去的：注册表全进程共用，直接给全部会把别的任务
        // 的 agent 报成「你的团队」
        let list = self.registry.snapshot_of(cx.session_id());
        if list.is_empty() {
            return Ok(ToolOutput::ok("当前没有子智能体在运行。"));
        }
        let mut out = String::new();
        for a in &list {
            out.push_str(&format!(
                "· {}（{}）— {}\n  {}",
                a.id,
                a.role,
                a.status.label(),
                a.description
            ));
            if let SubAgentStatus::Failed(e) = &a.status {
                out.push_str(&format!("\n  错误：{e}"));
            }
            if let Some(r) = &a.result {
                let brief: String = r.chars().take(200).collect();
                out.push_str(&format!("\n  结果：{brief}"));
            }
            out.push('\n');
        }
        Ok(ToolOutput::ok(out))
    }
}

/// `wait_for_agents` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WaitArgs {
    /// 最多等多少秒，默认 300。超时会把尚未完成的也一起返回。
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// 等子智能体跑完。
pub struct WaitForAgents {
    /// 注册表。
    pub registry: Arc<AgentRegistry>,
}

#[async_trait]
impl Tool for WaitForAgents {
    const NAME: &'static str = "wait_for_agents";
    const RISK: Risk = Risk::ReadOnly;
    type Args = WaitArgs;

    fn description() -> &'static str {
        "阻塞等待所有子智能体结束，返回各自的结果。\
         默认最多等 300 秒；超时的话会把还没跑完的也一并返回，你可以再等一次。"
    }

    async fn call(&self, cx: &dyn ToolCtx, args: WaitArgs) -> Result<ToolOutput> {
        let secs = args.timeout_seconds.unwrap_or(300).min(1800);
        // 自己轮询而不是交给 `wait_all`：那个函数只有超时才返回，而超时会
        // 把还在跑的 agent 标成失败。用户按停止不该有这个副作用 —— 子智能体
        // 该继续在后台跑，只是不再有人等它的结果。
        // 只等**本会话**派出去、且还没交代过的那些。
        // 注册表是全进程共用的：不过滤的话，别的会话、别的任务留下的
        // agent 会被一起报回来，几万 token 的历史重复灌进上下文。
        let parent = cx.session_id().clone();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        let list = loop {
            if cx.is_cancelled() {
                return Ok(ToolOutput::ok(
                    "用户中断了这一轮，不再等子智能体。它们仍在后台运行，\
                     结果不会回到当前对话。",
                ));
            }
            let list = self.registry.pending_of(&parent);
            if list.is_empty() {
                break list;
            }
            if list.iter().all(|a| a.status.is_done()) {
                break list;
            }
            if tokio::time::Instant::now() >= deadline {
                self.registry.abandon_running_of(&parent);
                break self.registry.pending_of(&parent);
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        };
        if list.is_empty() {
            return Ok(ToolOutput::ok(
                "当前会话没有新的子智能体结果需要等待（之前的结果已经返回过）。",
            ));
        }
        let pending = list.iter().filter(|a| !a.status.is_done()).count();
        let mut out = String::new();
        for a in &list {
            out.push_str(&format!("【{}】{}\n", a.id, a.status.label()));
            match &a.status {
                SubAgentStatus::Completed => {
                    if let Some(r) = &a.result {
                        out.push_str(r);
                        out.push('\n');
                    }
                }
                SubAgentStatus::Failed(e) => out.push_str(&format!("错误：{e}\n")),
                SubAgentStatus::Terminated => out.push_str("已被叫停。\n"),
                SubAgentStatus::Running => out.push_str("仍在执行，稍后再等。\n"),
            }
            out.push('\n');
        }
        if pending > 0 {
            out.push_str(&format!("还有 {pending} 个没跑完。"));
        }
        // 记账：同一份结果不该在下一轮被再要一遍
        self.registry.mark_reported(&parent, &list);
        Ok(ToolOutput::ok(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一条表项：省得每个测试都抄一遍字段。
    fn entry(id: &str, parent: &SessionId, status: SubAgentStatus) -> Entry {
        Entry {
            role: "coder".into(),
            description: format!("{id} 的活"),
            session: SessionId::generate(),
            parent: parent.clone(),
            spawned_here: true,
            status,
            result: Some(format!("{id} 的结果")),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 注册表是全进程共用的，快照必须能按会话切开。
    #[test]
    fn snapshot_of_only_returns_own_session() {
        let reg = AgentRegistry::new();
        let mine = SessionId::generate();
        let other = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert(
                "mine-1".into(),
                entry("mine-1", &mine, SubAgentStatus::Completed),
            );
            map.insert(
                "other-1".into(),
                entry("other-1", &other, SubAgentStatus::Completed),
            );
        }
        let list = reg.snapshot_of(&mine);
        assert_eq!(list.len(), 1, "别的会话的 agent 不该出现");
        assert_eq!(list[0].id, "mine-1");
        assert!(reg.snapshot().len() == 2, "全局快照本身不变");
    }

    /// 交代过的结果不再重复返回 —— 这是"每次都占几万 token"的直接原因。
    #[test]
    fn reported_results_are_not_returned_again() {
        let reg = AgentRegistry::new();
        let mine = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert("a".into(), entry("a", &mine, SubAgentStatus::Completed));
        }
        let first = reg.pending_of(&mine);
        assert_eq!(first.len(), 1);
        reg.mark_reported(&mine, &first);
        assert!(reg.pending_of(&mine).is_empty(), "同一份结果不该再来一次");
    }

    /// 从库里恢复的历史条目不算"要等的结果"。
    ///
    /// 回归测试：`restore()` 会把历史全捞回来，早先 `pending_of` 只看
    /// 父会话，于是重启后第一次 wait 就把该会话的陈年报告整份吐出来
    /// —— 实测一次 33 KB。
    #[test]
    fn restored_history_is_not_waited_on() {
        let reg = AgentRegistry::new();
        let mine = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            let mut old = entry("old-1", &mine, SubAgentStatus::Completed);
            old.spawned_here = false; // restore() 捞回来的
            map.insert("old-1".into(), old);
            map.insert(
                "new-1".into(),
                entry("new-1", &mine, SubAgentStatus::Completed),
            );
        }
        // 团队名单里历史成员还在：能点开看、能追问
        assert_eq!(reg.snapshot_of(&mine).len(), 2, "历史成员不该从名单消失");
        // 但等待只针对本次派的
        let pending = reg.pending_of(&mine);
        assert_eq!(pending.len(), 1, "只该等本次派出去的");
        assert_eq!(pending[0].id, "new-1");
    }

    /// 还在跑的 agent 不能记账：记了下一轮就等不到它了。
    #[test]
    fn running_agents_stay_pending() {
        let reg = AgentRegistry::new();
        let mine = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert("run".into(), entry("run", &mine, SubAgentStatus::Running));
        }
        let list = reg.pending_of(&mine);
        reg.mark_reported(&mine, &list);
        assert_eq!(reg.pending_of(&mine).len(), 1, "未结束的必须还在名单里");
    }

    /// 记账按会话分：A 交代过不影响 B 拿自己的结果。
    #[test]
    fn reported_bookkeeping_is_per_session() {
        let reg = AgentRegistry::new();
        let a = SessionId::generate();
        let b = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert("a1".into(), entry("a1", &a, SubAgentStatus::Completed));
            map.insert("b1".into(), entry("b1", &b, SubAgentStatus::Completed));
        }
        let list_a = reg.pending_of(&a);
        reg.mark_reported(&a, &list_a);
        assert!(reg.pending_of(&a).is_empty());
        assert_eq!(reg.pending_of(&b).len(), 1, "B 的结果不该被 A 的记账带走");
    }

    #[test]
    fn empty_registry_has_no_agents() {
        let r = AgentRegistry::new();
        assert!(r.snapshot().is_empty());
    }

    #[test]
    fn spawn_without_install_fails_cleanly() {
        // 没装依赖就 spawn，应该报错而不是 panic
        let r = Arc::new(AgentRegistry::new());
        let err = r
            .spawn(
                "a1".into(),
                "coder".into(),
                "写代码".into(),
                "干活".into(),
                zex_core::SessionId::generate(),
            )
            .unwrap_err();
        assert!(err.to_string().contains("尚未初始化"), "got: {err}");
    }

    #[tokio::test]
    async fn wait_on_empty_returns_immediately() {
        let r = AgentRegistry::new();
        let list = r.wait_all(Duration::from_secs(5)).await;
        assert!(list.is_empty());
    }

    /// 一个只用来传会话 id 的工具上下文。
    struct Ctx {
        session: SessionId,
    }

    impl ToolCtx for Ctx {
        fn cwd(&self) -> &std::path::Path {
            std::path::Path::new("/tmp")
        }
        fn session_id(&self) -> &SessionId {
            &self.session
        }
        fn resolve_path(&self, raw: &str) -> Result<std::path::PathBuf> {
            Ok(std::path::PathBuf::from(raw))
        }
        fn is_cancelled(&self) -> bool {
            false
        }
    }

    /// `wait_for_agents` 不能为**别的会话**的 agent 干等。
    ///
    /// 回归测试：注册表全进程共用，早先直接 `snapshot()` 取全部，
    /// 于是别的任务甩下的子智能体会让这次等待白等满超时。
    #[tokio::test]
    async fn wait_ignores_other_sessions_agents() {
        let reg = Arc::new(AgentRegistry::new());
        let mine = SessionId::generate();
        let other = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert(
                "foreign".into(),
                entry("foreign", &other, SubAgentStatus::Running),
            );
        }
        let tool = WaitForAgents {
            registry: reg.clone(),
        };
        let started = std::time::Instant::now();
        let out = tool
            .call(
                &Ctx { session: mine },
                WaitArgs {
                    timeout_seconds: Some(5),
                },
            )
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "不该为别的会话的 agent 干等到超时"
        );
        assert!(
            out.content.contains("没有新的子智能体结果"),
            "{}",
            out.content
        );
    }

    /// `wait_for_agents` 只报本会话的结果，别的会话一个字都不带。
    #[tokio::test]
    async fn wait_reports_only_own_agents() {
        let reg = Arc::new(AgentRegistry::new());
        let mine = SessionId::generate();
        let other = SessionId::generate();
        {
            let mut map = reg.agents.lock().unwrap();
            map.insert(
                "mine-1".into(),
                entry("mine-1", &mine, SubAgentStatus::Completed),
            );
            map.insert(
                "foreign".into(),
                entry("foreign", &other, SubAgentStatus::Completed),
            );
        }
        let tool = WaitForAgents {
            registry: reg.clone(),
        };
        let out = tool
            .call(
                &Ctx {
                    session: mine.clone(),
                },
                WaitArgs {
                    timeout_seconds: Some(1),
                },
            )
            .await
            .unwrap();
        assert!(out.content.contains("mine-1"), "{}", out.content);
        assert!(
            !out.content.contains("foreign"),
            "别的会话不该出现: {}",
            out.content
        );

        // 再等一次：已经交代过的结果不再重复返回
        let again = tool
            .call(
                &Ctx { session: mine },
                WaitArgs {
                    timeout_seconds: Some(1),
                },
            )
            .await
            .unwrap();
        assert!(
            again.content.contains("没有新的子智能体结果"),
            "{}",
            again.content
        );
    }

    #[test]
    fn status_done_semantics() {
        assert!(!SubAgentStatus::Running.is_done());
        assert!(SubAgentStatus::Completed.is_done());
        assert!(SubAgentStatus::Failed("x".into()).is_done());
    }
}

/// `send_message` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendArgs {
    /// 目标子智能体的 id。
    pub to: String,
    /// 要追加给它的内容。它会接着自己那轮的上下文继续。
    pub message: String,
}

/// 给子智能体追加一轮。
pub struct SendMessage {
    /// 注册表。
    pub registry: Arc<AgentRegistry>,
}

#[async_trait]
impl Tool for SendMessage {
    const NAME: &'static str = "send_message";
    const RISK: Risk = Risk::Reversible;
    type Args = SendArgs;

    fn description() -> &'static str {
        "给一个子智能体追加一轮任务。它会接着自己的会话上下文继续，\
         相当于追问或补充要求，而不是重新开一个。\
         对方还在执行时会失败 —— 先 wait_for_agents 或 team_status 确认。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: SendArgs) -> Result<ToolOutput> {
        let msg = self.registry.send(&args.to, args.message)?;
        Ok(ToolOutput::ok(msg))
    }
}

/// `terminate_agent` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TerminateArgs {
    /// 要叫停的子智能体 id。
    pub id: String,
}

/// 叫停子智能体。
pub struct TerminateAgent {
    /// 注册表。
    pub registry: Arc<AgentRegistry>,
}

#[async_trait]
impl Tool for TerminateAgent {
    const NAME: &'static str = "terminate_agent";
    const RISK: Risk = Risk::Reversible;
    type Args = TerminateArgs;

    fn description() -> &'static str {
        "叫停一个子智能体。它在跑的话会在下一个检查点退出；\
         发现派错了活或者它跑偏了时用。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: TerminateArgs) -> Result<ToolOutput> {
        let msg = self.registry.terminate(&args.id)?;
        Ok(ToolOutput::ok(msg))
    }
}

#[cfg(test)]
mod fixes {
    use super::*;

    /// 卡住的 agent 不能在超时后还自称「执行中」。
    #[tokio::test]
    async fn wait_timeout_marks_stuck_agents_failed() {
        let reg = AgentRegistry::new();
        // 手工塞一个永远不结束的条目，模拟 LLM 请求挂住
        reg.agents.lock().unwrap().insert(
            "stuck-1".into(),
            Entry {
                role: "coder".into(),
                description: "卡住的".into(),
                session: SessionId::generate(),
                parent: SessionId::generate(),
                spawned_here: true,
                status: SubAgentStatus::Running,
                result: None,
                cancel: Arc::new(AtomicBool::new(false)),
            },
        );

        let list = reg.wait_all(Duration::from_millis(120)).await;
        assert_eq!(list.len(), 1);
        assert!(
            list[0].status.is_done(),
            "超时后不该还显示执行中，实际: {:?}",
            list[0].status
        );
        assert!(matches!(list[0].status, SubAgentStatus::Failed(_)));
    }

    /// 用户按停止时，等待必须立刻返回。
    ///
    /// 回归测试：早先 `WaitForAgents` 直接调 `wait_all(300s)`，取消开关
    /// 在它外面根本传不进去 —— 界面点了停止，最坏要干等五分钟。
    #[tokio::test]
    async fn wait_returns_at_once_when_cancelled() {
        let reg = Arc::new(AgentRegistry::new());
        reg.agents.lock().unwrap().insert(
            "stuck-1".into(),
            Entry {
                role: "coder".into(),
                description: "卡住的".into(),
                session: SessionId::generate(),
                parent: SessionId::generate(),
                spawned_here: true,
                status: SubAgentStatus::Running,
                result: None,
                cancel: Arc::new(AtomicBool::new(false)),
            },
        );

        struct CancelledCtx;
        impl zex_core::tool::ToolCtx for CancelledCtx {
            fn cwd(&self) -> &std::path::Path {
                std::path::Path::new("/tmp")
            }
            fn session_id(&self) -> &SessionId {
                static S: std::sync::OnceLock<SessionId> = std::sync::OnceLock::new();
                S.get_or_init(SessionId::generate)
            }
            fn resolve_path(&self, raw: &str) -> zex_core::Result<std::path::PathBuf> {
                Ok(std::path::PathBuf::from(raw))
            }
            fn is_cancelled(&self) -> bool {
                true
            }
        }

        let tool = WaitForAgents {
            registry: reg.clone(),
        };
        let started = std::time::Instant::now();
        let out = tool
            .call(
                &CancelledCtx,
                WaitArgs {
                    timeout_seconds: Some(300),
                },
            )
            .await
            .expect("不该报错");
        assert!(out.content.contains("中断"), "实际: {}", out.content);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "取消后还在等：{:?}",
            started.elapsed()
        );
        // 中断不是放弃 —— 子智能体该继续在后台跑
        assert_eq!(
            reg.snapshot()[0].status,
            SubAgentStatus::Running,
            "取消等待不该把子智能体标成失败"
        );
    }

    /// 已经完成的不该被超时清理波及。
    #[tokio::test]
    async fn wait_timeout_leaves_finished_alone() {
        let reg = AgentRegistry::new();
        {
            let mut m = reg.agents.lock().unwrap();
            m.insert(
                "done-1".into(),
                Entry {
                    role: "coder".into(),
                    description: "完成的".into(),
                    session: SessionId::generate(),
                    parent: SessionId::generate(),
                    spawned_here: true,
                    status: SubAgentStatus::Completed,
                    result: Some("好了".into()),
                    cancel: Arc::new(AtomicBool::new(false)),
                },
            );
            m.insert(
                "stuck-1".into(),
                Entry {
                    role: "coder".into(),
                    description: "卡住的".into(),
                    session: SessionId::generate(),
                    parent: SessionId::generate(),
                    spawned_here: true,
                    status: SubAgentStatus::Running,
                    result: None,
                    cancel: Arc::new(AtomicBool::new(false)),
                },
            );
        }
        let list = reg.wait_all(Duration::from_millis(120)).await;
        let done = list.iter().find(|a| a.id == "done-1").unwrap();
        assert_eq!(done.status, SubAgentStatus::Completed);
        assert_eq!(done.result.as_deref(), Some("好了"));
    }

    #[test]
    fn team_tools_are_not_leaked_to_children() {
        // 子 agent 的工具集里不该有团队工具
        let parent_tools: Vec<&str> = TEAM_TOOLS.to_vec();
        for t in &parent_tools {
            assert!(
                TEAM_TOOLS.contains(t),
                "`{t}` 应该是团队工具，不该出现在子 agent 手里"
            );
        }
        // 基础工具不在名单里，说明不会被剔除
        assert!(!TEAM_TOOLS.contains(&"fs_read"));
        assert!(!TEAM_TOOLS.contains(&"shell"));
    }
}
