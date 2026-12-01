//! 自动任务：什么时候跑、跑什么、跑过没有。
//!
//! 分两层：
//!
//! - [`Schedule`]：**纯逻辑**。给定"现在"，算出"下次该在什么时候跑"。
//!   不碰数据库、不碰时区之外的世界，所以可以穷举测试（闰年、月末、
//!   跨年、夏令时）。
//! - [`Automation`] + [`Store`] 上的方法：持久化。`next_run_at` 落库而不是
//!   只记在内存里 —— 它同时承担三件事：重启后知道下次什么时候跑、
//!   判断错过的要不要补、崩溃恢复时不重复触发。
//!
//! ## 为什么不用 cron 表达式
//!
//! 标准 cron 有五个字段、`*/5`、`1-5`、`MON-FRI`，还要处理本地时区和
//! 夏令时跳变。写一个正确的解析器不难，**难的是让用户在界面上正确表达
//! 它、以及那天不出错**。而真实需求 95% 就是"每 N 小时 / 每天几点 /
//! 每周哪几天几点"。这里只建模这三种，`next_fire` 不到 60 行，
//! 可以完整单测。将来真要支持任意 cron，加一个 `Cron(String)` 变体即可。

use chrono::{DateTime, Datelike, Duration, NaiveDateTime, TimeZone, Weekday};
use serde::{Deserialize, Serialize};

/// 一个计划的节奏。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// 每 N 小时，**按整点对齐**。
    ///
    /// 对齐到当天 00:00 起算：`hours = 2` 就是 00:00、02:00、…、22:00，
    /// 而不是"从现在起两小时后"。后者在重启后每次都会漂，用户看到
    /// "每 2 小时"却永远等不到一个可预期的时刻。
    EveryHours {
        /// 间隔小时数，1..=24。
        hours: u32,
    },
    /// 每天某个本地时刻。
    Daily {
        /// 小时，0..=23。
        hour: u8,
        /// 分钟，0..=59。
        minute: u8,
    },
    /// 每周某几天的某个本地时刻。
    Weekly {
        /// 哪几天。空表示永不触发（界面上应拒绝保存）。
        days: Vec<Weekday>,
        /// 小时，0..=23。
        hour: u8,
        /// 分钟，0..=59。
        minute: u8,
    },
}

impl Schedule {
    /// 从给定时刻起，下一次该跑的时间（严格晚于 `now`）。
    ///
    /// 泛型 over 时区而不是写死 `Local`：`Local` 依赖机器时区，写死的话
    /// 测试在别人的机器上会飘。生产调用传 `Local`，测试传固定偏移。
    ///
    /// 返回 `None` 只有一种可能：计划本身无效（例如每周但一天都没选），
    /// 或者连续七年都撞上夏令时跳过的时刻——后者现实中不会发生。
    pub fn next_fire<Tz: TimeZone>(&self, now: DateTime<Tz>) -> Option<DateTime<Tz>> {
        match self {
            Schedule::EveryHours { hours } => {
                let hours = (*hours).clamp(1, 24);
                let midnight = now.date_naive().and_hms_opt(0, 0, 0)?;
                // 以"当天 00:00"为锚往下推，越过午夜就回到次日 00:00。
                //
                // 锚只在当天有效，这是"整点对齐"的关键：间隔不能整除 24 时
                // （比如 5 小时），当天的点是 0/5/10/15/20，下一天重新从
                // 0 开始 —— 而不是顺着 20 点继续推到次日 1 点。后者会随着
                // 天数推移一路漂下去，用户看到的"每 5 小时"越来越不像话。
                let next_midnight = midnight + Duration::days(1);
                let mut k = 1u32;
                while k <= 25 {
                    let naive = midnight + Duration::hours((hours * k) as i64);
                    let naive = if naive >= next_midnight {
                        next_midnight
                    } else {
                        naive
                    };
                    if let Some(t) = at_local(&now, naive) {
                        if t > now {
                            return Some(t);
                        }
                    }
                    if naive >= next_midnight {
                        return None;
                    }
                    k += 1;
                }
                None
            }
            Schedule::Daily { hour, minute } => {
                let naive = now
                    .date_naive()
                    .and_hms_opt(*hour as u32, *minute as u32, 0)?;
                let today = at_local(&now, naive)?;
                if today > now {
                    return Some(today);
                }
                let tomorrow = naive + Duration::days(1);
                at_local(&now, tomorrow)
            }
            Schedule::Weekly { days, hour, minute } => {
                if days.is_empty() {
                    return None;
                }
                // 最多看八天：今天已经过点的话，答案在本周内一定出现
                for offset in 0..=7 {
                    let date = now.date_naive() + Duration::days(offset);
                    if !days.contains(&date.weekday()) {
                        continue;
                    }
                    let Some(naive) = date.and_hms_opt(*hour as u32, *minute as u32, 0) else {
                        continue;
                    };
                    if let Some(t) = at_local(&now, naive) {
                        if t > now {
                            return Some(t);
                        }
                    }
                }
                None
            }
        }
    }

    /// 给人看的一句话，界面上直接用。
    pub fn describe(&self) -> String {
        match self {
            Schedule::EveryHours { hours: 24 } => "每天 00:00".to_string(),
            Schedule::EveryHours { hours } => format!("每 {hours} 小时（整点）"),
            Schedule::Daily { hour, minute } => format!("每天 {hour:02}:{minute:02}"),
            Schedule::Weekly { days, hour, minute } => {
                let names: Vec<&str> = days.iter().map(weekday_cn).collect();
                format!("每周 {} {hour:02}:{minute:02}", names.join("、"))
            }
        }
    }
}

fn weekday_cn(d: &Weekday) -> &'static str {
    match d {
        Weekday::Mon => "一",
        Weekday::Tue => "二",
        Weekday::Wed => "三",
        Weekday::Thu => "四",
        Weekday::Fri => "五",
        Weekday::Sat => "六",
        Weekday::Sun => "日",
    }
}

/// 把一个"本地日历时间"落到具体时区上。
///
/// 夏令时切换那一小时里，某些本地时间不存在（`None`）或出现两次
/// （`Ambiguous`）。取最早的那个；不存在就返回 `None`，调用方会跳过
/// 这一格继续找 —— 一年两次的边界，跳过一个点比 panic 合理。
fn at_local<Tz: TimeZone>(anchor: &DateTime<Tz>, naive: NaiveDateTime) -> Option<DateTime<Tz>> {
    anchor.timezone().from_local_datetime(&naive).earliest()
}

/// 任务执行时的权限档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    /// 只读：任何会改变状态的操作都被拒绝。
    ReadOnly,
    /// 按 `scope` 声明的范围放行，范围外仍然拒绝。
    Scoped,
    /// 全部放行。只应出现在用户显式承担风险之后。
    Full,
}

impl Profile {
    /// 存进数据库的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Profile::ReadOnly => "read_only",
            Profile::Scoped => "scoped",
            Profile::Full => "full",
        }
    }

    /// 从数据库读回来。认不出的值一律当只读——
    /// 配置写坏时应该更保守，而不是更宽松。
    pub fn parse(s: &str) -> Self {
        match s {
            "scoped" => Profile::Scoped,
            "full" => Profile::Full,
            _ => Profile::ReadOnly,
        }
    }
}

/// 错过窗口（关机、休眠）之后的处理方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnMissed {
    /// 跳过，直接等下一个点。默认。
    Skip,
    /// 补跑一次（只补一次，不补 N 次）。
    Once,
}

impl OnMissed {
    /// 存进数据库的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            OnMissed::Skip => "skip",
            OnMissed::Once => "once",
        }
    }

    /// 从数据库读回来。认不出的当 `Skip`。
    pub fn parse(s: &str) -> Self {
        match s {
            "once" => OnMissed::Once,
            _ => OnMissed::Skip,
        }
    }
}

/// 一个自动任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Automation {
    /// 主键。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 用户当初说的那句人话（自然语言创建时保留）。展示与重新解析都用它。
    pub raw_input: Option<String>,
    /// 节奏。
    pub schedule: Schedule,
    /// 派发给模型的提示词。
    pub prompt: String,
    /// 复用哪个会话；`None` 表示每次开新的。
    pub session_id: Option<String>,
    /// 覆盖模型；`None` 表示用全局默认。
    pub model: Option<String>,
    /// 权限档位。
    pub profile: Profile,
    /// `scoped` 档的具体范围（JSON）。只读 / 全放行时为 `None`。
    pub scope: Option<String>,
    /// 创建时模型建议的权限（JSON）。**只用于展示**，不参与判定。
    pub suggested_scope: Option<String>,
    /// 错过窗口怎么办。
    pub on_missed: OnMissed,
    /// 是否启用。
    pub enabled: bool,
    /// 上一次真正跑起来的时间。
    pub last_run_at: Option<i64>,
    /// 下一次该跑的时间。调度循环靠它挑活。
    pub next_run_at: i64,
    /// 上一次的结果（`ok` / `failed` / `skipped`）。
    pub last_status: Option<String>,
    /// 创建时间。
    pub created_at: i64,
}

// ─── 持久化 ───

use crate::Store;
use rusqlite::params;
use zex_core::{Error, Result};

/// 表里的列顺序。读取函数按它取，避免两处各写一份导致错位。
const COLUMNS: &str = "id, name, raw_input, schedule, prompt, session_id, model, profile, \
                       scope, suggested_scope, on_missed, enabled, last_run_at, next_run_at, \
                       last_status, created_at";

fn row_to_automation(r: &rusqlite::Row<'_>) -> rusqlite::Result<Automation> {
    let schedule_json: String = r.get(3)?;
    // 节奏解析失败时退回"每天 09:00"，而不是让整行读不出来。
    // 这一行还是要能显示、能被用户改掉或删掉 —— 一行坏数据不该让
    // 整个列表打不开
    let schedule = serde_json::from_str::<Schedule>(&schedule_json)
        .unwrap_or(Schedule::Daily { hour: 9, minute: 0 });
    Ok(Automation {
        id: r.get(0)?,
        name: r.get(1)?,
        raw_input: r.get(2)?,
        schedule,
        prompt: r.get(4)?,
        session_id: r.get(5)?,
        model: r.get(6)?,
        profile: Profile::parse(&r.get::<_, String>(7)?),
        scope: r.get(8)?,
        suggested_scope: r.get(9)?,
        on_missed: OnMissed::parse(&r.get::<_, String>(10)?),
        enabled: r.get::<_, i64>(11)? != 0,
        last_run_at: r.get(12)?,
        next_run_at: r.get(13)?,
        last_status: r.get(14)?,
        created_at: r.get(15)?,
    })
}

impl Store {
    /// 新建一个自动任务。
    pub fn create_automation(&self, a: &Automation) -> Result<()> {
        let schedule = serde_json::to_string(&a.schedule)
            .map_err(|e| Error::Store(format!("序列化计划失败: {e}")))?;
        self.with_conn(|c| {
            c.execute(
                "INSERT INTO automations
                   (id, name, raw_input, schedule, prompt, session_id, model, profile,
                    scope, suggested_scope, on_missed, enabled, last_run_at, next_run_at,
                    last_status, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                params![
                    a.id,
                    a.name,
                    a.raw_input,
                    schedule,
                    a.prompt,
                    a.session_id,
                    a.model,
                    a.profile.as_str(),
                    a.scope,
                    a.suggested_scope,
                    a.on_missed.as_str(),
                    a.enabled as i64,
                    a.last_run_at,
                    a.next_run_at,
                    a.last_status,
                    a.created_at,
                ],
            )
            .map_err(|e| Error::Store(format!("建定时任务失败: {e}")))?;
            Ok(())
        })
    }

    /// 全部自动任务，按创建时间排。
    pub fn list_automations(&self) -> Result<Vec<Automation>> {
        self.with_conn(|c| {
            let sql = format!("SELECT {COLUMNS} FROM automations ORDER BY created_at, id");
            let mut stmt = c
                .prepare(&sql)
                .map_err(|e| Error::Store(format!("读定时任务失败: {e}")))?;
            let rows = stmt
                .query_map([], row_to_automation)
                .map_err(|e| Error::Store(format!("读定时任务失败: {e}")))?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    /// 按 id 取一个。
    pub fn get_automation(&self, id: &str) -> Result<Option<Automation>> {
        self.with_conn(|c| {
            let sql = format!("SELECT {COLUMNS} FROM automations WHERE id = ?1");
            let mut stmt = c
                .prepare(&sql)
                .map_err(|e| Error::Store(format!("读定时任务失败: {e}")))?;
            let mut rows = stmt
                .query_map(params![id], row_to_automation)
                .map_err(|e| Error::Store(format!("读定时任务失败: {e}")))?;
            Ok(rows.next().and_then(|r| r.ok()))
        })
    }

    /// 覆盖更新（改名、改计划、改提示词、改权限都走这里）。
    pub fn update_automation(&self, a: &Automation) -> Result<()> {
        let schedule = serde_json::to_string(&a.schedule)
            .map_err(|e| Error::Store(format!("序列化计划失败: {e}")))?;
        self.with_conn(|c| {
            c.execute(
                "UPDATE automations SET
                   name = ?2, raw_input = ?3, schedule = ?4, prompt = ?5, session_id = ?6,
                   model = ?7, profile = ?8, scope = ?9, suggested_scope = ?10,
                   on_missed = ?11, enabled = ?12, next_run_at = ?13
                 WHERE id = ?1",
                params![
                    a.id,
                    a.name,
                    a.raw_input,
                    schedule,
                    a.prompt,
                    a.session_id,
                    a.model,
                    a.profile.as_str(),
                    a.scope,
                    a.suggested_scope,
                    a.on_missed.as_str(),
                    a.enabled as i64,
                    a.next_run_at,
                ],
            )
            .map_err(|e| Error::Store(format!("更新定时任务失败: {e}")))?;
            Ok(())
        })
    }

    /// 删除。历史任务记录不跟着删 —— 那是"它干过什么"的证据。
    pub fn delete_automation(&self, id: &str) -> Result<()> {
        self.with_conn(|c| {
            c.execute("DELETE FROM automations WHERE id = ?1", params![id])
                .map_err(|e| Error::Store(format!("删除定时任务失败: {e}")))?;
            Ok(())
        })
    }

    /// 开 / 关。
    pub fn set_automation_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE automations SET enabled = ?2 WHERE id = ?1",
                params![id, enabled as i64],
            )
            .map_err(|e| Error::Store(format!("切换定时任务失败: {e}")))?;
            Ok(())
        })
    }

    /// 到点该跑的（启用的、`next_run_at <= now`）。
    pub fn due_automations(&self, now: i64) -> Result<Vec<Automation>> {
        self.with_conn(|c| {
            let sql = format!(
                "SELECT {COLUMNS} FROM automations
                 WHERE enabled = 1 AND next_run_at <= ?1
                 ORDER BY next_run_at"
            );
            let mut stmt = c
                .prepare(&sql)
                .map_err(|e| Error::Store(format!("读到期任务失败: {e}")))?;
            let rows = stmt
                .query_map(params![now], row_to_automation)
                .map_err(|e| Error::Store(format!("读到期任务失败: {e}")))?;
            Ok(rows.filter_map(|r| r.ok()).collect())
        })
    }

    /// 这个会话里还有没有没跑完的任务（排队中或执行中）。
    ///
    /// 自动任务的"重叠检查"靠它：上一次还没跑完，这一次就跳过，
    /// 而不是排进队列堆出一串重复执行。
    pub fn session_has_pending(&self, session_id: &str) -> Result<bool> {
        self.with_conn(|c| {
            let n: i64 = c
                .query_row(
                    "SELECT COUNT(*) FROM tasks
                      WHERE session_id = ?1 AND status IN ('queued', 'running')",
                    params![session_id],
                    |r| r.get(0),
                )
                .map_err(|e| Error::Store(format!("查会话待办失败: {e}")))?;
            Ok(n > 0)
        })
    }

    /// 推进到下一次，并记下这一次的结果。
    ///
    /// **必须在派发之前调用**：先推进再跑，中途崩溃最多丢一次执行；
    /// 反过来（先跑再推进）崩溃会让同一个计划重启后重跑一遍，
    /// 而且是在上一次的产物上重跑。
    pub fn finish_automation(
        &self,
        id: &str,
        status: &str,
        ran_at: i64,
        next_run_at: i64,
    ) -> Result<()> {
        self.with_conn(|c| {
            c.execute(
                "UPDATE automations
                    SET last_run_at = ?2, last_status = ?3, next_run_at = ?4
                  WHERE id = ?1",
                params![id, ran_at, status, next_run_at],
            )
            .map_err(|e| Error::Store(format!("记录定时任务执行失败: {e}")))?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    /// 固定用 UTC+8 做测试：不依赖跑测试那台机器的时区。
    fn tz() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).expect("UTC+8")
    }

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<FixedOffset> {
        tz().with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .expect("合法时刻")
    }

    fn next(s: &Schedule, now: DateTime<FixedOffset>) -> DateTime<FixedOffset> {
        s.next_fire(now).expect("应该算得出下一次")
    }

    #[test]
    fn daily_same_day_when_time_is_ahead() {
        let s = Schedule::Daily { hour: 9, minute: 0 };
        let n = next(&s, at(2026, 3, 10, 7, 30));
        assert_eq!(n, at(2026, 3, 10, 9, 0));
    }

    #[test]
    fn daily_rolls_to_tomorrow_when_time_passed() {
        let s = Schedule::Daily { hour: 9, minute: 0 };
        let n = next(&s, at(2026, 3, 10, 9, 1));
        assert_eq!(n, at(2026, 3, 11, 9, 0));
    }

    /// 正好在触发点上时，下一次必须是"下一个"，不能是"现在"——
    /// 否则调度循环会每一轮都认为它到点了。
    #[test]
    fn daily_is_strictly_after_now() {
        let s = Schedule::Daily { hour: 9, minute: 0 };
        let n = next(&s, at(2026, 3, 10, 9, 0));
        assert_eq!(n, at(2026, 3, 11, 9, 0));
    }

    #[test]
    fn daily_crosses_month_and_year() {
        let s = Schedule::Daily {
            hour: 0,
            minute: 30,
        };
        assert_eq!(
            next(&s, at(2026, 1, 31, 23, 0)),
            at(2026, 2, 1, 0, 30),
            "跨月"
        );
        assert_eq!(
            next(&s, at(2026, 12, 31, 23, 59)),
            at(2027, 1, 1, 0, 30),
            "跨年"
        );
    }

    /// 闰日：2028-02-29 存在，2027 没有。
    #[test]
    fn daily_handles_leap_day() {
        let s = Schedule::Daily { hour: 6, minute: 0 };
        assert_eq!(
            next(&s, at(2028, 2, 28, 23, 0)),
            at(2028, 2, 29, 6, 0),
            "闰年 2 月 29 日"
        );
        assert_eq!(
            next(&s, at(2027, 2, 28, 23, 0)),
            at(2027, 3, 1, 6, 0),
            "平年 2 月只有 28 天"
        );
    }

    #[test]
    fn every_hours_aligns_to_whole_hours() {
        let s = Schedule::EveryHours { hours: 2 };
        // 13:20 → 14:00，而不是 15:20
        assert_eq!(next(&s, at(2026, 3, 10, 13, 20)), at(2026, 3, 10, 14, 0));
        // 13:59:59 附近仍然是 14:00
        assert_eq!(next(&s, at(2026, 3, 10, 13, 59)), at(2026, 3, 10, 14, 0));
    }

    #[test]
    fn every_hours_wraps_to_next_midnight() {
        let s = Schedule::EveryHours { hours: 2 };
        // 22:00 是当天最后一个点，下一次是次日 00:00
        assert_eq!(next(&s, at(2026, 3, 10, 22, 30)), at(2026, 3, 11, 0, 0));
    }

    /// 24 不能被整除的间隔：锚仍然是当天 00:00，跨天就重新开始。
    #[test]
    fn every_hours_with_non_divisor_interval() {
        let s = Schedule::EveryHours { hours: 5 };
        assert_eq!(next(&s, at(2026, 3, 10, 0, 0)), at(2026, 3, 10, 5, 0));
        assert_eq!(next(&s, at(2026, 3, 10, 20, 30)), at(2026, 3, 11, 0, 0));
    }

    #[test]
    fn every_hours_24_is_daily_midnight() {
        let s = Schedule::EveryHours { hours: 24 };
        assert_eq!(next(&s, at(2026, 3, 10, 13, 0)), at(2026, 3, 11, 0, 0));
        assert_eq!(s.describe(), "每天 00:00");
    }

    /// 0 小时的间隔是无效输入，clamp 成 1 小时而不是死循环。
    #[test]
    fn every_hours_clamps_invalid_input() {
        let s = Schedule::EveryHours { hours: 0 };
        let n = next(&s, at(2026, 3, 10, 10, 30));
        assert_eq!(n, at(2026, 3, 10, 11, 0));
    }

    #[test]
    fn weekly_picks_the_next_matching_day() {
        // 2026-03-10 是周二
        let s = Schedule::Weekly {
            days: vec![Weekday::Fri],
            hour: 9,
            minute: 0,
        };
        assert_eq!(next(&s, at(2026, 3, 10, 10, 0)), at(2026, 3, 13, 9, 0));
    }

    #[test]
    fn weekly_can_fire_again_next_week() {
        let s = Schedule::Weekly {
            days: vec![Weekday::Tue],
            hour: 9,
            minute: 0,
        };
        // 周二 10:00（当天已经过了 9:00）→ 下周二
        assert_eq!(next(&s, at(2026, 3, 10, 10, 0)), at(2026, 3, 17, 9, 0));
    }

    #[test]
    fn weekly_handles_multiple_days() {
        // 周一到周五 09:00，周五下午之后应该是下周一
        let s = Schedule::Weekly {
            days: vec![
                Weekday::Mon,
                Weekday::Tue,
                Weekday::Wed,
                Weekday::Thu,
                Weekday::Fri,
            ],
            hour: 9,
            minute: 0,
        };
        // 2026-03-13 是周五
        assert_eq!(next(&s, at(2026, 3, 13, 12, 0)), at(2026, 3, 16, 9, 0));
    }

    #[test]
    fn weekly_with_no_days_never_fires() {
        let s = Schedule::Weekly {
            days: vec![],
            hour: 9,
            minute: 0,
        };
        assert!(s.next_fire(at(2026, 3, 10, 10, 0)).is_none());
    }

    /// 同一个计划连续推进若干次，应该得到一串严格递增、间隔正确的时刻。
    /// 这条比单点断言更能抓住"算着算着自己绕回去"的问题。
    #[test]
    fn repeated_advance_is_monotonic() {
        let s = Schedule::Daily { hour: 9, minute: 0 };
        let mut cur = at(2026, 3, 1, 0, 0);
        let mut seen = Vec::new();
        for _ in 0..40 {
            cur = next(&s, cur);
            seen.push(cur);
        }
        for pair in seen.windows(2) {
            assert!(pair[1] > pair[0], "时间必须严格递增: {pair:?}");
        }
        assert_eq!(seen.len(), 40);
    }

    #[test]
    fn describe_is_readable() {
        assert_eq!(
            Schedule::Daily { hour: 9, minute: 5 }.describe(),
            "每天 09:05"
        );
        assert_eq!(
            Schedule::EveryHours { hours: 3 }.describe(),
            "每 3 小时（整点）"
        );
        assert_eq!(
            Schedule::Weekly {
                days: vec![Weekday::Mon, Weekday::Fri],
                hour: 8,
                minute: 0
            }
            .describe(),
            "每周 一、五 08:00"
        );
    }

    /// 存进数据库再读回来要一模一样——Schedule 一变，已经存下的任务
    /// 就会全部解析失败。
    #[test]
    fn schedule_round_trips_through_json() {
        let all = [
            Schedule::EveryHours { hours: 6 },
            Schedule::Daily {
                hour: 9,
                minute: 30,
            },
            Schedule::Weekly {
                days: vec![Weekday::Mon, Weekday::Wed],
                hour: 18,
                minute: 0,
            },
        ];
        for s in all {
            let json = serde_json::to_string(&s).expect("序列化");
            let back: Schedule = serde_json::from_str(&json).expect("反序列化");
            assert_eq!(s, back);
        }
    }

    fn sample(name: &str, schedule: Schedule) -> Automation {
        Automation {
            id: format!("a-{name}"),
            name: name.to_string(),
            raw_input: None,
            schedule,
            prompt: format!("做点 {name} 的事"),
            session_id: None,
            model: None,
            profile: Profile::ReadOnly,
            scope: None,
            suggested_scope: None,
            on_missed: OnMissed::Skip,
            enabled: true,
            last_run_at: None,
            next_run_at: 1000,
            last_status: None,
            created_at: 1,
        }
    }

    #[test]
    fn automation_round_trips_through_the_database() {
        let s = Store::in_memory().expect("内存库");
        let mut a = sample("日报", Schedule::Daily { hour: 9, minute: 0 });
        a.scope = Some(r#"{"write":["~/Docs/**"]}"#.into());
        a.profile = Profile::Scoped;
        a.session_id = Some("sess-1".into());
        s.create_automation(&a).expect("插入");

        let back = s.get_automation(&a.id).expect("读").expect("存在");
        assert_eq!(back, a);
    }

    #[test]
    fn due_only_returns_enabled_and_past_due() {
        let s = Store::in_memory().expect("内存库");
        let mut due = sample("到点", Schedule::Daily { hour: 9, minute: 0 });
        due.next_run_at = 100;
        let mut future = sample("未到", Schedule::Daily { hour: 9, minute: 0 });
        future.next_run_at = 9999;
        let mut off = sample("关掉", Schedule::Daily { hour: 9, minute: 0 });
        off.next_run_at = 100;
        off.enabled = false;
        for a in [&due, &future, &off] {
            s.create_automation(a).expect("插入");
        }

        let picked = s.due_automations(1000).expect("查到期");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].id, due.id);
    }

    /// 推进之后同一条不会被第二次扫到 —— 这是"先推进再派发"能防重的前提。
    #[test]
    fn finishing_moves_it_out_of_the_due_set() {
        let s = Store::in_memory().expect("内存库");
        let mut a = sample("日报", Schedule::Daily { hour: 9, minute: 0 });
        a.next_run_at = 100;
        s.create_automation(&a).expect("插入");

        assert_eq!(s.due_automations(1000).expect("查").len(), 1);
        s.finish_automation(&a.id, "ok", 1000, 2000).expect("推进");
        assert_eq!(s.due_automations(1000).expect("查").len(), 0);

        let back = s.get_automation(&a.id).expect("读").expect("存在");
        assert_eq!(back.next_run_at, 2000);
        assert_eq!(back.last_status.as_deref(), Some("ok"));
        assert_eq!(back.last_run_at, Some(1000));
    }

    #[test]
    fn toggling_and_deleting() {
        let s = Store::in_memory().expect("内存库");
        let a = sample("临时", Schedule::EveryHours { hours: 2 });
        s.create_automation(&a).expect("插入");

        s.set_automation_enabled(&a.id, false).expect("关");
        assert!(!s.get_automation(&a.id).expect("读").expect("存在").enabled);

        s.delete_automation(&a.id).expect("删");
        assert!(s.get_automation(&a.id).expect("读").is_none());
        assert_eq!(s.list_automations().expect("列表").len(), 0);
    }

    /// 一行坏数据（比如有人手改了库里的 schedule）不该让整个列表打不开。
    #[test]
    fn broken_schedule_row_does_not_break_the_list() {
        let s = Store::in_memory().expect("内存库");
        let a = sample("好的", Schedule::Daily { hour: 9, minute: 0 });
        s.create_automation(&a).expect("插入");
        s.with_conn(|c| {
            c.execute(
                "INSERT INTO automations
                   (id, name, schedule, prompt, profile, on_missed, enabled, next_run_at, created_at)
                 VALUES ('bad', '坏的', '这不是 json', 'x', 'read_only', 'skip', 1, 1, 1)",
                [],
            )
            .map_err(|e| zex_core::Error::Store(format!("插入坏行失败: {e}")))?;
            Ok(())
        })
        .expect("插入坏行");

        let list = s.list_automations().expect("列表应该能打开");
        assert_eq!(list.len(), 2, "坏行也要显示出来（让用户能删掉它）");
        let bad = list.iter().find(|a| a.id == "bad").expect("坏行在列表里");
        assert_eq!(
            bad.schedule,
            Schedule::Daily { hour: 9, minute: 0 },
            "退回默认节奏"
        );
    }

    #[test]
    fn unknown_profile_falls_back_to_read_only() {
        assert_eq!(Profile::parse("scoped"), Profile::Scoped);
        assert_eq!(Profile::parse("nonsense"), Profile::ReadOnly);
        assert_eq!(OnMissed::parse("once"), OnMissed::Once);
        assert_eq!(OnMissed::parse("whatever"), OnMissed::Skip);
    }
}
