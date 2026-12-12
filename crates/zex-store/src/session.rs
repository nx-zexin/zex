//! 会话读写。

use rusqlite::{OptionalExtension, params};
use zex_core::{Error, Result, SessionId};

use crate::{Store, now};

/// 一个会话的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// 会话 id。
    pub id: SessionId,
    /// 标题（首条消息可自动生成，也可用户改）。
    pub title: String,
    /// 使用的模型。
    pub model: String,
    /// 工作目录。
    pub cwd: String,
    /// 创建时间（unix 秒）。
    pub created_at: i64,
    /// 最后活动时间。
    pub updated_at: i64,
    /// 这个会话的运行模式。
    pub mode: zex_core::RunMode,
    /// 会话级预设：这个会话是干什么的、有哪些固定约束。
    ///
    /// 空串 = 没有预设。它会被拼进**每轮**的 system prompt（不在对话历史里），
    /// 所以要短 —— 它跟着每一次请求走，长期占着上下文窗口。
    pub instructions: String,
}

/// 把一行查询结果映射成 [`Session`]。
///
/// 抽出来是因为有四处 `SELECT` 用同一份列清单；加一列时漏改任何一处，
/// 读出来的就会是错位的值 —— 而且是静默的。
fn row_to_session(r: &rusqlite::Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: SessionId::new(r.get::<_, String>(0)?),
        title: r.get(1)?,
        model: r.get(2)?,
        cwd: r.get(3)?,
        created_at: r.get(4)?,
        updated_at: r.get(5)?,
        mode: parse_mode(r.get::<_, String>(6)?),
        instructions: r.get(7)?,
    })
}

impl Store {
    /// 新建会话。
    pub fn create_session(&self, title: &str, model: &str, cwd: &str) -> Result<Session> {
        let id = SessionId::generate();
        let ts = now();
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO sessions (id, title, model, cwd, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![id.as_str(), title, model, cwd, ts],
            )
            .map_err(|e| Error::Store(format!("创建会话失败: {e}")))?;
            Ok(())
        })?;
        Ok(Session {
            id,
            title: title.to_string(),
            model: model.to_string(),
            cwd: cwd.to_string(),
            created_at: ts,
            updated_at: ts,
            mode: zex_core::RunMode::default(),
            instructions: String::new(),
        })
    }

    /// 读取会话。
    pub fn get_session(&self, id: &SessionId) -> Result<Option<Session>> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT id, title, model, cwd, created_at, updated_at, mode, instructions FROM sessions WHERE id = ?1",
                params![id.as_str()],
                row_to_session,
            )
            .optional()
            .map_err(|e| Error::Store(format!("查询会话失败: {e}")))
        })
    }

    /// 列出最近的会话（按最后活动时间倒序）。
    pub fn list_sessions(&self, limit: usize) -> Result<Vec<Session>> {
        self.with_conn(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, title, model, cwd, created_at, updated_at, mode, instructions
                     FROM sessions ORDER BY updated_at DESC LIMIT ?1",
                )
                .map_err(|e| Error::Store(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit as i64], row_to_session)
                .map_err(|e| Error::Store(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Store(e.to_string()))?);
            }
            Ok(out)
        })
    }

    /// 列会话，但排除子智能体的会话。
    ///
    /// 子 agent 各自占一个会话（那样能追查它读了什么、跑了什么），
    /// 但那是**实现细节**，不该出现在用户的会话列表里 —— 用户的侧栏
    /// 是他自己的对话，不是内部调度日志。
    ///
    /// 排除依据是 `sub_agents` 表里登记的 session_id，不靠标题前缀猜。
    pub fn list_visible_sessions(&self, limit: usize) -> Result<Vec<Session>> {
        self.with_conn(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, title, model, cwd, created_at, updated_at, mode, instructions
                     FROM sessions
                     WHERE id NOT IN (SELECT session_id FROM sub_agents)
                       -- 扩展面板的会话：它自己有一页界面，不必再占一行
                       AND id NOT LIKE 'ext-%'
                       -- 定时任务的会话：它在「定时任务」页里按任务查看，
                       -- 混进会话列表只会把用户真正在聊的那些挤下去
                       AND id NOT IN (
                           SELECT session_id FROM automations WHERE session_id IS NOT NULL
                       )
                     ORDER BY updated_at DESC LIMIT ?1",
                )
                .map_err(|e| Error::Store(e.to_string()))?;
            let rows = stmt
                .query_map(params![limit as i64], row_to_session)
                .map_err(|e| Error::Store(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Store(e.to_string()))?);
            }
            Ok(out)
        })
    }

    /// 按**指定 id** 建会话，已存在则什么都不做。
    ///
    /// 给那些"身份由外部决定"的会话用：扩展面板的会话 id 必须可预测
    /// （`ext-<id>`），因为 UI 拿它做事件分流。`create_session` 自己
    /// 生成 uuid，满足不了这个要求。
    pub fn ensure_session(
        &self,
        id: &SessionId,
        title: &str,
        model: &str,
        cwd: &str,
    ) -> Result<()> {
        let ts = now();
        self.with_conn(|c| {
            c.execute(
                "INSERT OR IGNORE INTO sessions (id, title, model, cwd, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                params![id.as_str(), title, model, cwd, ts],
            )
            .map_err(|e| Error::Store(format!("建会话失败: {e}")))?;
            Ok(())
        })
    }

    /// 把一个会话的消息并进另一个，然后删掉来源会话。
    ///
    /// 用在"绑定"这个动作上：绑定前飞书的消息落在自动派生的
    /// `im-<chat_id>` 里，绑定后应该归到用户选的那个会话 ——
    /// 否则那段历史就留在侧栏上，看起来像两个群。
    ///
    /// 只搬消息，不搬标题：目标会话的名字是用户起的。
    pub fn merge_session(&self, from: &SessionId, to: &SessionId) -> Result<usize> {
        if from == to {
            return Ok(0);
        }
        self.with_conn(|c| {
            let moved = c
                .execute(
                    "UPDATE messages SET session_id = ?1 WHERE session_id = ?2",
                    params![to.as_str(), from.as_str()],
                )
                .map_err(|e| Error::Store(format!("迁移消息失败: {e}")))?;
            // tasks / 审计之类挂在来源会话上的记录一起清掉，
            // 否则外键会拦住 DELETE
            for table in ["tasks", "sub_agents"] {
                let _ = c.execute(
                    &format!("DELETE FROM {table} WHERE session_id = ?1"),
                    params![from.as_str()],
                );
            }
            c.execute("DELETE FROM sessions WHERE id = ?1", params![from.as_str()])
                .map_err(|e| Error::Store(format!("删除来源会话失败: {e}")))?;
            Ok(moved)
        })
    }

    /// 列出 IM 会话。
    ///
    /// 和 [`Self::list_visible_sessions`] 的过滤条件正好相反：那边排除
    /// `im-%`，这里只要它。IM 会话不进侧栏，但用户得能查到
    /// "哪个聊天对应哪个会话" —— 不然出问题时只能去翻数据库。
    pub fn list_im_sessions(&self) -> Result<Vec<Session>> {
        self.with_conn(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, title, model, cwd, created_at, updated_at, mode, instructions
                     FROM sessions
                     WHERE id LIKE 'im-%'
                     ORDER BY updated_at DESC",
                )
                .map_err(|e| Error::Store(e.to_string()))?;
            let rows = stmt
                .query_map([], row_to_session)
                .map_err(|e| Error::Store(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Store(e.to_string()))?);
            }
            Ok(out)
        })
    }

    /// 改标题。
    pub fn rename_session(&self, id: &SessionId, title: &str) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title, id.as_str()],
            )
            .map_err(|e| Error::Store(format!("改标题失败: {e}")))?;
            Ok(())
        })
    }

    /// 记住这个会话用哪个模型（`provider/model`）。
    ///
    /// 不碰 `updated_at`：切模型不是"有活动"，否则侧栏顺序会莫名其妙地跳。
    pub fn set_session_model(&self, id: &SessionId, model: &str) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET model = ?1 WHERE id = ?2",
                params![model, id.as_str()],
            )
            .map_err(|e| Error::Store(format!("更新会话模型失败: {e}")))?;
            Ok(())
        })
    }

    /// 设置会话级预设。空串等于清空。
    ///
    /// 只写库，不动内存里的会话副本：下一次 `run_task` 会重新读，
    /// 所以下一个任务就生效，不必重启。
    pub fn set_session_instructions(&self, id: &SessionId, text: &str) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET instructions = ?2 WHERE id = ?1",
                params![id.as_str(), text],
            )
            .map_err(|e| Error::Store(format!("保存会话预设失败: {e}")))?;
            Ok(())
        })
    }

    /// 记住这个会话的运行模式。
    pub fn set_session_mode(&self, id: &SessionId, mode: zex_core::RunMode) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET mode = ?1 WHERE id = ?2",
                params![mode_str(mode), id.as_str()],
            )
            .map_err(|e| Error::Store(format!("更新会话模式失败: {e}")))?;
            Ok(())
        })
    }

    /// 触摸会话的最后活动时间。
    pub fn touch_session(&self, id: &SessionId) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![now(), id.as_str()],
            )
            .map_err(|e| Error::Store(format!("更新会话时间失败: {e}")))?;
            Ok(())
        })
    }

    /// 删除会话（级联删消息）。
    pub fn delete_session(&self, id: &SessionId) -> Result<()> {
        self.with_conn(|c| {
            c.execute("DELETE FROM sessions WHERE id = ?1", params![id.as_str()])
                .map_err(|e| Error::Store(format!("删除会话失败: {e}")))?;
            Ok(())
        })
    }
}

/// 从库里读出来的模式字符串转回枚举。
///
/// 认不出来一律按 Normal：宁可多问一次，也不要因为一个坏值
/// 静默变成"少问一次"。
fn parse_mode(raw: String) -> zex_core::RunMode {
    match raw.as_str() {
        "plan" => zex_core::RunMode::Plan,
        "auto_edit" => zex_core::RunMode::AutoEdit,
        "full_access" => zex_core::RunMode::FullAccess,
        // `normal` 是增加四档之前写入的旧值，等同于现在的「变更前确认」
        _ => zex_core::RunMode::Confirm,
    }
}

/// 枚举转存库字符串。
fn mode_str(mode: zex_core::RunMode) -> &'static str {
    match mode {
        zex_core::RunMode::Confirm => "confirm",
        zex_core::RunMode::AutoEdit => "auto_edit",
        zex_core::RunMode::Plan => "plan",
        zex_core::RunMode::FullAccess => "full_access",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 预设默认空、能存能取、能清空。
    #[test]
    fn session_instructions_roundtrip() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("预设", "deepseek-chat", "/tmp").unwrap();
        // 新会话没有预设：空串而不是 None，读的地方不用分两种情况
        assert_eq!(ses.instructions, "");
        assert_eq!(s.get_session(&ses.id).unwrap().unwrap().instructions, "");

        s.set_session_instructions(&ses.id, "只做代码审查，不要改文件")
            .unwrap();
        assert_eq!(
            s.get_session(&ses.id).unwrap().unwrap().instructions,
            "只做代码审查，不要改文件"
        );

        // 清空后回到空串
        s.set_session_instructions(&ses.id, "").unwrap();
        assert_eq!(s.get_session(&ses.id).unwrap().unwrap().instructions, "");
    }

    /// 预设不能漏到别的会话上 —— 这是"按会话隔离"的最低要求。
    #[test]
    fn instructions_are_isolated_per_session() {
        let s = Store::in_memory().unwrap();
        let a = s.create_session("A", "m", "/tmp").unwrap();
        let b = s.create_session("B", "m", "/tmp").unwrap();
        s.set_session_instructions(&a.id, "A 的预设").unwrap();

        assert_eq!(
            s.get_session(&a.id).unwrap().unwrap().instructions,
            "A 的预设"
        );
        assert_eq!(s.get_session(&b.id).unwrap().unwrap().instructions, "");
    }

    #[test]
    fn session_mode_defaults_to_normal_and_roundtrips() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("模式", "deepseek-chat", "/tmp").unwrap();
        // 新会话默认按风险确认，不是"啥都放行"
        assert_eq!(
            s.get_session(&ses.id).unwrap().unwrap().mode,
            zex_core::RunMode::Confirm
        );

        s.set_session_mode(&ses.id, zex_core::RunMode::Plan)
            .unwrap();
        assert_eq!(
            s.get_session(&ses.id).unwrap().unwrap().mode,
            zex_core::RunMode::Plan
        );

        // 列表查询也要带上，否则切会话时读不回来
        let listed = s.list_visible_sessions(10).unwrap();
        assert_eq!(listed[0].mode, zex_core::RunMode::Plan);
    }

    #[test]
    fn set_session_model_persists() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("模型", "deepseek-chat", "/tmp").unwrap();
        s.set_session_model(&ses.id, "deepseek/deepseek-reasoner")
            .unwrap();
        assert_eq!(
            s.get_session(&ses.id).unwrap().unwrap().model,
            "deepseek/deepseek-reasoner"
        );
    }

    #[test]
    fn create_and_read_back() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("测试", "deepseek-chat", "/tmp").unwrap();
        let got = s.get_session(&ses.id).unwrap().unwrap();
        assert_eq!(got.title, "测试");
        assert_eq!(got.model, "deepseek-chat");
    }

    /// 子智能体占的会话不该出现在用户的会话列表里。
    #[test]
    fn visible_sessions_hide_subagent_sessions() {
        let s = Store::in_memory().unwrap();
        let mine = s.create_session("我的对话", "m", "/tmp").unwrap();
        let child = s.create_session("子智能体 · coder-1", "m", "/tmp").unwrap();
        s.upsert_sub_agent(
            "coder-1",
            "coder",
            "干活",
            child.id.as_str(),
            mine.id.as_str(),
            crate::subagents::SubAgentState::Running,
            None,
        )
        .unwrap();

        let all = s.list_sessions(20).unwrap();
        assert_eq!(all.len(), 2, "底层还是要能查到全部");

        let visible = s.list_visible_sessions(20).unwrap();
        assert_eq!(visible.len(), 1, "侧栏只该看到自己的会话");
        assert_eq!(visible[0].id, mine.id);
    }

    #[test]
    fn missing_session_returns_none() {
        let s = Store::in_memory().unwrap();
        assert!(s.get_session(&SessionId::new("nope")).unwrap().is_none());
    }

    #[test]
    fn list_is_ordered_by_recency() {
        let s = Store::in_memory().unwrap();
        let a = s.create_session("a", "m", "/tmp").unwrap();
        let b = s.create_session("b", "m", "/tmp").unwrap();
        // 显式 touch a，让它的 updated_at 更新
        std::thread::sleep(std::time::Duration::from_millis(1100));
        s.touch_session(&a.id).unwrap();
        let list = s.list_sessions(10).unwrap();
        assert_eq!(list[0].id, a.id);
        assert_eq!(list[1].id, b.id);
    }

    #[test]
    fn rename_works() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("old", "m", "/tmp").unwrap();
        s.rename_session(&ses.id, "new").unwrap();
        assert_eq!(s.get_session(&ses.id).unwrap().unwrap().title, "new");
    }

    #[test]
    fn merging_moves_messages_and_drops_the_empty_shell() {
        // 绑定动作靠它：绑定前飞书消息在 im-<chat>，绑定后要归到用户会话
        let s = Store::in_memory().unwrap();
        let target = s.create_session("我的会话", "m", "/tmp").unwrap();
        let derived = SessionId::from("im-oc_x");
        s.ensure_session(&derived, "飞书 · 群", "m", "/tmp")
            .unwrap();
        s.append_message(&derived, &zex_core::Message::user("手机上说的"), 1)
            .unwrap();
        s.append_message(&target.id, &zex_core::Message::user("电脑上说的"), 1)
            .unwrap();

        let moved = s.merge_session(&derived, &target.id).unwrap();
        assert_eq!(moved, 1, "应该搬走 1 条");
        assert!(s.get_session(&derived).unwrap().is_none(), "空壳要删掉");
        // 目标会话的消息数变多，标题保持用户起的
        assert_eq!(s.load_messages(&target.id).unwrap().len(), 2);
        assert_eq!(
            s.get_session(&target.id).unwrap().unwrap().title,
            "我的会话",
            "合并不能改目标会话的标题"
        );
        // 侧栏只剩一条
        let visible = s.list_visible_sessions(20).unwrap();
        assert_eq!(visible.len(), 1);
    }

    #[test]
    fn merging_a_session_into_itself_is_a_noop() {
        let s = Store::in_memory().unwrap();
        let a = s.create_session("a", "m", "/tmp").unwrap();
        s.append_message(&a.id, &zex_core::Message::user("x"), 1)
            .unwrap();
        assert_eq!(s.merge_session(&a.id, &a.id).unwrap(), 0);
        assert_eq!(s.load_messages(&a.id).unwrap().len(), 1);
    }

    #[test]
    fn im_sessions_show_up_in_the_sidebar() {
        // IM 会话要能点进去看：手机上说过的对话，人在电脑前时
        // 也得能读到，否则"双向同步"只走了一半
        let s = Store::in_memory().unwrap();
        let chat = s.create_session("聊天", "m", "/tmp").unwrap();
        let im_sess = SessionId::from("im-oc_abc123");
        s.ensure_session(&im_sess, "飞书 · abc123", "m", "/tmp")
            .unwrap();

        let visible = s.list_visible_sessions(20).unwrap();
        assert!(visible.iter().any(|x| x.id == chat.id), "普通会话应该在");
        assert!(
            visible.iter().any(|x| x.id == im_sess),
            "IM 会话也要在列表里，不然切不过去"
        );
    }

    #[test]
    fn im_sessions_are_listable_for_diagnostics() {
        // 不进侧栏，但必须查得到 —— 否则"哪个聊天对应哪个会话"
        // 只能去翻数据库
        let s = Store::in_memory().unwrap();
        let _chat = s.create_session("普通", "m", "/tmp").unwrap();
        let im = SessionId::from("im-oc_deadbeef");
        s.ensure_session(&im, "飞书 · 测试群", "m", "/tmp").unwrap();

        let im_only = s.list_im_sessions().unwrap();
        assert_eq!(im_only.len(), 1);
        assert_eq!(im_only[0].id, im);
        assert_eq!(im_only[0].title, "飞书 · 测试群");
        // 反推 chat_id：界面就是把 im- 前缀切掉
        assert_eq!(
            im_only[0].id.as_str().trim_start_matches("im-"),
            "oc_deadbeef"
        );
    }

    /// 自动任务的会话不进侧栏：它在「自动任务」页里按任务查看。
    /// 混进会话列表只会把用户真正在聊的那些挤下去。
    #[test]
    fn automation_sessions_are_hidden_from_the_list() {
        use crate::automations::{Automation, OnMissed, Profile, Schedule};

        let s = Store::in_memory().unwrap();
        let chat = s.create_session("聊天", "m", "/tmp").unwrap();
        let auto_sess = s.create_session("自动", "m", "/tmp").unwrap();

        let a = Automation {
            id: "a1".into(),
            name: "自动".into(),
            raw_input: None,
            schedule: Schedule::Daily { hour: 9, minute: 0 },
            prompt: "x".into(),
            session_id: Some(auto_sess.id.to_string()),
            model: None,
            profile: Profile::ReadOnly,
            scope: None,
            suggested_scope: None,
            on_missed: OnMissed::Skip,
            enabled: true,
            last_run_at: None,
            next_run_at: 0,
            last_status: None,
            created_at: 0,
        };
        s.create_automation(&a).unwrap();

        let visible = s.list_visible_sessions(20).unwrap();
        assert!(visible.iter().any(|x| x.id == chat.id), "普通会话应该在");
        assert!(
            !visible.iter().any(|x| x.id == auto_sess.id),
            "定时任务的会话不该出现在列表里"
        );
        // 但它仍然存在，只是不在侧栏
        assert!(s.get_session(&auto_sess.id).unwrap().is_some());
    }

    #[test]
    fn delete_removes_session() {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("x", "m", "/tmp").unwrap();
        s.delete_session(&ses.id).unwrap();
        assert!(s.get_session(&ses.id).unwrap().is_none());
    }
}
