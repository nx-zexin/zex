//! 自然语言 → 自动任务计划。
//!
//! 用户说一句「每天早上九点整理一下下载文件夹」，这里把它变成
//! 结构化的 `(名字, 节奏, 提示词, 建议权限)`。
//!
//! ## 为什么用工具调用而不是"请输出 JSON"
//!
//! 让模型自由输出 JSON，就得自己应付它加的 ```json 代码块、解释性前缀、
//! `9:00 AM`、末尾多余的逗号 —— 每一个都是解析失败，而用户看到的是一句
//! "解析失败，请重试"。
//!
//! 工具参数本身受 schema 约束，模型没法"顺便多说两句"：它要么把参数
//! 填对，要么调不动。这比事后清理输出可靠一个量级。
//!
//! ## 两段式
//!
//! [`ask_raw`] 发请求、把工具参数原样带回（要在 tokio 运行时里跑）；
//! [`parse_args`] 把参数变成 [`Plan`]（纯函数，可测）。
//!
//! 拆开的原因不只是可测性：UI 的 executor 不是 tokio，直接在 UI 侧
//! 发请求会 panic（`there is no reactor running`）。所以请求走内核的
//! 运行时，解析留在 UI —— 中间用事件通道传一段 `Value`。
//!
//! ## 解析结果是建议，不是决定
//!
//! 这里产出的权限（`suggested_scope`）**只是给人看的建议**，绝不能被
//! 自动采纳。模型不该替用户给自己发授权 —— 确认页上默认全不勾，
//! 由用户一项项打开。

use serde_json::{Value, json};
use zex_core::scope::AutoScope;
use zex_llm::ChatRequest;
use zex_store::automations::Schedule;

/// 解析出来的计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// 任务名（展示用）。
    pub name: String,
    /// 节奏。
    pub schedule: Schedule,
    /// 派给模型的提示词。
    pub prompt: String,
    /// 模型**建议**的权限范围。只是建议，默认一项都不采纳。
    pub suggested_scope: AutoScope,
}

/// 工具名。模型必须调用它。
pub const TOOL_NAME: &str = "plan_automation";

/// 给模型看的工具定义。
pub fn tool_spec() -> zex_core::tool::ToolSpec {
    zex_core::tool::ToolSpec {
        name: TOOL_NAME,
        description: "把一个定时任务计划写成结构化形式。用户说什么就照实填，\
                      不要自己补充他没提到的操作。",
        input_schema: json!({
            "type": "object",
            "required": ["name", "schedule", "prompt"],
            "properties": {
                "name": {
                    "type": "string",
                    "description": "任务名，不超过 12 个字，例如「每日提交汇总」"
                },
                "schedule": {
                    "type": "object",
                    "required": ["kind"],
                    "properties": {
                        "kind": {
                            "type": "string",
                            "enum": ["daily", "hours"],
                            "description": "daily = 每天某个时刻；hours = 每 N 小时（整点对齐）"
                        },
                        "hour": {
                            "type": "integer", "minimum": 0, "maximum": 23,
                            "description": "kind=daily 时必填，24 小时制"
                        },
                        "minute": {
                            "type": "integer", "minimum": 0, "maximum": 59,
                            "description": "kind=daily 时填，不填按 0"
                        },
                        "hours": {
                            "type": "integer", "minimum": 1, "maximum": 24,
                            "description": "kind=hours 时必填"
                        }
                    }
                },
                "prompt": {
                    "type": "string",
                    "description": "到时候发给模型的完整指令。用用户的原话，把指代（这里、那个）\
                                   换成具体路径。"
                },
                "suggested_scope": {
                    "type": "object",
                    "description": "完成这件事**最少**需要什么权限。拿不准就留空。",
                    "properties": {
                        "write": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "允许写的路径 glob，例如 ~/Downloads/**"
                        },
                        "shell": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "允许执行的程序名，例如 mv"
                        },
                        "network": {
                            "type": "boolean",
                            "description": "是否需要联网"
                        }
                    }
                }
            }
        }),
        risk: zex_core::risk::Risk::ReadOnly,
        hint: None,
    }
}

/// 系统提示。
pub fn system_prompt(cwd: &str, now: &str) -> String {
    format!(
        "你在帮用户把一句话变成一个定时的定时任务。\n\
         \n\
         现在的时间：{now}\n\
         用户当前的工作目录：{cwd}\n\
         \n\
         规则：\n\
         - 只调用 `{TOOL_NAME}`，不要输出任何其他内容。\n\
         - `prompt` 用用户的原话，只把指代换成具体路径。不要替他扩充任务范围。\n\
         - 时间没说清就按用户最可能的意思填；说不清具体几点就用 09:00。\n\
         - `suggested_scope` 只填完成这件事**最少**需要的权限。\
         如果任务只是看看、汇总、汇报，一项都不要填。"
    )
}

/// 解析工具参数。**纯函数**，不碰网络 —— 容易出错的地方都在这里，
/// 所以它必须能单独测。
pub fn parse_args(args: &Value) -> Result<Plan, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or("模型没有给出任务名")?;

    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .ok_or("模型没有给出提示词")?;

    let schedule = parse_schedule(args.get("schedule"))?;

    let suggested_scope = args
        .get("suggested_scope")
        .map(|v| AutoScope {
            write: string_list(v.get("write")),
            shell: string_list(v.get("shell")),
            network: v.get("network").and_then(|b| b.as_bool()).unwrap_or(false),
        })
        .unwrap_or_default();

    Ok(Plan {
        // 名字限长：侧栏和卡片上要放得下，模型偶尔会写一长句
        name: truncate_chars(name, 24),
        schedule,
        prompt: prompt.to_string(),
        suggested_scope,
    })
}

fn parse_schedule(v: Option<&Value>) -> Result<Schedule, String> {
    let v = v.ok_or("模型没有给出时间")?;
    let kind = v
        .get("kind")
        .and_then(|k| k.as_str())
        .ok_or("时间缺少 kind")?;
    match kind {
        "daily" => {
            let hour = v
                .get("hour")
                .and_then(|h| h.as_u64())
                .filter(|h| *h <= 23)
                .ok_or("daily 需要 0-23 的 hour")? as u8;
            let minute = v.get("minute").and_then(|m| m.as_u64()).unwrap_or(0);
            if minute > 59 {
                return Err("minute 超出 0-59".into());
            }
            Ok(Schedule::Daily {
                hour,
                minute: minute as u8,
            })
        }
        "hours" => {
            let hours = v
                .get("hours")
                .and_then(|h| h.as_u64())
                .filter(|h| (1..=24).contains(h))
                .ok_or("hours 需要 1-24")? as u32;
            Ok(Schedule::EveryHours { hours })
        }
        other => Err(format!("不认识的时间类型 `{other}`")),
    }
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

/// 问模型要一份计划参数，原样返回工具调用的 arguments。
///
/// **必须在 tokio 运行时里调用**（`reqwest` 需要 reactor）。UI 侧拿到的是
/// 这段的返回值经事件通道绕回来的 `Value`，再由 [`parse_args`] 解析成 `Plan`。
///
/// 拆成两半是为了让判定部分能单独测：网络这一段没什么可断言的，
/// 真正会出错的地方全在 [`parse_args`]。
pub async fn ask_raw(
    http: &reqwest::Client,
    provider: &zex_llm::ProviderConfig,
    model: &str,
    user_input: &str,
    cwd: &str,
) -> Result<Value, String> {
    let now = chrono::Local::now()
        .format("%Y-%m-%d %H:%M（周%u）")
        .to_string();
    let req = ChatRequest::new(vec![zex_core::message::Message::user(user_input)])
        .with_system(system_prompt(cwd, &now))
        .with_tools(vec![tool_spec()]);
    let req = ChatRequest {
        max_tokens: 1024,
        ..req
    };

    let stream = zex_llm::stream_chat(http, provider, model, req)
        .await
        .map_err(|e| format!("请求失败：{e}"))?;
    let resp = stream
        .collect()
        .await
        .map_err(|e| format!("模型没有正常返回：{e}"))?;

    let call = resp
        .tool_calls
        .iter()
        .find(|c| c.name == TOOL_NAME)
        .ok_or_else(|| {
            // 模型没调工具时，把它说的话回显一句 —— 这句通常在解释
            // "为什么我不填"，比"解析失败"有用
            let said = resp.text.trim();
            if said.is_empty() {
                "模型没有给出计划（没有调用 plan_automation）".to_string()
            } else {
                format!("模型没有给出计划：{}", truncate_chars(said, 120))
            }
        })?;

    Ok(call.arguments.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_daily_plan() {
        let args = json!({
            "name": "下载整理",
            "schedule": { "kind": "daily", "hour": 9, "minute": 0 },
            "prompt": "把 ~/Downloads 里的文件按类型分类",
            "suggested_scope": {
                "write": ["~/Downloads/**"],
                "shell": ["mkdir", "mv"]
            }
        });
        let p = parse_args(&args).expect("应该解析成功");
        assert_eq!(p.name, "下载整理");
        assert_eq!(p.schedule, Schedule::Daily { hour: 9, minute: 0 });
        assert_eq!(p.suggested_scope.write, vec!["~/Downloads/**"]);
        assert_eq!(p.suggested_scope.shell, vec!["mkdir", "mv"]);
        assert!(!p.suggested_scope.network);
    }

    #[test]
    fn parses_an_hourly_plan() {
        let args = json!({
            "name": "巡检",
            "schedule": { "kind": "hours", "hours": 2 },
            "prompt": "看看有没有异常"
        });
        let p = parse_args(&args).expect("应该解析成功");
        assert_eq!(p.schedule, Schedule::EveryHours { hours: 2 });
        assert!(p.suggested_scope.write.is_empty(), "没给就是空的");
    }

    /// minute 不给时按 0，别因为少一个字段就整体失败。
    #[test]
    fn missing_minute_defaults_to_zero() {
        let args = json!({
            "name": "早报",
            "schedule": { "kind": "daily", "hour": 8 },
            "prompt": "汇总一下"
        });
        let p = parse_args(&args).expect("应该解析成功");
        assert_eq!(p.schedule, Schedule::Daily { hour: 8, minute: 0 });
    }

    #[test]
    fn rejects_out_of_range_time() {
        let args = json!({
            "name": "坏的",
            "schedule": { "kind": "daily", "hour": 25 },
            "prompt": "x"
        });
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn rejects_missing_prompt() {
        let args = json!({
            "name": "空的",
            "schedule": { "kind": "daily", "hour": 9 }
        });
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn rejects_unknown_kind() {
        let args = json!({
            "name": "x",
            "schedule": { "kind": "weekly", "hour": 9 },
            "prompt": "x"
        });
        assert!(parse_args(&args).is_err());
    }

    /// 模型偶尔会写很长一句当名字，界面上放不下。
    #[test]
    fn long_names_are_truncated() {
        let args = json!({
            "name": "每天早上九点钟把下载文件夹里面的所有文件按类型分好类然后告诉我结果",
            "schedule": { "kind": "daily", "hour": 9 },
            "prompt": "x"
        });
        let p = parse_args(&args).expect("应该解析成功");
        assert!(p.name.chars().count() <= 25, "实际: {}", p.name);
        assert!(p.name.ends_with('…'));
    }

    /// 建议权限只该包含模型明确写出来的东西。
    #[test]
    fn suggested_scope_defaults_to_nothing() {
        let args = json!({
            "name": "只读汇总",
            "schedule": { "kind": "daily", "hour": 9 },
            "prompt": "汇总昨天的提交"
        });
        let p = parse_args(&args).expect("应该解析成功");
        assert!(p.suggested_scope.is_empty(), "没建议就该是空的");
    }

    #[test]
    fn tool_spec_is_well_formed() {
        let spec = tool_spec();
        assert_eq!(spec.name, TOOL_NAME);
        assert!(spec.input_schema.get("properties").is_some());
        // 三个必填项都要在 required 里，否则模型可能省略
        let required = spec.input_schema["required"].as_array().expect("required");
        for key in ["name", "schedule", "prompt"] {
            assert!(
                required.iter().any(|v| v == key),
                "{key} 应该在 required 里"
            );
        }
    }
}
