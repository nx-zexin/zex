//! 让模型调整工作台布局的工具。
//!
//! # 为什么是"整体替换"而不是"隐藏某一项"
//!
//! 用户会提「把任务放最上面」「把提示藏了」这类要求。如果接口是增量的
//! （`hide("tips")`），模型就没法表达「把 A 移到 B 前面」——它得知道当前
//! 顺序才能算插入位置，而它并不知道。整体替换让它先读后写，行为确定。
//!
//! # 为什么改完要发事件
//!
//! 和 `update_user_profile` 不同：那个改的是提示词，下一轮请求才用得上，
//! 晚一轮无所谓。布局改完用户**当场就在看首页**，不发事件刷新的话，
//! 他会觉得"AI 说改好了，但我这儿什么也没变"。

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;
use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{CoreEvent, Error, Result, Risk};

/// 内置卡片：id、给模型看的中文名、一句话说明。
///
/// 说明要写"什么时候会出现"，而不是"它长什么样"：模型需要判断的是
/// 「用户说的那块是不是它」，外观描述帮不上忙。
pub const BUILTIN_CARDS: &[(&str, &str, &str)] = &[
    (
        "composer",
        "新任务输入框",
        "派活用的输入框，工作台最常用的入口",
    ),
    (
        "failed",
        "需要处理",
        "失败的任务列表。没有失败任务时整块不出现",
    ),
    (
        "running",
        "正在执行",
        "正在跑和排队中的任务。没有时整块不出现",
    ),
    ("done", "最近完成", "已完成/已取消的任务，默认最多 8 条"),
    ("tips", "使用提示", "三句示例引导，只在一条任务都没有时出现"),
];

/// `update_dashboard_layout` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateArgs {
    /// 完整的新布局，按**从上到下**的顺序。
    ///
    /// 必须把想要的卡片都列出来；没列出的会被补回默认位置。
    /// `reset = true` 时忽略这一项。
    #[serde(default)]
    pub cards: Vec<CardArg>,

    /// 恢复出厂布局。
    #[serde(default)]
    pub reset: bool,

    /// 卡片高度（px），省略保持不变。网格每行等高。
    #[serde(default)]
    pub row_height: Option<u16>,
}

/// 布局里的一张卡片。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CardArg {
    /// 卡片 id，见工具说明里的清单。
    pub id: String,
    /// 是否显示。省略等于显示。
    #[serde(default = "yes")]
    pub visible: bool,
    /// 列表类卡片最多显示几条。省略用卡片默认值。
    #[serde(default)]
    pub limit: Option<usize>,
    /// 占几列（1..=6）。省略用卡片类型默认：内置卡片整行，扩展卡片半行。
    #[serde(default)]
    pub width: Option<u8>,
}

fn yes() -> bool {
    true
}

/// 调整工作台布局。
pub struct UpdateDashboardLayout {
    ev_tx: mpsc::Sender<CoreEvent>,
}

impl UpdateDashboardLayout {
    /// 用事件通道构造（改完要让 UI 重绘）。
    pub fn new(ev_tx: mpsc::Sender<CoreEvent>) -> Self {
        Self { ev_tx }
    }

    /// 把参数转成布局，顺带校验。
    ///
    /// 抽成纯函数是为了能测：真正写盘那一步会碰用户的 `config.json`，
    /// 测试里不能干那种事。
    pub fn build(
        args: &UpdateArgs,
        known: &[(String, String, String)],
    ) -> Result<crate::config::DashboardLayout> {
        if args.reset {
            return Ok(crate::config::DashboardLayout::default());
        }
        if args.cards.is_empty() {
            return Err(Error::BadArgs {
                tool: UpdateDashboardLayout::NAME.into(),
                message: "cards 不能为空。要恢复默认布局请传 reset: true".into(),
            });
        }

        // 重复 id 会让同一张卡片出现两次，而且改一张另一张不动 ——
        // 用户看到的是"改了没生效"
        let mut seen = std::collections::BTreeSet::new();
        for c in &args.cards {
            if !seen.insert(c.id.as_str()) {
                return Err(Error::BadArgs {
                    tool: UpdateDashboardLayout::NAME.into(),
                    message: format!("卡片 `{}` 出现了两次，每张只能出现一次", c.id),
                });
            }
        }

        // 不认识的 id 直接拒绝。静默忽略的话模型会以为改成功了，
        // 用户却在界面上找不到那张卡片
        let ids: Vec<&str> = known.iter().map(|(id, _, _)| id.as_str()).collect();
        if let Some(bad) = args.cards.iter().find(|c| !ids.contains(&c.id.as_str())) {
            return Err(Error::BadArgs {
                tool: UpdateDashboardLayout::NAME.into(),
                message: format!("没有叫 `{}` 的卡片。可用的有：{}", bad.id, ids.join("、")),
            });
        }

        // 宽度写错（0、9）不能静默夹掉：模型会以为设成了 9 列
        if let Some(bad) = args.cards.iter().find(|c| {
            c.width
                .is_some_and(|w| !(1..=crate::config::GRID_COLUMNS).contains(&w))
        }) {
            return Err(Error::BadArgs {
                tool: UpdateDashboardLayout::NAME.into(),
                message: format!(
                    "卡片 `{}` 的 width 是 {}，只能取 1..={}（网格 {} 列）",
                    bad.id,
                    bad.width.unwrap_or(0),
                    crate::config::GRID_COLUMNS,
                    crate::config::GRID_COLUMNS
                ),
            });
        }

        let layout = crate::config::DashboardLayout {
            cards: args
                .cards
                .iter()
                .map(|c| crate::config::CardSlot {
                    id: c.id.clone(),
                    visible: c.visible,
                    limit: c.limit,
                    width: c.width,
                })
                .collect(),
            row_height: args.row_height,
        };
        // 补上没列出的默认卡片，顺序保持用户给的
        Ok(layout.normalized())
    }

    /// 当前所有可用的卡片：内置的几个 + 已装扩展里声明了卡片的。
    ///
    /// 每次调用现扫目录：改布局不是热路径，而缓存会让"刚装的扩展
    /// 排不进布局"变成需要重启才能解决的怪问题。
    pub fn available_cards() -> Vec<(String, String, String)> {
        let mut out: Vec<(String, String, String)> = BUILTIN_CARDS
            .iter()
            .map(|(id, name, about)| (id.to_string(), name.to_string(), about.to_string()))
            .collect();
        // 装了 dashboard.json 的是卡片；没有的按"应用"挂载 ——
        // 应用是整屏界面，放进来要占满一行
        for ext in zex_extension::scan_default() {
            match &ext.card {
                Some(card) => out.push((
                    format!("ext:{}", ext.id),
                    card.title.clone(),
                    format!("扩展「{}」提供的工作台卡片", ext.name),
                )),
                None => out.push((
                    format!("app:{}", ext.id),
                    ext.name.clone(),
                    format!("扩展应用「{}」的完整界面（占整行）", ext.name),
                )),
            }
        }
        out
    }

    /// 把布局渲染成给模型看的文本。
    ///
    /// 模型看不见界面，只能靠这段文字判断自己改成了什么样。
    fn describe(
        layout: &crate::config::DashboardLayout,
        known: &[(String, String, String)],
    ) -> String {
        let mut out = String::from("当前工作台布局（从上到下）：\n");
        for (i, slot) in layout.cards.iter().enumerate() {
            let (name, about) = known
                .iter()
                .find(|(id, _, _)| *id == slot.id)
                .map(|(_, name, about)| (name.as_str(), about.as_str()))
                .unwrap_or(("（未知）", ""));
            let state = if slot.visible { "显示" } else { "隐藏" };
            let limit = slot
                .limit
                .map(|n| format!("，最多 {n} 条"))
                .unwrap_or_default();
            out.push_str(&format!(
                "{}. {} `{}` — {}{} [{state}]\n",
                i + 1,
                name,
                slot.id,
                about,
                limit
            ));
        }
        out
    }
}

#[async_trait]
impl Tool for UpdateDashboardLayout {
    const NAME: &'static str = "update_dashboard_layout";
    const RISK: Risk = Risk::Reversible;

    const HINT: Option<&'static str> = Some(
        "用户想改工作台（首页）的样子时用它 —— 「把任务放到最上面」「把提示藏了」\
         「最近完成只留 3 条」。传完整布局，不是增量。改完界面立刻生效。",
    );

    type Args = UpdateArgs;

    fn description() -> &'static str {
        "调整工作台（首页）的卡片顺序和显隐。\n\n\
         内置卡片：\n\
         - `composer` 新任务输入框，最常用的入口\n\
         - `failed` 需要处理（失败的任务），没有时整块不出现\n\
         - `running` 正在执行，没有时整块不出现\n\
         - `done` 最近完成，默认最多 8 条，可用 limit 改\n\
         - `tips` 三句示例引导，只在一条任务都没有时出现\n\
         扩展有两种：`ext:<id>` 是扩展自带的小卡片（默认半行），\
         `app:<id>` 是把扩展的完整界面嵌进来（默认整行、更高）。\n\n\
         传**完整**布局（从上到下的顺序）。没列出的卡片会被补回默认位置，\
         所以想隐藏某张要显式写 visible: false，不能靠省略。\n\
         每张卡片可用 width 指定占几列（1..=6）：6 是整行，3 是半行，\
         两张 3 会并排、一张 6 会强制换行。内置卡片默认 6，扩展卡片默认 3。\n\
         所有卡片等高，高度用 row_height 统一调（单位 px，默认 200）。\n\
         恢复默认用 `reset: true`。\n\
         改完立即生效，不需要重启。"
    }

    async fn call(&self, _cx: &dyn ToolCtx, args: UpdateArgs) -> Result<ToolOutput> {
        let known = Self::available_cards();
        let layout = Self::build(&args, &known)?;

        let mut cfg = crate::config::read_file_config().unwrap_or_default();
        cfg.dashboard = layout.clone();
        crate::config::save_file_config(&cfg)?;

        // 通知 UI 重绘：不刷新的话用户会觉得"说改好了但没变"
        let _ = self.ev_tx.send(CoreEvent::DashboardChanged).await;
        tracing::info!(布局 = %Self::describe(&layout, &known), "工作台布局已更新");

        Ok(ToolOutput {
            content: format!(
                "已更新，界面立即生效。\n\n{}",
                Self::describe(&layout, &known)
            ),
            is_error: false,
            meta: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试只关心内置卡片，不扫真实扩展目录。
    fn builtin() -> Vec<(String, String, String)> {
        BUILTIN_CARDS
            .iter()
            .map(|(i, n, d)| (i.to_string(), n.to_string(), d.to_string()))
            .collect()
    }

    fn arg(id: &str, visible: bool, limit: Option<usize>) -> CardArg {
        CardArg {
            id: id.into(),
            visible,
            limit,
            width: None,
        }
    }

    /// 空列表要报错，而不是静默变成默认布局 ——
    /// 否则模型传了个空数组，用户看到的是"恢复原样"。
    #[test]
    fn empty_cards_is_rejected() {
        let err = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![],
                reset: false,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap_err();
        assert!(format!("{err}").contains("reset: true"));
    }

    /// 未知 id 要拒绝，并告诉模型有哪些可用。
    #[test]
    fn unknown_id_is_rejected_with_hint() {
        let err = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![arg("weather", true, None)],
                reset: false,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("weather"), "{msg}");
        assert!(msg.contains("composer"), "要列出可用卡片：{msg}");
    }

    /// 同一张卡片出现两次要拦下。
    #[test]
    fn duplicate_id_is_rejected() {
        let err = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![arg("done", true, None), arg("done", false, None)],
                reset: false,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap_err();
        assert!(format!("{err}").contains("两次"));
    }

    /// 只写了一部分卡片：其余补回，顺序保持用户给的。
    #[test]
    fn partial_list_is_completed() {
        let layout = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![arg("done", true, Some(3)), arg("composer", true, None)],
                reset: false,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap();
        assert_eq!(layout.cards.len(), 5, "缺的应补上");
        assert_eq!(layout.cards[0].id, "done", "用户给的顺序要保留");
        assert_eq!(layout.cards[0].limit, Some(3));
    }

    /// reset 忽略 cards，直接回到出厂布局。
    #[test]
    fn reset_wins_over_cards() {
        let layout = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![arg("done", false, None)],
                reset: true,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap();
        assert_eq!(layout.cards.len(), 5);
        assert!(layout.cards.iter().all(|c| c.visible));
    }

    /// 隐藏要显式写 false：省略等于"没提这张"，会被补成显示。
    #[test]
    fn hidden_card_stays_hidden() {
        let layout = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: (0..5)
                    .map(|i| {
                        let id = BUILTIN_CARDS[i].0;
                        arg(id, id != "tips", None)
                    })
                    .collect(),
                reset: false,
                row_height: None,
            },
            &builtin(),
        )
        .unwrap();
        let tips = layout.cards.iter().find(|c| c.id == "tips").unwrap();
        assert!(!tips.visible);
    }

    /// 扩展卡片（`ext:<id>`）必须被接受：它在 available_cards 里出现，
    /// 用户就能通过对话把它排进布局。
    #[test]
    fn extension_card_id_is_accepted() {
        let mut known = builtin();
        known.push(("ext:weather".into(), "天气".into(), "扩展提供".into()));
        let layout = UpdateDashboardLayout::build(
            &UpdateArgs {
                cards: vec![arg("ext:weather", true, None), arg("composer", true, None)],
                reset: false,
                row_height: None,
            },
            &known,
        )
        .unwrap();
        assert_eq!(layout.cards[0].id, "ext:weather", "扩展卡片要排在最前");
        // 内置的缺项被补回，扩展卡片保留
        assert_eq!(layout.cards.len(), 6);
    }

    /// 描述文本要能让模型看懂改成了什么样。
    #[test]
    fn describe_lists_every_card() {
        let layout = crate::config::DashboardLayout::default();
        let text = UpdateDashboardLayout::describe(&layout, &builtin());
        assert!(text.contains("composer"));
        assert!(text.contains("新任务输入框"));
        assert_eq!(text.matches("显示").count(), 5);
    }
}
