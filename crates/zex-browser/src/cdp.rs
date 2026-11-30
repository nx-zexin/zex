//! Chrome DevTools Protocol 的最小客户端。
//!
//! 只做三件事：连上 WebSocket、按 id 收发命令、把结果交给调用方。
//! 不引 `chromiumoxide` 那种重型封装 —— 它把整个协议搬成了 Rust 类型，
//! 而我们只用得上 `Page` / `Runtime` / `Input` 三个域里的十来个方法，
//! 为此背上一个大依赖、还要跟着它的版本走，不划算。
//!
//! # 为什么响应要按 id 配对
//!
//! CDP 是一条双向通道：多个命令可以同时在飞，服务端按任意顺序回。
//! 不配对的话，两个并发调用会互相吃掉对方的结果 —— 这是个会静默出错、
//! 只在页面复杂时才暴露的 bug。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use zex_core::{Error, Result};

/// 单条命令的超时。
///
/// 30 秒：`Page.navigate` 在慢站点上能卡十几秒，太短会误判成"浏览器挂了"；
/// 太长则一次卡死会让整个任务停住。
pub const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// 一条已建立的 CDP 连接。
pub struct Cdp {
    /// 发往写入任务的消息队列。
    tx: mpsc::Sender<Message>,
    /// 下一条命令的 id。
    next_id: AtomicU64,
    /// 还没收到响应的命令。
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
}

impl Cdp {
    /// 连接一个页面级的 WebSocket 端点。
    ///
    /// `ws_url` 形如 `ws://127.0.0.1:9222/devtools/page/ABC...`，
    /// 由 [`crate::launch`] 从 `/json/list` 里取出来。
    pub async fn connect(ws_url: &str) -> Result<Self> {
        let (stream, _resp) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| Error::Other(format!("连接 CDP 端点失败: {e}")))?;

        let (mut sink, mut source) = stream.split();
        let (tx, mut rx) = mpsc::channel::<Message>(64);

        // 写入任务：所有命令都从这里出去，避免多个调用方直接抢 sink
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_for_reader = Arc::clone(&pending);

        tokio::spawn(async move {
            while let Some(msg) = source.next().await {
                let Ok(Message::Text(text)) = msg else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let Some(id) = value.get("id").and_then(Value::as_u64) else {
                    // 没有 id 的是事件通知（Page.loadEventFired 之类）。
                    // 目前没有订阅方，丢掉即可 —— 需要时再加广播。
                    continue;
                };
                let waiter = pending_for_reader.lock().await.remove(&id);
                if let Some(waiter) = waiter {
                    let _ = waiter.send(result_of(&value));
                }
            }
            // 连接断了：把所有还在等的调用立刻叫醒。
            // 不这么做的话，它们要各自等到超时才返回 —— 一次断线
            // 会让整个任务的十几秒都卡在"等一个永远不会来的响应"上。
            let mut guard = pending_for_reader.lock().await;
            for (_, waiter) in guard.drain() {
                let _ = waiter.send(Err(Error::Other("CDP 连接已断开".into())));
            }
        });

        Ok(Cdp {
            tx,
            next_id: AtomicU64::new(1),
            pending,
        })
    }

    /// 发一条命令并等它的结果。
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = json!({"id": id, "method": method, "params": params}).to_string();
        if let Err(e) = self.tx.send(Message::Text(payload.into())).await {
            self.pending.lock().await.remove(&id);
            return Err(Error::Other(format!("发送 CDP 命令失败: {e}")));
        }

        match tokio::time::timeout(CALL_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(Error::Other("CDP 响应通道已关闭".into())),
            Err(_) => {
                // 超时的那条要从 pending 里摘掉，否则服务端真回包时
                // 会往一个没人等的 channel 里塞 —— 不泄漏内存
                self.pending.lock().await.remove(&id);
                Err(Error::Other(format!(
                    "CDP 命令 {method} 超时（{}s 无响应）",
                    CALL_TIMEOUT.as_secs()
                )))
            }
        }
    }

    /// 调用一个"只关心成功与否"的命令。
    pub async fn call_unit(&self, method: &str, params: Value) -> Result<()> {
        self.call(method, params).await.map(|_| ())
    }
}

/// 把 CDP 的响应体拆成 `Ok(结果)` 或 `Err(协议错误)`。
///
/// CDP 的失败也是 200 级的 JSON：`{"id":1,"error":{"code":-32601,...}}`。
/// 不查 `error` 字段的话，失败会被当成成功、结果是个 `null`。
fn result_of(value: &Value) -> Result<Value> {
    if let Some(err) = value.get("error") {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(Error::Other(format!("CDP 错误 {code}: {message}")));
    }
    Ok(value.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::result_of;
    use serde_json::json;

    #[test]
    fn unwraps_result_payload() {
        let v = json!({"id": 1, "result": {"frameId": "F"}});
        assert_eq!(result_of(&v).unwrap()["frameId"], "F");
    }

    /// CDP 的失败也是普通 JSON，不查 `error` 会静默变成"成功但结果为 null"。
    #[test]
    fn surfaces_protocol_error() {
        let v = json!({"id": 1, "error": {"code": -32601, "message": "wasn't found"}});
        let err = result_of(&v).unwrap_err().to_string();
        assert!(err.contains("-32601"), "错误里要带协议码，实际是 {err}");
        assert!(err.contains("wasn't found"));
    }

    /// 有些命令本来就没有 result（`Page.enable` 之类），
    /// 没有 result 和失败是两回事。
    #[test]
    fn missing_result_is_success() {
        let v = json!({"id": 7});
        assert_eq!(result_of(&v).unwrap(), json!(null));
    }
}
