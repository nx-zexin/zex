//! 白板：多智能体在一轮任务里共享的黑板。
//!
//! 为什么需要它：几个子智能体同时干活时，彼此看不见对方 —— 层级是单向的，
//! 兄弟之间没有通道（见 `zex-agent::subagent` 的说明）。父 agent 要汇总、
//! 要传递约束，只能靠自己的上下文复述一遍，一轮下来就把窗口吃掉了。
//! 白板提供一个所有参与者都能读写的公共位置，写一次、大家都能看到。
//!
//! 三条约束决定了这里的表结构：
//!
//! 1. **按会话隔离** —— 白板属于"派生这些 agent 的那个会话"，不是全局的。
//!    两个会话同时干活，各自的讨论内容不能串味。
//! 2. **要持久化** —— 进程被杀、窗口关掉，白板上的结论不该跟着消失；
//!    重启后还能回看"当时它们商量了什么"。
//! 3. **有生命周期** —— 一轮任务结束后白板关闭，下次需要再开一块新的。
//!    永不关闭的话，白板上会堆着上周的讨论，读一次就把上下文填满。

use rusqlite::params;
use serde::{Deserialize, Serialize};
use zex_core::{Error, Result};

use crate::{Store, now};

/// 一块白板。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// 白板 id。
    pub id: String,
    /// 归属的会话（根会话，不是子智能体自己的）。
    pub session_id: String,
    /// 创建时间（unix 秒）。
    pub created_at: i64,
    /// 关闭时间。`None` 表示还开着。
    pub closed_at: Option<i64>,
}

/// 白板上的一条留言。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// 递增序号，块内唯一。模型据此判断"哪条是新的"。
    pub seq: i64,
    /// 谁写的（agent 名，或 `parent`）。
    pub author: String,
    /// 内容（纯文本，调用方决定格式）。
    pub content: String,
    /// 写入时间（unix 秒）。
    pub created_at: i64,
}

impl Store {
    /// 取这个会话当前开着的白板。
    pub fn active_board(&self, session: &str) -> Result<Option<Board>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, created_at, closed_at
                     FROM whiteboards
                     WHERE session_id = ?1 AND closed_at IS NULL
                     ORDER BY created_at DESC LIMIT 1",
                )
                .map_err(|e| Error::Store(format!("查白板失败: {e}")))?;
            let mut rows = stmt
                .query_map(params![session], row_to_board)
                .map_err(|e| Error::Store(format!("查白板失败: {e}")))?;
            match rows.next() {
                Some(r) => Ok(Some(
                    r.map_err(|e| Error::Store(format!("解析白板失败: {e}")))?,
                )),
                None => Ok(None),
            }
        })
    }

    /// 拿到这个会话的白板，没有就开一块。
    ///
    /// 懒创建而不是在会话开始时预建：绝大多数轮次用不到白板，
    /// 每次开会话就插一行只会留下一堆空记录。
    pub fn open_board(&self, session: &str) -> Result<Board> {
        if let Some(board) = self.active_board(session)? {
            return Ok(board);
        }
        let board = Board {
            id: format!("wb_{}", zex_core::SessionId::generate().as_str()),
            session_id: session.to_string(),
            created_at: now(),
            closed_at: None,
        };
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO whiteboards (id, session_id, created_at, closed_at)
                 VALUES (?1, ?2, ?3, NULL)",
                params![board.id, board.session_id, board.created_at],
            )
            .map_err(|e| Error::Store(format!("建白板失败: {e}")))?;
            Ok(())
        })?;
        Ok(board)
    }

    /// 关闭这个会话当前的白板。
    ///
    /// 返回被关掉的那块；本来就没开则返回 `None`。
    pub fn close_board(&self, session: &str) -> Result<Option<Board>> {
        let Some(board) = self.active_board(session)? else {
            return Ok(None);
        };
        let closed_at = now();
        self.with_conn(|conn| {
            conn.execute(
                "UPDATE whiteboards SET closed_at = ?1 WHERE id = ?2",
                params![closed_at, board.id],
            )
            .map_err(|e| Error::Store(format!("关闭白板失败: {e}")))?;
            Ok(())
        })?;
        Ok(Some(Board {
            closed_at: Some(closed_at),
            ..board
        }))
    }

    /// 往白板上写一条。
    ///
    /// 白板已关闭时**不写**：关闭意味着这轮任务已经结束，再往上贴
    /// 只会让下次读的人分不清"哪些是这次讨论的"。调用方应当重新开一块。
    pub fn post_note(&self, board: &str, author: &str, content: &str) -> Result<Note> {
        let created_at = now();
        let seq = self.with_conn(|conn| {
            let closed: Option<i64> = conn
                .query_row(
                    "SELECT closed_at FROM whiteboards WHERE id = ?1",
                    params![board],
                    |r| r.get(0),
                )
                .map_err(|e| Error::Store(format!("查白板失败: {e}")))?;
            if closed.is_some() {
                return Err(Error::Store("白板已关闭，请重新开一块".into()));
            }
            conn.execute(
                "INSERT INTO whiteboard_notes (board_id, author, content, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![board, author, content, created_at],
            )
            .map_err(|e| Error::Store(format!("写白板失败: {e}")))?;
            Ok(conn.last_insert_rowid())
        })?;
        Ok(Note {
            seq,
            author: author.to_string(),
            content: content.to_string(),
            created_at,
        })
    }

    /// 读白板。`after` 给定时只返回序号更大的（增量读）。
    pub fn notes(&self, board: &str, after: Option<i64>) -> Result<Vec<Note>> {
        let after = after.unwrap_or(0);
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT seq, author, content, created_at
                     FROM whiteboard_notes
                     WHERE board_id = ?1 AND seq > ?2
                     ORDER BY seq ASC",
                )
                .map_err(|e| Error::Store(format!("读白板失败: {e}")))?;
            let rows = stmt
                .query_map(params![board, after], |r| {
                    Ok(Note {
                        seq: r.get(0)?,
                        author: r.get(1)?,
                        content: r.get(2)?,
                        created_at: r.get(3)?,
                    })
                })
                .map_err(|e| Error::Store(format!("读白板失败: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Store(format!("解析留言失败: {e}")))?);
            }
            Ok(out)
        })
    }

    /// 某个会话历史上的白板（含已关闭的），新的在前。
    pub fn list_boards(&self, session: &str, limit: usize) -> Result<Vec<Board>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, created_at, closed_at
                     FROM whiteboards WHERE session_id = ?1
                     ORDER BY created_at DESC LIMIT ?2",
                )
                .map_err(|e| Error::Store(format!("查白板失败: {e}")))?;
            let rows = stmt
                .query_map(params![session, limit as i64], row_to_board)
                .map_err(|e| Error::Store(format!("查白板失败: {e}")))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|e| Error::Store(format!("解析白板失败: {e}")))?);
            }
            Ok(out)
        })
    }
}

fn row_to_board(r: &rusqlite::Row<'_>) -> rusqlite::Result<Board> {
    Ok(Board {
        id: r.get(0)?,
        session_id: r.get(1)?,
        created_at: r.get(2)?,
        closed_at: r.get(3)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Store {
        Store::in_memory().expect("内存库")
    }

    /// 同一个会话反复取，拿到的必须是同一块 —— 否则每次调用
    /// 都换一块新的，谁也读不到别人写的东西。
    #[test]
    fn open_is_idempotent_per_session() {
        let s = store();
        let a = s.open_board("ses_a").unwrap();
        let b = s.open_board("ses_a").unwrap();
        assert_eq!(a.id, b.id, "同一会话应复用同一块白板");
    }

    /// 不同会话各有一块，内容不串。
    #[test]
    fn sessions_get_separate_boards() {
        let s = store();
        let a = s.open_board("ses_a").unwrap();
        let b = s.open_board("ses_b").unwrap();
        assert_ne!(a.id, b.id);
        s.post_note(&a.id, "planner", "A 的结论").unwrap();
        s.post_note(&b.id, "planner", "B 的结论").unwrap();
        let na = s.notes(&a.id, None).unwrap();
        let nb = s.notes(&b.id, None).unwrap();
        assert_eq!(na.len(), 1);
        assert_eq!(nb.len(), 1);
        assert_eq!(na[0].content, "A 的结论");
        assert_eq!(nb[0].content, "B 的结论");
    }

    /// 关闭之后不再往里写：那会让下一次读的人分不清是不是这次讨论的。
    #[test]
    fn closed_board_refuses_writes() {
        let s = store();
        let b = s.open_board("ses_a").unwrap();
        assert!(s.close_board("ses_a").unwrap().is_some());
        let err = s.post_note(&b.id, "coder", "迟到的结论").unwrap_err();
        assert!(err.to_string().contains("已关闭"), "{err}");
    }

    /// 关掉再取，得到的是一块**新的**白板，内容从空开始。
    #[test]
    fn reopen_after_close_starts_fresh() {
        let s = store();
        let first = s.open_board("ses_a").unwrap();
        s.post_note(&first.id, "planner", "上一轮的结论").unwrap();
        s.close_board("ses_a").unwrap();

        let second = s.open_board("ses_a").unwrap();
        assert_ne!(first.id, second.id, "应当是新的一块");
        assert!(
            s.notes(&second.id, None).unwrap().is_empty(),
            "新白板应当为空"
        );
        // 旧白板的内容没丢，还能回溯
        assert_eq!(s.notes(&first.id, None).unwrap().len(), 1);
    }

    /// 增量读：只拿 `after` 之后的。
    #[test]
    fn notes_support_incremental_read() {
        let s = store();
        let b = s.open_board("ses_a").unwrap();
        s.post_note(&b.id, "a", "第一条").unwrap();
        s.post_note(&b.id, "b", "第二条").unwrap();
        let all = s.notes(&b.id, None).unwrap();
        assert_eq!(all.len(), 2);
        let tail = s.notes(&b.id, Some(all[0].seq)).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].content, "第二条");
    }

    /// 没开过白板时关闭是空操作，不该报错。
    #[test]
    fn closing_without_board_is_noop() {
        let s = store();
        assert!(s.close_board("ses_none").unwrap().is_none());
        assert!(s.active_board("ses_none").unwrap().is_none());
    }
}
