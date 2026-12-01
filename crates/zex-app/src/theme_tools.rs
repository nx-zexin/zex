//! 主题自检工具：把"这组颜色能不能看清"变成模型能读的一次调用。
//!
//! # 为什么需要它
//!
//! 主题格式很简单（21 个颜色字段 + 一段背景图），模型照着文档就能写出
//! 合法 JSON。真正会翻车的是**配色决策**：正文压在底色上够不够清楚、
//! 悬停态看不看得出、背景图会不会把字吃掉。这些不是格式问题，写完
//! 也不会有任何报错 —— 只有用户盯着屏幕说"字糊了"。
//!
//! 所以这个工具回答的不是"合法吗"，是"**能读吗**"。
//!
//! # 阈值从哪来
//!
//! 全部来自内置主题的实测值（见 `docs/THEMES.md`），不是拍脑袋定的：
//! 内置浅色 `text`/`bg_main` 是 16.10:1，`text_dim` 是 2.64:1。
//! 阈值取在"内置主题过得了、明显劣于它就报出来"的位置。定太严
//! 会让每一份手写主题都被否，定太松等于没检查。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use zex_core::tool::{Tool, ToolCtx, ToolOutput};
use zex_core::{Error, Result, Risk};

use crate::theme::{self, BackgroundSpec, Palette, ThemeFile};

/// `theme_check` 的参数。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckArgs {
    /// 要检查的主题文件路径。省略时检查 `~/.zex/themes/` 下全部主题。
    #[serde(default)]
    pub path: Option<String>,
}

/// 检查一份自定义主题。
pub struct ThemeCheck;

// ─── 颜色计算 ───

/// sRGB 单通道转线性值。直接拿 0-255 当亮度算会把对比度估高。
fn channel_lum(c: u8) -> f32 {
    let s = c as f32 / 255.0;
    if s <= 0.039_28 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

/// 相对亮度（WCAG 定义）。
fn luminance(rgb: u32) -> f32 {
    let r = ((rgb >> 16) & 0xFF) as u8;
    let g = ((rgb >> 8) & 0xFF) as u8;
    let b = (rgb & 0xFF) as u8;
    0.2126 * channel_lum(r) + 0.7152 * channel_lum(g) + 0.0722 * channel_lum(b)
}

/// 两个亮度之间的对比度。
fn contrast_of_lum(a: f32, b: f32) -> f32 {
    let (hi, lo) = if a > b { (a, b) } else { (b, a) };
    (hi + 0.05) / (lo + 0.05)
}

/// 两色的对比度。
fn contrast(a: u32, b: u32) -> f32 {
    contrast_of_lum(luminance(a), luminance(b))
}

/// 背景图以 `opacity` 压在底色上之后，实际看到的亮度。
///
/// 这是 `theme_check` 存在的主要理由：配了背景图之后，所有对比度都不再
/// 由 `bg_main` 决定，而是由这张图混合后的结果决定。模型凭感觉给一个
/// `opacity`，很可能刚好把正文压到读不清的区间。
fn blended_lum(bg_main: u32, img_lum: f32, opacity: f32) -> f32 {
    luminance(bg_main) * (1.0 - opacity) + img_lum * opacity
}

/// 在保持对比度不低于 `target` 的前提下，`opacity` 最大能到多少。
///
/// 用二分而不是解方程：混合是线性的，但对比度取的是亮度的比值，
/// 分段（谁亮谁暗会随 opacity 换边），解析解要分情况讨论，容易写错。
fn max_opacity(bg_main: u32, img_lum: f32, fg_lum: f32, target: f32) -> Option<f32> {
    let ok = |op: f32| contrast_of_lum(fg_lum, blended_lum(bg_main, img_lum, op)) >= target;
    if !ok(0.0) {
        // 纯色底就已经不达标，背景图不是原因
        return None;
    }
    if ok(1.0) {
        return Some(1.0);
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if ok(mid) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Some(lo)
}

/// 图片的平均相对亮度。读不了返回 `None`（不是错误，只是检查不了）。
fn image_luminance(path: &Path) -> Option<f32> {
    // 先缩到 256px 再遍历：原图两百万像素逐个算要走几十毫秒，
    // 而这个工具是给模型"改完立刻复查"用的，快一点体验差很多
    let img = image::open(path).ok()?;
    let small = img.thumbnail(256, 256).to_rgb8();
    let mut sum = 0.0f64;
    let mut n = 0u64;
    for px in small.pixels() {
        let packed = ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32;
        sum += luminance(packed) as f64;
        n += 1;
    }
    if n == 0 {
        return None;
    }
    Some((sum / n as f64) as f32)
}

// ─── 检查规则 ───

/// 一条"某色压在某底上"的最低要求。
struct Requirement {
    fg: &'static str,
    bg: &'static str,
    min: f32,
    why: &'static str,
}

/// 硬性要求：低于这个数就是"看不清"，不是风格问题。
///
/// 阈值全部取自内置主题的实测值往下留一点余量 —— 见模块文档。
const REQUIREMENTS: &[Requirement] = &[
    Requirement {
        fg: "text",
        bg: "bg_main",
        min: 4.5,
        why: "正文直接画在主背景上，低于这个数长段落读起来吃力",
    },
    Requirement {
        fg: "text",
        bg: "bg_tool",
        min: 4.5,
        why: "工具卡片和用户气泡用的是次级容器色",
    },
    Requirement {
        fg: "text",
        bg: "bg_input",
        min: 4.5,
        why: "输入框里的字",
    },
    Requirement {
        fg: "text",
        bg: "bg_hover",
        min: 4.0,
        why: "鼠标悬停时底色会变，文字不能跟着糊",
    },
    Requirement {
        fg: "text_muted",
        bg: "bg_main",
        min: 3.5,
        why: "时间戳、参数摘要这类次要信息",
    },
    Requirement {
        fg: "text_dim",
        bg: "bg_main",
        min: 2.5,
        why: "分区标题、提示语，全站最浅的一档字",
    },
    Requirement {
        fg: "on_brand",
        bg: "brand",
        min: 4.5,
        why: "按钮上的字压在品牌色上",
    },
    Requirement {
        fg: "ok",
        bg: "ok_soft",
        min: 2.0,
        why: "成功标记",
    },
    Requirement {
        fg: "danger",
        bg: "danger_soft",
        min: 2.0,
        why: "失败、危险标记",
    },
];

fn pick(p: &Palette, name: &str) -> Option<u32> {
    Some(match name {
        "text" => p.text,
        "text_muted" => p.text_muted,
        "text_dim" => p.text_dim,
        "bg_main" => p.bg_main,
        "bg_tool" => p.bg_tool,
        "bg_input" => p.bg_input,
        "bg_hover" => p.bg_hover,
        "brand" => p.brand,
        "on_brand" => p.on_brand,
        "ok" => p.ok,
        "ok_soft" => p.ok_soft,
        "danger" => p.danger,
        "danger_soft" => p.danger_soft,
        _ => return None,
    })
}

/// 检查一套配色，把问题追加到 `out`。
fn check_palette(label: &str, p: &Palette, bg: Option<&BackgroundSpec>, out: &mut Vec<String>) {
    // 1. 对比度硬指标
    for r in REQUIREMENTS {
        let (Some(fg), Some(bgc)) = (pick(p, r.fg), pick(p, r.bg)) else {
            continue;
        };
        let c = contrast(fg, bgc);
        if c < r.min {
            out.push(format!(
                "[警告] {label}: `{}` 在 `{}` 上只有 {c:.2}:1（建议 ≥ {:.1}）—— {}",
                r.fg, r.bg, r.min, r.why
            ));
        }
    }

    // 2. 层级：悬停态要看得出来，而且方向要对
    let main_lum = luminance(p.bg_main);
    let hover_lum = luminance(p.bg_hover);
    let delta = hover_lum - main_lum;
    if delta.abs() < 0.004 {
        out.push(format!(
            "[警告] {label}: `bg_hover` 和 `bg_main` 几乎同色（亮度差 {:.1}%），\
             鼠标悬停时用户看不出反馈",
            delta.abs() * 100.0
        ));
    } else if p.is_dark && delta < 0.0 {
        out.push(format!(
            "[警告] {label}: 深色主题的 `bg_hover` 比 `bg_main` 更暗（{:.1}%）。\
             深色下应该**变亮** —— 变暗看起来像「被按下去」或「禁用」",
            delta * 100.0
        ));
    } else if !p.is_dark && delta > 0.0 {
        out.push(format!(
            "[警告] {label}: 浅色主题的 `bg_hover` 比 `bg_main` 更亮（{:+.1}%）。\
             浅色下应该**变暗**；比背景还亮会让人觉得那块是空的",
            delta * 100.0
        ));
    }

    // 3. 层级：工具卡片要能从背景里分出来
    let tool_delta = (luminance(p.bg_tool) - main_lum).abs();
    if tool_delta < 0.002 {
        out.push(format!(
            "[警告] {label}: `bg_tool` 和 `bg_main` 只差 {:.1}%，\
             工具卡片会糊在背景里、看不出边界",
            tool_delta * 100.0
        ));
    }

    // 4. 品牌色要压得住底色，否则按钮"陷进去"
    let brand_c = contrast(p.brand, p.bg_main);
    if brand_c < 2.5 {
        out.push(format!(
            "[警告] {label}: `brand` 在 `bg_main` 上只有 {brand_c:.2}:1（建议 ≥ 2.5）—— \
             主操作按钮会和背景融在一起"
        ));
    }

    // 5. 背景图：把对比度重算一遍
    if let Some(spec) = bg {
        let Some(img_lum) = image_luminance(&spec.image) else {
            out.push(format!(
                "[警告] {label}: 背景图 {} 读不了（文件不存在或格式不支持），\
                 运行时这张图不会显示",
                spec.image.display()
            ));
            return;
        };

        let text_lum = luminance(p.text);
        let pure = contrast_of_lum(text_lum, main_lum);
        let blended = blended_lum(p.bg_main, img_lum, spec.opacity);
        let actual = contrast_of_lum(text_lum, blended);

        if actual < 4.5 {
            let mut hint = String::new();
            if let Some(max) = max_opacity(p.bg_main, img_lum, text_lum, 4.5) {
                hint = format!("，`opacity` 降到 {max:.2} 以下就够");
            }
            out.push(format!(
                "[警告] {label}: 背景图把正文对比度从 {pure:.2}:1 拖到 {actual:.2}:1\
                 （opacity {:.2}，图片平均亮度 {:.0}/255）{hint}",
                spec.opacity,
                img_lum * 255.0
            ));
        }
    }
}

// ─── 输出 ───

/// 一组关键数值，模型据此判断"改了之后差多少"。
fn numbers_table(label: &str, p: &Palette) -> String {
    let mut s = format!("关键数值（{label}）：\n");
    for r in REQUIREMENTS {
        let (Some(fg), Some(bgc)) = (pick(p, r.fg), pick(p, r.bg)) else {
            continue;
        };
        let c = contrast(fg, bgc);
        let mark = if c >= r.min { "✓" } else { "✗" };
        s.push_str(&format!(
            "  {:<10} / {:<10} {:6.2}  {mark} (≥{:.1})\n",
            r.fg, r.bg, c, r.min
        ));
    }
    s
}

impl ThemeCheck {
    /// 检查一个文件。返回 (报告行, 是否致命)。
    fn check_file(&self, path: &Path) -> (Vec<String>, bool) {
        let mut out = Vec::new();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();

        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => return (vec![format!("[错误] {name}: 读不了（{e}）")], true),
        };

        let file: ThemeFile = match serde_json::from_str(&text) {
            Ok(f) => f,
            Err(e) => {
                // serde 的报错会带上"不认识 field `brnad`"，正是模型要的信息
                return (
                    vec![format!(
                        "[错误] {name}: JSON 解析失败 —— {e}\n\
                         提示：字段名拼错会整份失效（不做静默忽略），颜色值要是 #rrggbb"
                    )],
                    true,
                );
            }
        };

        let dir = path.parent();
        let resolved = theme::resolve_in(&file, dir);

        for p in &resolved.problems {
            out.push(format!("[错误] {}: {p}", file.name));
        }
        let mut fatal = !resolved.problems.is_empty();

        // 背景图文件不存在在 resolve 阶段不查（那是纯函数），这里补上
        for (label, bg) in [("light", &resolved.light_bg), ("dark", &resolved.dark_bg)] {
            if let Some(spec) = bg {
                if !spec.image.exists() {
                    out.push(format!(
                        "[警告] {}: {label} 的背景图找不到（{}）",
                        file.name,
                        spec.image.display()
                    ));
                }
            }
        }

        check_palette(
            "light",
            &resolved.light,
            resolved.light_bg.as_ref(),
            &mut out,
        );
        check_palette("dark", &resolved.dark, resolved.dark_bg.as_ref(), &mut out);

        out.push(String::new());
        out.push(numbers_table("light", &resolved.light));
        out.push(numbers_table("dark", &resolved.dark));

        // 只有"用不了"才算失败；对比度不足是建议 —— 用户可能就是想要低对比
        if out.iter().any(|l| l.starts_with("[错误]")) {
            fatal = true;
        }
        (out, fatal)
    }
}

#[async_trait]
impl Tool for ThemeCheck {
    const NAME: &'static str = "theme_check";
    const RISK: Risk = Risk::ReadOnly;
    type Args = CheckArgs;

    fn description() -> &'static str {
        "检查一份自定义主题能不能用、字读不读得清。写完主题文件后调用它。\
         它算的是 WCAG 对比度（正文/次要文字/按钮字各一条线）、明暗层级方向\
         （浅色主题的悬停底色该变暗、深色该变亮），以及**背景图会不会把正文\
         压得读不清** —— 这条会给出 `opacity` 的建议上限。\
         它不判断好不好看：对比度达标只是「能读」，审美需要用户自己看。"
    }

    async fn call(&self, cx: &dyn ToolCtx, args: CheckArgs) -> Result<ToolOutput> {
        let targets: Vec<PathBuf> = match args.path.as_deref().map(str::trim) {
            Some(p) if !p.is_empty() => {
                let path = cx.resolve_path(p)?;
                if !path.exists() {
                    return Err(Error::BadArgs {
                        tool: Self::NAME.into(),
                        message: format!("找不到主题文件：{}", path.display()),
                    });
                }
                vec![path]
            }
            _ => {
                let dir = theme::themes_dir();
                let mut found = Vec::new();
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if p.extension().and_then(|x| x.to_str()) == Some("json") {
                            found.push(p);
                        }
                    }
                }
                found.sort();
                if found.is_empty() {
                    return Ok(ToolOutput {
                        content: format!(
                            "{} 下没有主题文件。自定义主题要放在这个目录，\
                             或者直接用 path 参数指一个文件。",
                            dir.display()
                        ),
                        is_error: false,
                        meta: None,
                    });
                }
                found
            }
        };

        let mut lines: Vec<String> = Vec::new();
        let mut any_fatal = false;
        for path in &targets {
            let (out, fatal) = self.check_file(path);
            lines.extend(out);
            any_fatal |= fatal;
            if targets.len() > 1 {
                lines.push(String::new());
            }
        }

        let summary = if any_fatal {
            "有错误：这份主题不会按预期生效，先按上面 [错误] 改。"
        } else if lines.iter().any(|l| l.starts_with("[警告]")) {
            "能加载，没有致命错误。上面的 [警告] 是「读起来可能吃力」的地方，\
             调不调由用户决定 —— 但正文那条低于 4.5 建议改掉。"
        } else {
            "全部通过：格式合法，对比度和层级都在内置主题的区间内。\
             剩下的就是好不好看，那需要用户亲眼看。"
        };

        Ok(ToolOutput {
            content: format!("{}\n\n{summary}", lines.join("\n")),
            is_error: any_fatal,
            meta: Some(serde_json::json!({
                "checked": targets.len(),
                "fatal": any_fatal,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 白底黑字应该是 21:1，这是 WCAG 公式的标定值。
    #[test]
    fn contrast_matches_known_values() {
        let c = contrast(0x000000, 0xFFFFFF);
        assert!((c - 21.0).abs() < 0.01, "黑白对比度应约 21，实际 {c}");
        // 同色对比度是 1
        assert!((contrast(0x2563EB, 0x2563EB) - 1.0).abs() < 0.001);
    }

    /// 工具元数据要能被 agent 读清楚：名字对、描述里说清了"什么时候用"。
    /// schema 里 path 必须是可选（不传 = 检查全部），否则模型每次都得编一个。
    #[test]
    fn tool_spec_is_discoverable() {
        use zex_core::tool::ErasedTool;
        let spec = ThemeCheck.spec();
        assert_eq!(spec.name, "theme_check");
        assert!(
            spec.description.contains("对比度"),
            "描述要说清它算的是什么：{}",
            spec.description
        );
        let required = spec
            .input_schema
            .get("required")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        assert!(
            !required.iter().any(|v| v == "path"),
            "path 不能是必填：不传时检查整个主题目录"
        );
        assert_eq!(spec.risk, Risk::ReadOnly, "只读文件，不该要用户审批");
    }

    /// 内置主题必须自己过得了这套阈值 —— 否则规则就是错的，
    /// 用户照内置抄反而被报一堆问题。
    #[test]
    fn builtin_palettes_pass_all_requirements() {
        for (label, p) in [("light", Palette::light()), ("dark", Palette::dark())] {
            let mut out = Vec::new();
            check_palette(label, &p, None, &mut out);
            assert!(
                out.is_empty(),
                "内置 {label} 主题不该有任何警告，实际：\n{}",
                out.join("\n")
            );
        }
    }

    /// 把字和底设成几乎一样，必须报出来。
    #[test]
    fn unreadable_text_is_reported() {
        let mut p = Palette::light();
        p.text = 0xF0F0F0; // 白底上的浅灰
        let mut out = Vec::new();
        check_palette("light", &p, None, &mut out);
        assert!(
            out.iter().any(|l| l.contains("text") && l.contains("4.5")),
            "浅色正文应该被判不合格：{out:?}"
        );
    }

    /// 深色主题里把悬停做成更暗：方向反了，要提示。
    #[test]
    fn dark_hover_going_darker_is_flagged() {
        let mut p = Palette::dark();
        p.bg_hover = 0x101010; // 比 bg_main (0x1A1B1E) 还暗
        let mut out = Vec::new();
        check_palette("dark", &p, None, &mut out);
        assert!(
            out.iter()
                .any(|l| l.contains("bg_hover") && l.contains("变亮")),
            "深色主题的悬停方向反了应该提示：{out:?}"
        );
    }

    /// 浅色主题里悬停比背景还亮，同样不对。
    #[test]
    fn light_hover_going_brighter_is_flagged() {
        let mut p = Palette::light();
        p.bg_hover = 0xFFFFFF; // 和 bg_main 一样白
        let mut out = Vec::new();
        check_palette("light", &p, None, &mut out);
        assert!(
            out.iter().any(|l| l.contains("bg_hover")),
            "浅色主题悬停无变化应该提示：{out:?}"
        );
    }

    /// 背景图压得太重时，要算出"降到多少才够"。
    #[test]
    fn background_opacity_advice_is_computed() {
        let bg_main = Palette::light().bg_main; // 白
        let text_lum = luminance(0x202124);
        // 一张很暗的图（亮度 0.06 左右）
        let img_lum = 0.06;
        let max = max_opacity(bg_main, img_lum, text_lum, 4.5).expect("纯色底达标，应该有解");
        assert!(max > 0.0 && max < 1.0, "应该给出一个中间值，实际 {max}");

        // 在建议值上刚好达标，稍微超过就不达标
        let at = contrast_of_lum(text_lum, blended_lum(bg_main, img_lum, max));
        assert!(at >= 4.49, "按建议值应该达标，实际 {at:.3}");
        let over = contrast_of_lum(text_lum, blended_lum(bg_main, img_lum, max + 0.08));
        assert!(over < 4.5, "超出建议值应该不达标，实际 {over:.3}");
    }

    /// 纯色底本来就不达标时，不该给出"opacity 上限"（问题不在图）。
    #[test]
    fn no_opacity_advice_when_flat_color_already_fails() {
        let bg_main = 0xFFFFFF;
        let fg_lum = luminance(0xF8F8F8); // 白底白字
        assert!(max_opacity(bg_main, 0.5, fg_lum, 4.5).is_none());
    }

    /// 字段拼错要报错，而且信息要能指导修改。
    #[test]
    fn typo_field_is_fatal_with_actionable_message() {
        let dir = std::env::temp_dir().join(format!("zex-tc-typo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.json");
        std::fs::write(
            &path,
            r##"{ "name": "拼错", "light": { "brnad": "#ff0000" } }"##,
        )
        .unwrap();

        let (out, fatal) = ThemeCheck.check_file(&path);
        assert!(fatal, "拼错字段应该是致命错误");
        assert!(
            out.iter()
                .any(|l| l.starts_with("[错误]") && l.contains("brnad")),
            "要指出是哪个字段错了：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 一份完全照内置抄的主题应该零警告 —— 这是"规则不过严"的活证明。
    #[test]
    fn theme_echoing_builtin_has_no_warnings() {
        let dir = std::env::temp_dir().join(format!("zex-tc-echo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.json");
        std::fs::write(&path, r##"{ "name": "照抄" }"##).unwrap();

        let (out, fatal) = ThemeCheck.check_file(&path);
        assert!(!fatal);
        assert!(
            !out.iter().any(|l| l.starts_with("[警告]")),
            "空主题等于内置配色，不该有警告：{out:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
