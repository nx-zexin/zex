//! 输出格式化。
//!
//! 两种模式共用一个 `Reporter`：
//! - 默认：给人看，带颜色和对齐
//! - `--json`：给智能体/脚本看，stdout 上只有一个 JSON 对象
//!
//! 这个区分是刻意的 —— 智能体解析带颜色的表格要写一堆正则，而人看纯 JSON
//! 又累得慌。

use crate::s3::Entry;

/// 输出模式。
pub struct Reporter {
    json: bool,
    color: bool,
}

impl Reporter {
    /// 构造。`color` 由调用方按「是否为 tty」决定。
    pub fn new(json: bool, color: bool) -> Self {
        Self { json, color }
    }

    /// 是否 JSON 模式。
    pub fn is_json(&self) -> bool {
        self.json
    }

    /// 打印目录列表。
    pub fn listing(&self, prefix: &str, entries: &[Entry], truncated: bool) {
        if self.json {
            let arr: Vec<serde_json::Value> = entries
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "key": e.key,
                        "name": relative_name(&e.key, prefix),
                        "type": if e.is_dir { "dir" } else { "file" },
                        "size": e.size,
                        "modified": e.modified,
                    })
                })
                .collect();
            print_json(&serde_json::json!({
                "ok": true,
                "prefix": prefix,
                "count": entries.len(),
                "truncated": truncated,
                "entries": arr,
            }));
            return;
        }

        if entries.is_empty() {
            println!(
                "（空目录：{}）",
                if prefix.is_empty() { "/" } else { prefix }
            );
            return;
        }

        for e in entries {
            let name = relative_name(&e.key, prefix);
            if e.is_dir {
                println!("{}/", self.paint(name, "\x1b[34m"));
            } else {
                println!(
                    "{:<12} {}",
                    self.paint(&human_size(e.size), "\x1b[90m"),
                    name
                );
            }
        }
        println!(
            "\n{} 项{}",
            entries.len(),
            if truncated {
                "（已截断，用 --pages 翻更多）"
            } else {
                ""
            }
        );
    }

    /// 打印一条普通信息。
    pub fn info(&self, message: &str) {
        if self.json {
            print_json(&serde_json::json!({ "ok": true, "message": message }));
        } else {
            println!("{}", message);
        }
    }

    /// 打印成功，带结构化字段。
    pub fn success(&self, message: &str, extra: serde_json::Value) {
        if self.json {
            let mut obj = serde_json::json!({ "ok": true, "message": message });
            if let (Some(dst), Some(src)) = (obj.as_object_mut(), extra.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            print_json(&obj);
        } else {
            println!("{}", self.paint(message, "\x1b[32m"));
        }
    }

    /// 打印错误。错误永远走 stderr，这样 `| jq` 不会被干扰。
    pub fn error(&self, err: &crate::error::Error) {
        if self.json {
            let obj = serde_json::json!({
                "ok": false,
                "error": err.to_string(),
            });
            eprintln!("{}", obj);
        } else {
            eprintln!("{} {}", self.paint("错误：", "\x1b[31m"), err);
        }
    }

    fn paint(&self, text: &str, code: &str) -> String {
        if self.color {
            format!("{}{}\x1b[0m", code, text)
        } else {
            text.to_string()
        }
    }
}

fn print_json(v: &serde_json::Value) {
    // 紧凑单行：智能体解析时最省事，且不会被换行切断
    println!("{}", v);
}

/// 从完整 key 里去掉前缀，得到当前层显示的名字。
fn relative_name<'a>(key: &'a str, prefix: &str) -> &'a str {
    key.strip_prefix(prefix)
        .unwrap_or(key)
        .trim_end_matches('/')
}

/// 人类可读的大小。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

#[cfg(test)]
// 测试里 unwrap 失败就是断言失败，位置由 backtrace 指出来；
// 换成 ? 或 match 只会让每个断言多三行，读起来更糟。
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_correctly() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(1024), "1.0 KiB");
        assert_eq!(human_size(1536), "1.5 KiB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MiB");
    }

    #[test]
    fn relative_name_strips_prefix_and_slash() {
        assert_eq!(
            relative_name("研发部/杨文涛/a.txt", "研发部/杨文涛/"),
            "a.txt"
        );
        assert_eq!(relative_name("研发部/杨文涛/sub/", "研发部/杨文涛/"), "sub");
    }
}
