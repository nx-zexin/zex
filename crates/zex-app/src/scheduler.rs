//! 自动任务的调度循环。
//!
//! 一个 30 秒的 tick，每轮问数据库一句"谁到点了"，然后把任务派给内核。
//! 就这么多 —— 排队、并发、取消、审批、任务记录都是内核现成的。
//!
//! ## 为什么是轮询而不是 `sleep_until`
//!
//! 给每个任务算好下次时间再精确睡到那一刻，看起来很省，但笔记本合盖
//! 休眠 8 小时之后，醒来时的行为取决于平台实现；系统时间被改、时区变了，
//! 也各有各的错法。轮询只用"当前时间"这一个事实，这些情况行为都一致。
//! 计划的粒度是分钟，30 秒轮询完全够。
//!
//! ## 顺序：先推进，再派发
//!
//! 两次写之间崩溃，先推进最多丢一次执行；反过来会让同一个计划在重启后
//! 重跑一遍，而且是在上一次的产物上重跑。丢一次可以接受，重跑一次不可接受。

use std::time::Duration;

use chrono::Local;
use tokio::sync::mpsc;
use zex_core::{RunMode, SessionId, UiCommand};
use zex_store::{
    Store,
    automations::{Automation, Profile},
};

/// 轮询间隔。计划粒度是分钟，30 秒足够。
const TICK: Duration = Duration::from_secs(30);

/// 同一个 tick 里最多派发几个任务。
///
/// 十几个计划如果碰巧落在同一分钟（比如都是整点），会同时起十几个 agent
/// 打同一个 provider。这个上限只是防止这种情况，正常用不到。
const MAX_DISPATCH_PER_TICK: usize = 3;

/// 启动调度循环。
///
/// 循环活到进程结束（`cmd_tx` 关闭 / 内核没了才退出），所以调用方
/// 不需要持有句柄。
pub fn spawn(store: Store, cmd_tx: mpsc::Sender<UiCommand>) {
    tokio::spawn(async move {
        // 启动时先把"上一轮进程留下的 running 任务"清成失败。
        // 否则它们会永远挂在「正在执行」里，也会让重叠检查永远为真、
        // 把该跑的自动任务全部跳过。
        if let Ok(n) = store.fail_orphaned_running_tasks() {
            if n > 0 {
                tracing::info!(count = n, "启动时清理了上次未结束的任务");
            }
        }

        loop {
            tokio::time::sleep(TICK).await;
            if cmd_tx.is_closed() {
                // 内核已经退出，这个循环没有存在的意义了
                tracing::debug!("命令通道已关闭，调度循环退出");
                return;
            }
            tick_once(&store, &cmd_tx).await;
        }
    });
}

/// 跑一轮：把到点的都处理掉（派发或跳过）。
///
/// 单独抽出来是为了能直接测——不用起 tokio 运行时，也不用等 30 秒。
pub(crate) async fn tick_once(store: &Store, cmd_tx: &mpsc::Sender<UiCommand>) -> usize {
    let now = unix_now();
    let due = match store.due_automations(now) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(error = %e, "读取到期自动任务失败");
            return 0;
        }
    };

    let mut dispatched = 0;
    for a in due {
        if dispatched >= MAX_DISPATCH_PER_TICK {
            // 剩下的留到下一个 tick。它们的 next_run_at 没被推进，
            // 所以下一轮还会被扫到 —— 不需要额外的补偿逻辑
            break;
        }

        // 没有绑定会话的自动任务跑不了：内核按会话派发，没有会话就没有
        // history 也没有锁。正常路径下创建时就会建好会话，这里只是兜底
        let Some(session) = a.session_id.clone() else {
            tracing::warn!(automation = %a.name, "自动任务没有绑定会话，跳过");
            advance(store, &a, now, "skipped");
            continue;
        };

        // 上一次还没跑完就跳过这一轮。不排队：跑的是同一件事，
        // 堆起来只会得到一串重复执行
        match store.session_has_pending(&session) {
            Ok(true) => {
                tracing::info!(automation = %a.name, "上一次还在跑，跳过本轮");
                advance(store, &a, now, "skipped");
                continue;
            }
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, automation = %a.name, "检查会话待办失败，跳过");
                continue;
            }
        }

        // 命令要在推进之前构造好：构造失败（理论上上面已经拦过）不该
        // 把时间推掉，否则这一次执行就凭空消失了
        let Some(cmd) = command_for(&a) else {
            tracing::warn!(automation = %a.name, "自动任务没有绑定会话，跳过");
            advance(store, &a, now, "skipped");
            continue;
        };

        // 先推进，再派发 —— 见文件头的说明
        advance(store, &a, now, "dispatched");

        if cmd_tx.send(cmd).await.is_err() {
            tracing::warn!("内核通道已关闭，自动任务派发失败");
            return dispatched;
        }
        dispatched += 1;
        tracing::info!(automation = %a.name, "已派发自动任务");
    }
    dispatched
}

/// 构造派发命令。
///
/// 单独一个函数是因为**有两个入口**：调度循环到点派，和用户在卡片上点
/// 「立即运行」。两处各写一遍档位映射的话，迟早会漂成一个能写一个只能读。
pub fn command_for(a: &Automation) -> Option<UiCommand> {
    let session = a.session_id.clone()?;
    let (mode, scope) = match a.profile {
        Profile::ReadOnly => (RunMode::Plan, None),
        Profile::Full => (RunMode::FullAccess, None),
        Profile::Scoped => {
            let parsed = zex_core::scope::AutoScope::from_json(a.scope.as_deref().unwrap_or("{}"));
            if parsed.is_empty() {
                // 声明了 scoped 却没写任何范围：退化成只读，
                // 而不是"什么都不拦"
                (RunMode::Plan, None)
            } else {
                (RunMode::Confirm, Some(parsed))
            }
        }
    };
    Some(command_for_with(a, &session, mode, scope))
}

fn command_for_with(
    a: &Automation,
    session: &str,
    mode: RunMode,
    scope: Option<zex_core::scope::AutoScope>,
) -> UiCommand {
    UiCommand::UserPrompt {
        session: SessionId::from(session.to_string()),
        model: a.model.clone(),
        mode: Some(mode),
        thinking: None,
        text: a.prompt.clone(),
        attachments: Vec::new(),
        scope,
        // 提示词靠它判断"这一轮没人在看"
        automation: Some(a.name.clone()),
    }
}

/// 把下一次触发时间推到下一个点，并记下本次结果。
fn advance(store: &Store, a: &Automation, now: i64, status: &str) {
    let next = a
        .schedule
        .next_fire(Local::now())
        .map(|d| d.timestamp())
        // 算不出下一次（比如"每周"但一天都没选）就往后推一天，
        // 免得它每 30 秒被扫到一次空转
        .unwrap_or(now + 86_400);
    if let Err(e) = store.finish_automation(&a.id, status, now, next) {
        tracing::warn!(error = %e, automation = %a.name, "推进自动任务时间失败");
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zex_store::automations::{Automation, OnMissed, Profile, Schedule};

    fn sample(id: &str, session: Option<&str>, next_run_at: i64) -> Automation {
        Automation {
            id: id.to_string(),
            name: id.to_string(),
            raw_input: None,
            // 用"每 24 小时"当节奏：不管测试在什么时候跑，下一次都在
            // 明天 00:00，一定晚于 now，不会算出奇怪的值
            schedule: Schedule::EveryHours { hours: 24 },
            prompt: format!("{id} 的提示词"),
            session_id: session.map(|s| s.to_string()),
            model: None,
            profile: Profile::ReadOnly,
            scope: None,
            suggested_scope: None,
            on_missed: OnMissed::Skip,
            enabled: true,
            last_run_at: None,
            next_run_at,
            last_status: None,
            created_at: 0,
        }
    }

    /// 到点的会被派发，`next_run_at` 同时被推到未来。
    #[tokio::test]
    async fn dispatches_due_and_advances_the_clock() {
        let store = Store::in_memory().expect("内存库");
        let a = sample("日报", Some("sess-1"), 0);
        store.create_automation(&a).expect("插入");
        let (tx, mut rx) = mpsc::channel(8);

        let n = tick_once(&store, &tx).await;
        assert_eq!(n, 1);

        let cmd = rx.try_recv().expect("应该收到一条命令");
        match cmd {
            UiCommand::UserPrompt {
                session,
                text,
                mode,
                ..
            } => {
                assert_eq!(session.as_str(), "sess-1");
                assert_eq!(text, "日报 的提示词");
                assert_eq!(mode, Some(RunMode::Plan), "第一期必须是只读");
            }
            other => panic!("应该是 UserPrompt，实际是 {other:?}"),
        }

        let back = store.get_automation(&a.id).expect("读").expect("存在");
        assert!(back.next_run_at > unix_now(), "下次应该在未来");
        assert_eq!(back.last_status.as_deref(), Some("dispatched"));
    }

    /// 推进之后同一轮不会重复派发。
    #[tokio::test]
    async fn does_not_dispatch_twice() {
        let store = Store::in_memory().expect("内存库");
        store
            .create_automation(&sample("一次", Some("sess-1"), 0))
            .expect("插入");
        let (tx, _rx) = mpsc::channel(8);

        assert_eq!(tick_once(&store, &tx).await, 1);
        assert_eq!(tick_once(&store, &tx).await, 0, "第二轮回不应该再有活");
    }

    /// 目标会话还有没跑完的任务 → 跳过这一轮，但时间照样往前推，
    /// 否则它会每 30 秒被扫到一次。
    #[tokio::test]
    async fn skips_when_previous_run_is_still_going() {
        let store = Store::in_memory().expect("内存库");
        // tasks 表对 sessions 有外键，会话得先真的存在
        let sess = store.create_session("自动任务", "m", ".").expect("建会话");
        let sid = sess.id.as_str().to_string();
        let a = sample("重叠", Some(&sid), 0);
        store.create_automation(&a).expect("插入");
        // 造一条排队中的任务，模拟上一次还没跑完
        store.create_task("t1", &sid, "上一次", "").expect("建任务");

        let (tx, mut rx) = mpsc::channel(8);
        assert_eq!(tick_once(&store, &tx).await, 0, "不该派发");
        assert!(rx.try_recv().is_err(), "通道里不该有命令");

        let back = store.get_automation(&a.id).expect("读").expect("存在");
        assert_eq!(back.last_status.as_deref(), Some("skipped"));
        assert!(back.next_run_at > unix_now(), "跳过也要推进时间");
    }

    /// 没绑会话的自动任务是坏数据：跳过并推进，不能卡在原地空转。
    #[tokio::test]
    async fn automation_without_session_is_skipped() {
        let store = Store::in_memory().expect("内存库");
        let a = sample("孤儿", None, 0);
        store.create_automation(&a).expect("插入");
        let (tx, _rx) = mpsc::channel(8);

        assert_eq!(tick_once(&store, &tx).await, 0);
        let back = store.get_automation(&a.id).expect("读").expect("存在");
        assert!(back.next_run_at > unix_now());
    }

    /// 同一轮里到点的太多，只派发前几个，剩下的留到下一轮。
    #[tokio::test]
    async fn caps_dispatch_per_tick() {
        let store = Store::in_memory().expect("内存库");
        for i in 0..5 {
            let id = format!("任务{i}");
            store
                .create_automation(&sample(&id, Some(&format!("sess-{i}")), 0))
                .expect("插入");
        }
        let (tx, _rx) = mpsc::channel(8);

        assert_eq!(tick_once(&store, &tx).await, MAX_DISPATCH_PER_TICK);
        // 没派发的那些时间没被推进，下一轮还能捡到
        let left = store.due_automations(unix_now()).expect("查");
        assert_eq!(left.len(), 5 - MAX_DISPATCH_PER_TICK);
    }

    /// 关掉的不会被派发。
    #[tokio::test]
    async fn disabled_is_ignored() {
        let store = Store::in_memory().expect("内存库");
        let mut a = sample("关掉", Some("sess-1"), 0);
        a.enabled = false;
        store.create_automation(&a).expect("插入");
        let (tx, _rx) = mpsc::channel(8);

        assert_eq!(tick_once(&store, &tx).await, 0);
    }

    /// 每周但一天都没选：算不出下一次，不能让它每轮都空转。
    #[tokio::test]
    async fn unschedulable_plan_does_not_spin() {
        let store = Store::in_memory().expect("内存库");
        let mut a = sample("无解", Some("sess-1"), 0);
        a.schedule = Schedule::Weekly {
            days: Vec::new(),
            hour: 9,
            minute: 0,
        };
        store.create_automation(&a).expect("插入");
        let (tx, _rx) = mpsc::channel(8);

        assert_eq!(
            tick_once(&store, &tx).await,
            1,
            "还是会跑一次（用户配错了）"
        );
        assert_eq!(tick_once(&store, &tx).await, 0, "之后不再空转");
    }
}
