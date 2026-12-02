//! 参数解析。
//!
//! 手写而不引 clap：命令一共七个、全局开关四个，clap 会带进三十来个 crate，
//! 而它的自动生成 help 反而会把「给智能体看」的紧凑输出撑得又长又难解析。
//!
//! 约定：
//! - 位置参数按顺序取
//! - `--flag` 是布尔开关
//! - `--key value` 是带值选项
//! - `--json` 时 stdout 只输出一个 JSON 对象，任何人类可读文字都不许混进去

use crate::error::{Error, Result};

/// 解析后的命令行。
#[derive(Debug, Default)]
pub struct Args {
    /// 子命令名
    pub command: String,
    /// 位置参数
    pub positional: Vec<String>,
    /// 布尔开关
    pub flags: Vec<String>,
    /// 带值选项
    pub options: Vec<(String, String)>,
}

impl Args {
    /// 从 `std::env::args()` 解析（跳过可执行文件名）。
    pub fn from_env() -> Result<Self> {
        let raw: Vec<String> = std::env::args().skip(1).collect();
        Self::parse(&raw)
    }

    /// 从字符串列表解析。单独拆出来是为了能写测试。
    pub fn parse(raw: &[String]) -> Result<Self> {
        let mut out = Args::default();

        // 已知带值选项。不在这个名单里的 `--xxx` 一律当布尔开关，
        // 这样 `--help` `--json` `--long` 不需要额外登记。
        const VALUE_OPTS: &[&str] = &[
            "bucket",
            "home",
            "shared",
            "prefix",
            "to",
            "expires",
            "max-bytes",
            "pages",
        ];

        let mut i = 0;
        while i < raw.len() {
            let arg = &raw[i];

            if let Some(stripped) = arg.strip_prefix("--") {
                let (name, inline_value) = match stripped.split_once('=') {
                    Some((n, v)) => (n.to_string(), Some(v.to_string())),
                    None => (stripped.to_string(), None),
                };

                if let Some(v) = inline_value {
                    out.options.push((name, v));
                } else if VALUE_OPTS.contains(&name.as_str()) {
                    let value = raw.get(i + 1).ok_or_else(|| Error::Usage {
                        message: format!("--{} 需要跟一个值", name),
                    })?;
                    out.options.push((name, value.clone()));
                    i += 1;
                } else {
                    out.flags.push(name);
                }
            } else if arg.len() > 1 && arg.starts_with('-') && !arg.starts_with("--") {
                // 单横线短开关，如 `-r`。
                //
                // 早先没有这一支：`-r` 落进了下面的「位置参数」分支，
                // 于是 `cp -r 源 目标` 被读成 `cp` 位置参数是
                // ["-r", "源", "目标"] —— 源变成了字面量 "-r"，
                // 报出来是「403 访问 -r 目录被拒绝」，离真相十万八千里。
                //
                // 支持 `-r` 和合并写法 `-rf`（每个字母一个开关）。
                // 不支持 `-o value` 这种带值的短选项：本工具用不到，
                // 真需要时一律写成 `--option value`。
                for ch in arg.chars().skip(1) {
                    if ch == '-' {
                        return Err(Error::Usage {
                            message: format!("无法识别的参数 `{}`", arg),
                        });
                    }
                    out.flags.push(ch.to_string());
                }
            } else if arg == "-" {
                // 单独的 `-` 当普通位置参数（习惯上表示 stdin/stdout）
                if out.command.is_empty() {
                    out.command = arg.clone();
                } else {
                    out.positional.push(arg.clone());
                }
            } else if out.command.is_empty() {
                out.command = arg.clone();
            } else {
                out.positional.push(arg.clone());
            }

            i += 1;
        }

        Ok(out)
    }

    /// 取带值选项。
    pub fn option(&self, name: &str) -> Option<&str> {
        self.options
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// 布尔开关是否存在。
    pub fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    /// 第 n 个位置参数（从 0 开始）。
    pub fn arg(&self, n: usize) -> Option<&str> {
        self.positional.get(n).map(|s| s.as_str())
    }

    /// 必须存在的第 n 个位置参数，否则报用法错误。
    pub fn need_arg(&self, n: usize, usage: &str) -> Result<&str> {
        self.arg(n).ok_or_else(|| Error::Usage {
            message: format!("缺少参数。用法：{}", usage),
        })
    }
}

#[cfg(test)]
// 测试里 unwrap 失败就是断言失败，位置由 backtrace 指出来；
// 换成 ? 或 match 只会让每个断言多三行，读起来更糟。
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn parse(v: &[&str]) -> Args {
        let owned: Vec<String> = v.iter().map(|s| s.to_string()).collect();
        Args::parse(&owned).expect("应当解析成功")
    }

    #[test]
    fn command_then_positionals() {
        let a = parse(&["ls", "研发部/杨文涛/"]);
        assert_eq!(a.command, "ls");
        assert_eq!(a.arg(0), Some("研发部/杨文涛/"));
        assert_eq!(a.arg(1), None);
    }

    #[test]
    fn value_option_consumes_next() {
        let a = parse(&["ls", "--bucket", "other", "prefix/"]);
        assert_eq!(a.option("bucket"), Some("other"));
        assert_eq!(a.arg(0), Some("prefix/"));
    }

    #[test]
    fn inline_value_option() {
        let a = parse(&["share", "a.txt", "--expires=3600"]);
        assert_eq!(a.option("expires"), Some("3600"));
    }

    #[test]
    fn boolean_flags_do_not_eat_values() {
        let a = parse(&["ls", "--json", "--long"]);
        assert!(a.flag("json"));
        assert!(a.flag("long"));
        assert!(a.positional.is_empty());
    }

    #[test]
    fn short_flags_are_flags_not_positionals() {
        // 这条守着 `cp -r 源 目标` 不被读成 src="-r" 的坑
        let a = parse(&["cp", "-r", "me:/src", "me:/dst"]);
        assert!(a.flag("r"));
        assert_eq!(a.arg(0), Some("me:/src"));
        assert_eq!(a.arg(1), Some("me:/dst"));
    }

    #[test]
    fn merged_short_flags_split() {
        let a = parse(&["cp", "-rf", "a", "b"]);
        assert!(a.flag("r"));
        assert!(a.flag("f"));
        assert_eq!(a.arg(0), Some("a"));
    }

    #[test]
    fn missing_value_is_usage_error() {
        let owned: Vec<String> = ["ls", "--bucket"].iter().map(|s| s.to_string()).collect();
        assert!(Args::parse(&owned).is_err());
    }
}
