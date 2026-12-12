//! 消息读写。
//!
//! `payload` 存 `Message` 的 JSON：消息结构会演进（thinking / images /
//! tool_calls），每变一次就改表结构不可持续。

use rusqlite::params;
use zex_core::message::{ImageRef, Part};
use zex_core::{Error, Message, Result, SessionId};

use crate::{Store, now};

/// 一条落库的消息（含存储元信息）。
#[derive(Debug, Clone)]
pub struct StoredMessage {
    /// 自增主键，可用于断点续跑定位。
    pub row_id: i64,
    /// 消息本体。
    pub message: Message,
    /// token 估算（落库时的值，不是事后重算）。
    pub tokens: i64,
    /// 写入时间。
    pub created_at: i64,
}

impl Store {
    /// 自 `since`（unix 秒）起的用量：消息条数与 token 合计。
    ///
    /// 给工作台卡片用的粗统计。不做按模型/会话的分组 —— 那需要 JOIN
    /// 会话表，而卡片上通常只显示一个总数。
    pub fn usage_since(&self, since: i64) -> Result<(u64, u64)> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*), COALESCE(SUM(tokens), 0) FROM messages WHERE created_at >= ?1",
                rusqlite::params![since],
                |r| {
                    let n: i64 = r.get(0)?;
                    let t: i64 = r.get(1)?;
                    Ok((n.max(0) as u64, t.max(0) as u64))
                },
            )
            .map_err(|e| Error::Store(format!("统计用量失败: {e}")))
        })
    }

    /// 把历史消息里内联的 base64 图片搬进 blob 存储，payload 只留引用。
    ///
    /// 返回搬走的图片张数。**幂等**：已经是引用的记录会被跳过，
    /// 跑两次不会把同一张图搬两遍。
    ///
    /// 搬完之后数据库该缩一截 —— 但 SQLite 不会自己把空出来的页还给
    /// 文件系统，得再 [`vacuum`](Self::vacuum) 一次。
    pub fn externalize_inline_images(&self) -> Result<usize> {
        // 先用 SQL 粗筛：只有提到 image、且还没带 blob: 引用的行才可能有活干。
        // 全表两万多行，逐行反序列化不划算。
        let rows: Vec<(i64, String)> = self.with_conn(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, payload FROM messages
                     WHERE payload LIKE '%\"type\":\"image\"%'
                       AND payload NOT LIKE '%\"blob_id\":\"blob:%'",
                )
                .map_err(|e| Error::Store(format!("查内联图片失败: {e}")))?;
            let it = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|e| Error::Store(format!("读内联图片失败: {e}")))?;
            it.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| Error::Store(format!("读内联图片失败: {e}")))
        })?;

        let mut moved = 0usize;
        for (row_id, payload) in rows {
            // 只处理用户消息：图片只出现在这里，别的类型原样不动
            let Ok(Message::User { content }) = serde_json::from_str::<Message>(&payload) else {
                continue;
            };
            let mut changed = false;
            let new_content: Vec<Part> = content
                .into_iter()
                .map(|p| match p {
                    Part::Image(img) if !crate::blob::BlobStore::is_ref(&img.blob_id) => {
                        let Some(bytes) = crate::blob::base64_decode(&img.blob_id) else {
                            tracing::warn!(
                                target: "zex::store",
                                row = row_id,
                                "图片 base64 解不开，原样保留"
                            );
                            return Part::Image(img);
                        };
                        match self.blobs().put(&bytes) {
                            Ok(blob_id) => {
                                changed = true;
                                moved += 1;
                                Part::Image(ImageRef {
                                    media_type: img.media_type,
                                    blob_id,
                                })
                            }
                            Err(e) => {
                                tracing::warn!(
                                    target: "zex::store",
                                    row = row_id,
                                    error = %e,
                                    "图片落盘失败，原样保留"
                                );
                                Part::Image(img)
                            }
                        }
                    }
                    other => other,
                })
                .collect();
            if !changed {
                continue;
            }
            let json = serde_json::to_string(&Message::User {
                content: new_content,
            })
            .map_err(|e| Error::Store(format!("序列化消息失败: {e}")))?;
            self.with_conn(|c| {
                c.execute(
                    "UPDATE messages SET payload = ?1 WHERE id = ?2",
                    params![json, row_id],
                )
                .map_err(|e| Error::Store(format!("回写消息失败: {e}")))
            })?;
        }
        Ok(moved)
    }

    /// 给整个库留一份快照。
    ///
    /// 用 `VACUUM INTO` 而不是复制文件：WAL 模式下直接 copy 主库文件
    /// 拿不到 WAL 里那部分已提交的改动，等于备份了一个旧状态。
    /// 这个方式生成的是一致快照。
    pub fn snapshot_to(&self, path: &std::path::Path) -> Result<()> {
        let p = path.to_string_lossy().replace('\'', "''");
        self.with_conn(|c| {
            c.execute_batch(&format!("VACUUM INTO '{p}'"))
                .map_err(|e| Error::Store(format!("备份失败: {e}")))
        })
    }

    /// 整理数据库文件，把空闲页还给文件系统。
    ///
    /// 搬走图片之后必须跑一次，否则文件大小一点不变 —— SQLite 只是把
    /// 腾出来的页标成空闲，留给下次写入复用。
    pub fn vacuum(&self) -> Result<()> {
        self.with_conn(|c| {
            c.execute_batch("VACUUM")
                .map_err(|e| Error::Store(format!("VACUUM 失败: {e}")))
        })
    }

    /// 追加一条消息。
    pub fn append_message(
        &self,
        session: &SessionId,
        message: &Message,
        tokens: usize,
    ) -> Result<i64> {
        let payload = serde_json::to_string(message)
            .map_err(|e| Error::Store(format!("序列化消息失败: {e}")))?;
        let role = format!("{:?}", message.role()).to_lowercase();
        let ts = now();

        self.with_conn(|c| {
            c.execute(
                "INSERT INTO messages (session_id, role, payload, tokens, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session.as_str(), role, payload, tokens as i64, ts],
            )
            .map_err(|e| Error::Store(format!("写入消息失败: {e}")))?;
            let id = c.last_insert_rowid();
            c.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![ts, session.as_str()],
            )
            .map_err(|e| Error::Store(format!("更新会话时间失败: {e}")))?;
            Ok(id)
        })
    }

    /// 读取一个会话的全部消息（按写入顺序）。
    pub fn load_messages(&self, session: &SessionId) -> Result<Vec<StoredMessage>> {
        self.with_conn(|c| {
            let mut stmt = c
                .prepare(
                    "SELECT id, payload, tokens, created_at FROM messages
                     WHERE session_id = ?1 ORDER BY id ASC",
                )
                .map_err(|e| Error::Store(e.to_string()))?;
            let rows = stmt
                .query_map(params![session.as_str()], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                })
                .map_err(|e| Error::Store(e.to_string()))?;

            let mut out = Vec::new();
            for row in rows {
                let (row_id, payload, tokens, created_at) =
                    row.map_err(|e| Error::Store(e.to_string()))?;
                // 单条坏数据不应让整个会话不可读：跳过并告警
                match serde_json::from_str::<Message>(&payload) {
                    Ok(message) => out.push(StoredMessage {
                        row_id,
                        message,
                        tokens,
                        created_at,
                    }),
                    Err(e) => {
                        tracing::warn!(row_id, error = %e, "消息反序列化失败，已跳过");
                    }
                }
            }
            Ok(out)
        })
    }

    /// 消息条数。
    /// 会话累计 token。
    ///
    /// 只用于界面展示（恢复会话时至少不是 0），不参与压缩判断 ——
    /// 那必须用本地全量估算，混用会双重计数。
    pub fn session_tokens(&self, session: &SessionId) -> Result<i64> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COALESCE(SUM(tokens), 0) FROM messages WHERE session_id = ?1",
                params![session.as_str()],
                |r| r.get(0),
            )
            .map_err(|e| Error::Store(format!("统计 token 失败: {e}")))
        })
    }

    /// 会话里的消息条数。
    pub fn count_messages(&self, session: &SessionId) -> Result<i64> {
        self.with_conn(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM messages WHERE session_id = ?1",
                params![session.as_str()],
                |r| r.get(0),
            )
            .map_err(|e| Error::Store(format!("计数失败: {e}")))
        })
    }

    /// 删除整个会话的消息（用于"清空对话"）。
    pub fn clear_messages(&self, session: &SessionId) -> Result<usize> {
        self.with_conn(|c| {
            let n = c
                .execute(
                    "DELETE FROM messages WHERE session_id = ?1",
                    params![session.as_str()],
                )
                .map_err(|e| Error::Store(format!("清空失败: {e}")))?;
            Ok(n)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zex_core::{Part, ToolCall, ToolCallId};

    fn setup() -> (Store, SessionId) {
        let s = Store::in_memory().unwrap();
        let ses = s.create_session("t", "m", "/tmp").unwrap();
        (s, ses.id)
    }

    #[test]
    fn append_and_load_roundtrip() {
        let (s, sid) = setup();
        s.append_message(&sid, &Message::user("hello"), 10).unwrap();
        s.append_message(&sid, &Message::system("sys"), 5).unwrap();
        let msgs = s.load_messages(&sid).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].message.text(), "hello");
        assert_eq!(msgs[0].tokens, 10);
    }

    #[test]
    fn preserves_tool_calls() {
        let (s, sid) = setup();
        let m = Message::Assistant {
            content: vec![Part::text("ok")],
            tool_calls: vec![ToolCall {
                id: ToolCallId::new("c1"),
                name: "fs_read".into(),
                arguments: serde_json::json!({"path": "a"}),
            }],
        };
        s.append_message(&sid, &m, 20).unwrap();
        let back = &s.load_messages(&sid).unwrap()[0].message;
        assert_eq!(back, &m);
    }

    #[test]
    fn keeps_tool_artifacts() {
        // 截图路径存在 meta 里，跟着 payload 一起落库 ——
        // 这是"重开会话还能看到图"的存储侧保证
        let (s, sid) = setup();
        let m = Message::Tool {
            call_id: ToolCallId::new("c1"),
            name: Some("browser_screenshot".into()),
            content: "截图已保存".into(),
            is_error: false,
            meta: Some(serde_json::json!({
                "kind": "image",
                "source": "/home/u/.zex/shots/shot-7.png"
            })),
        };
        s.append_message(&sid, &m, 10).unwrap();
        let back = &s.load_messages(&sid).unwrap()[0].message;
        assert_eq!(back.image_source(), Some("/home/u/.zex/shots/shot-7.png"));
    }

    #[test]
    fn order_is_insertion_order() {
        let (s, sid) = setup();
        for i in 0..5 {
            s.append_message(&sid, &Message::user(format!("m{i}")), 1)
                .unwrap();
        }
        let msgs = s.load_messages(&sid).unwrap();
        let texts: Vec<String> = msgs.iter().map(|m| m.message.text()).collect();
        assert_eq!(texts, vec!["m0", "m1", "m2", "m3", "m4"]);
    }

    #[test]
    fn count_and_clear() {
        let (s, sid) = setup();
        s.append_message(&sid, &Message::user("a"), 1).unwrap();
        s.append_message(&sid, &Message::user("b"), 1).unwrap();
        assert_eq!(s.count_messages(&sid).unwrap(), 2);
        assert_eq!(s.clear_messages(&sid).unwrap(), 2);
        assert_eq!(s.count_messages(&sid).unwrap(), 0);
    }

    #[test]
    fn sessions_are_isolated() {
        let (s, a) = setup();
        let b = s.create_session("other", "m", "/tmp").unwrap().id;
        s.append_message(&a, &Message::user("in-a"), 1).unwrap();
        s.append_message(&b, &Message::user("in-b"), 1).unwrap();
        assert_eq!(s.load_messages(&a).unwrap().len(), 1);
        assert_eq!(s.load_messages(&b).unwrap()[0].message.text(), "in-b");
    }

    #[test]
    fn corrupt_payload_is_skipped_not_fatal() {
        let (s, sid) = setup();
        s.append_message(&sid, &Message::user("good"), 1).unwrap();
        // 手动插入一条坏数据
        s.with_conn(|c| {
            c.execute(
                "INSERT INTO messages (session_id, role, payload, tokens, created_at)
                 VALUES (?1, 'user', '{not json', 0, 0)",
                params![sid.as_str()],
            )
            .map_err(|e| Error::Store(e.to_string()))?;
            Ok(())
        })
        .unwrap();
        let msgs = s.load_messages(&sid).unwrap();
        assert_eq!(msgs.len(), 1, "坏数据应被跳过而不是让整个会话不可读");
    }
}

#[cfg(test)]
mod externalize_tests {
    use super::*;
    use crate::blob::BlobStore;

    /// 内联的 base64 图片要搬进 blob 存储，payload 只留引用。
    #[test]
    fn moves_inline_image_to_blob() {
        let store = Store::in_memory().expect("建库");
        let sid = store.create_session("", "m", "/tmp").expect("会话").id;
        // "abc" 的标准 base64
        let msg = Message::User {
            content: vec![
                Part::Text {
                    text: "看图".into(),
                },
                Part::Image(ImageRef {
                    media_type: "image/png".into(),
                    blob_id: "YWJj".into(),
                }),
            ],
        };
        store.append_message(&sid, &msg, 0).expect("写");

        let moved = store.externalize_inline_images().expect("迁移");
        assert_eq!(moved, 1, "该搬走一张图");

        let back = store.load_messages(&sid).expect("读回");
        let Message::User { content } = &back[0].message else {
            panic!("还该是用户消息");
        };
        let Some(Part::Image(img)) = content.get(1) else {
            panic!("图片还在");
        };
        assert!(
            BlobStore::is_ref(&img.blob_id),
            "应换成引用，实际 {}",
            img.blob_id
        );
        assert_eq!(
            store.blobs().get(&img.blob_id).expect("取").as_deref(),
            Some(&b"abc"[..]),
            "blob 里该是原字节"
        );
        // 文本没被动
        assert_eq!(content[0].as_text(), Some("看图"));
    }

    /// 跑第二遍不该再搬，也不该改坏已迁移的记录。
    #[test]
    fn is_idempotent() {
        let store = Store::in_memory().expect("建库");
        let sid = store.create_session("", "m", "/tmp").expect("会话").id;
        let msg = Message::User {
            content: vec![Part::Image(ImageRef {
                media_type: "image/png".into(),
                blob_id: "YWJj".into(),
            })],
        };
        store.append_message(&sid, &msg, 0).expect("写");
        assert_eq!(store.externalize_inline_images().expect("第一次"), 1);
        assert_eq!(
            store.externalize_inline_images().expect("第二次"),
            0,
            "幂等"
        );
    }

    /// 解不开的 base64 原样留着，别把消息弄坏。
    #[test]
    fn keeps_undecodable_payload() {
        let store = Store::in_memory().expect("建库");
        let sid = store.create_session("", "m", "/tmp").expect("会话").id;
        let msg = Message::User {
            content: vec![Part::Image(ImageRef {
                media_type: "image/png".into(),
                blob_id: "!!!!".into(),
            })],
        };
        store.append_message(&sid, &msg, 0).expect("写");
        assert_eq!(store.externalize_inline_images().expect("迁移"), 0);
        let back = store.load_messages(&sid).expect("读回");
        let Message::User { content } = &back[0].message else {
            unreachable!()
        };
        let Some(Part::Image(img)) = content.first() else {
            unreachable!()
        };
        assert_eq!(img.blob_id, "!!!!", "坏数据原样保留");
    }
}
