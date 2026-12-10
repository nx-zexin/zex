//! 白板工具：多智能体之间的公共记录板。
//!
//! 为什么要有它：层级是单向的 —— 父 agent 能指挥子 agent，子 agent 之间
//! 互相看不见。几个子 agent 并行干活时，要让它们共享结论，父 agent 只能在
//! 自己的上下文里复述，一轮下来窗口就满了。
//!
//! 白板把这件事挪到库里：谁都能写、谁都能读、只读增量。
//!
//! 生命周期跟任务走：
//! - **懒创建**：第一次写的时候才建，绝大多数轮次用不到
//! - **任务结束关闭**：根 agent 的 `run_turn` 收尾时关掉，下次再开新的
//! - **按会话隔离**：归属根会话，子智能体的留言也记在同一块（见
//!   `ToolCtx::board_session`）

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;

use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{Result, Risk};
use zex_store::Store;

/// 白板工具。
pub struct Whiteboard {
    /// 存储。白板要从这里读写，且必须落库 —— 进程被杀时结论不能丢。
    pub store: Store,
}

/// 对白板做什么。
#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BoardAction {
    /// 写一条留言。
    Post,
    /// 读白板（默认读全部，给 `after` 则只读它之后的）。
    Read,
    /// 关闭当前白板。
    Close,
}

/// 参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BoardArgs {
    /// 动作：`post` 写一条、`read` 读、`close` 关闭。
    pub action: BoardAction,

    /// 留言内容。`post` 时必填。
    ///
    /// 写成**别人看了就能直接用**的样子：结论、决定、接口约定，
    /// 不要写"我正在分析"这种过程叙述 —— 白板是共享结论，不是日志。
    #[serde(default)]
    pub content: Option<String>,

    /// 署名。省略时根 agent 记作 `parent`，子 agent 记作 `agent-xxxxxx`。
    ///
    /// 多个子 agent 同时干活时**建议显式传**，否则读者分不清谁写的。
    #[serde(default)]
    pub author: Option<String>,

    /// `read` 时只看这个序号之后的留言（增量读，省上下文）。
    #[serde(default)]
    pub after: Option<i64>,
}

#[async_trait]
impl Tool for Whiteboard {
    const NAME: &'static str = "whiteboard";
    const RISK: Risk = Risk::Reversible;

    const HINT: Option<&'static str> = Some(
        "多个子智能体并行干活、需要交换结论时用它。写一次大家都能读到，\
         比在自己的上下文里复述省得多。单打独斗的任务用不上。",
    );

    type Args = BoardArgs;

    fn description() -> &'static str {
        "多智能体共享的白板。`post` 写一条结论，`read` 读回来，`close` 关闭。\n\n\
         白板按会话隔离：同一个任务里所有 agent（含子智能体）共用一块，\
         不同会话互不相干。任务结束时根 agent 会自动关闭它，\
         下次需要时会自动开一块新的。\n\n\
         读之前建议带 `after` 只取新内容，避免把整块白板重复塞进上下文。"
    }

    async fn call(&self, cx: &dyn ToolCtx, args: BoardArgs) -> Result<ToolOutput> {
        // 白板归属根会话：子 agent 的 ctx 会把 board_session 指到父会话
        let session = cx.board_session().as_str().to_string();

        match args.action {
            BoardAction::Post => {
                let Some(content) = args.content.as_deref().map(str::trim) else {
                    return Ok(ToolOutput::err("post 需要 content"));
                };
                if content.is_empty() {
                    return Ok(ToolOutput::err("post 的 content 不能为空"));
                }
                let author = args
                    .author
                    .filter(|a| !a.trim().is_empty())
                    .unwrap_or_else(|| default_author(cx));
                let board = self.store.open_board(&session)?;
                match self.store.post_note(&board.id, &author, content) {
                    Ok(note) => Ok(ToolOutput::ok(format!(
                        "已写入白板 #{seq}（{author}）",
                        seq = note.seq
                    ))),
                    // 白板刚好被关掉（任务收尾了）：开一块新的再写，
                    // 比让这次调用失败更有用 —— 调用方要的是"写进去"
                    Err(_) => {
                        let fresh = self.store.open_board(&session)?;
                        let note = self.store.post_note(&fresh.id, &author, content)?;
                        Ok(ToolOutput::ok(format!(
                            "上一块白板已关闭，已在新白板写入 #{seq}（{author}）",
                            seq = note.seq
                        )))
                    }
                }
            }
            BoardAction::Read => {
                let Some(board) = self.store.active_board(&session)? else {
                    return Ok(ToolOutput::ok("白板上还没有内容。"));
                };
                let notes = self.store.notes(&board.id, args.after)?;
                if notes.is_empty() {
                    return Ok(ToolOutput::ok(match args.after {
                        Some(after) => format!("白板 #{after} 之后没有新内容。"),
                        None => "白板上还没有内容。".to_string(),
                    }));
                }
                let mut out = String::new();
                for n in &notes {
                    out.push_str(&format!("#{} [{}] {}\n", n.seq, n.author, n.content));
                }
                let last = notes.last().map(|n| n.seq).unwrap_or(0);
                out.push_str(&format!(
                    "\n（共 {} 条，最后序号 {last}；下次可用 after: {last} 只读新增）",
                    notes.len()
                ));
                Ok(ToolOutput::ok(out))
            }
            BoardAction::Close => {
                match self.store.close_board(&session)? {
                    Some(board) => {
                        let n = self.store.notes(&board.id, None)?.len();
                        Ok(ToolOutput::ok(format!(
                            "白板已关闭（{n} 条）。下次需要时会自动开一块新的。"
                        )))
                    }
                    None => Ok(ToolOutput::ok("当前没有开着的白板。")),
                }
            }
        }
    }
}

/// 没署名时怎么标。
///
/// 子 agent 用会话短后缀区分彼此 —— 都记成 `parent` 的话，
/// 读者根本看不出多人协作的分工。
fn default_author(cx: &dyn ToolCtx) -> String {
    let session = cx.session_id().as_str();
    if cx.board_session().as_str() == session {
        return "parent".to_string();
    }
    let tail: String = session.chars().rev().take(6).collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("agent-{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use zex_core::SessionId;

    struct Ctx {
        session: SessionId,
        board: SessionId,
    }

    impl ToolCtx for Ctx {
        fn cwd(&self) -> &Path {
            Path::new("/tmp")
        }
        fn session_id(&self) -> &SessionId {
            &self.session
        }
        fn board_session(&self) -> &SessionId {
            &self.board
        }
        fn resolve_path(&self, raw: &str) -> Result<PathBuf> {
            Ok(PathBuf::from(raw))
        }
    }

    fn board() -> (Whiteboard, SessionId) {
        let store = Store::in_memory().expect("内存库");
        (
            Whiteboard { store },
            SessionId::from("ses_root"),
        )
    }

    fn root_ctx(session: &SessionId) -> Ctx {
        Ctx {
            session: session.clone(),
            board: session.clone(),
        }
    }

    async fn post(tool: &Whiteboard, ctx: &dyn ToolCtx, author: &str, text: &str) -> i64 {
        let out = tool
            .call(
                ctx,
                BoardArgs {
                    action: BoardAction::Post,
                    content: Some(text.into()),
                    author: Some(author.into()),
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        // 从"已写入白板 #N"里取回序号
        out.content
            .split('#')
            .nth(1)
            .and_then(|s| s.split(|c: char| !c.is_ascii_digit()).next())
            .and_then(|s| s.parse().ok())
            .expect("应带序号")
    }

    /// 父 agent 写的，子 agent 读得到 —— 这就是"沟通"本身。
    #[tokio::test]
    async fn subagent_reads_parent_notes() {
        let (tool, root) = board();
        let sub = SessionId::from("ses_sub_1");
        let sub_ctx = Ctx {
            session: sub.clone(),
            board: root.clone(),
        };
        post(&tool, &root_ctx(&root), "planner", "接口用 snake_case").await;

        let out = tool
            .call(
                &sub_ctx,
                BoardArgs {
                    action: BoardAction::Read,
                    content: None,
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(out.content.contains("接口用 snake_case"), "{}", out.content);
        assert!(out.content.contains("planner"), "{}", out.content);
    }

    /// 两个子 agent 各写各的，都在同一块白板上。
    #[tokio::test]
    async fn siblings_share_one_board() {
        let (tool, root) = board();
        let a = Ctx {
            session: SessionId::from("ses_a"),
            board: root.clone(),
        };
        let b = Ctx {
            session: SessionId::from("ses_b"),
            board: root.clone(),
        };
        post(&tool, &a, "coder-1", "写完了 fs 模块").await;
        post(&tool, &b, "reviewer", "发现一处泄漏").await;

        let out = tool
            .call(
                &root_ctx(&root),
                BoardArgs {
                    action: BoardAction::Read,
                    content: None,
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(out.content.contains("写完了 fs 模块"), "{}", out.content);
        assert!(out.content.contains("发现一处泄漏"), "{}", out.content);
    }

    /// 增量读只给新内容，不重复灌整块。
    #[tokio::test]
    async fn incremental_read_returns_only_new() {
        let (tool, root) = board();
        let ctx = root_ctx(&root);
        let first = post(&tool, &ctx, "a", "第一条").await;
        post(&tool, &ctx, "b", "第二条").await;

        let out = tool
            .call(
                &ctx,
                BoardArgs {
                    action: BoardAction::Read,
                    content: None,
                    author: None,
                    after: Some(first),
                },
            )
            .await
            .unwrap();
        assert!(!out.content.contains("第一条"), "{}", out.content);
        assert!(out.content.contains("第二条"), "{}", out.content);
    }

    /// 关闭后还能读（回溯），但再写会落到新白板上。
    #[tokio::test]
    async fn close_keeps_history_and_reopens_on_write() {
        let (tool, root) = board();
        let ctx = root_ctx(&root);
        post(&tool, &ctx, "a", "旧结论").await;

        let closed = tool
            .call(
                &ctx,
                BoardArgs {
                    action: BoardAction::Close,
                    content: None,
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(closed.content.contains("已关闭"), "{}", closed.content);

        // 关掉之后读：新白板是空的
        let read = tool
            .call(
                &ctx,
                BoardArgs {
                    action: BoardAction::Read,
                    content: None,
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(read.content.contains("还没有内容"), "{}", read.content);

        // 再写：自动开新的一块，内容只有新的
        post(&tool, &ctx, "a", "新结论").await;
        let again = tool
            .call(
                &ctx,
                BoardArgs {
                    action: BoardAction::Read,
                    content: None,
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(again.content.contains("新结论"), "{}", again.content);
        assert!(!again.content.contains("旧结论"), "{}", again.content);
    }

    /// 没传署名时，根 agent 记作 parent，子 agent 带可区分的后缀。
    #[tokio::test]
    async fn default_author_distinguishes_root_and_child() {
        let (tool, root) = board();
        let root_out = tool
            .call(
                &root_ctx(&root),
                BoardArgs {
                    action: BoardAction::Post,
                    content: Some("根写的".into()),
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(root_out.content.contains("parent"), "{}", root_out.content);

        let sub_ctx = Ctx {
            session: SessionId::from("ses_child_abcdef"),
            board: root.clone(),
        };
        let sub_out = tool
            .call(
                &sub_ctx,
                BoardArgs {
                    action: BoardAction::Post,
                    content: Some("子写的".into()),
                    author: None,
                    after: None,
                },
            )
            .await
            .unwrap();
        assert!(sub_out.content.contains("agent-"), "{}", sub_out.content);
        assert!(!sub_out.content.contains("(parent)"), "{}", sub_out.content);
    }
}
