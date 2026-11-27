//! 自动任务的权限范围。
//!
//! 自动任务在没人看着的时候跑，审批弹窗没人点 —— 所以"允许它做什么"
//! 必须**事先写下来**，而不是临场回答。这个结构就是那份声明。
//!
//! **判定逻辑不在这里**（见 `zex_policy::scope::allows`）：这里只是数据，
//! 因为 `UiCommand` 要带着它穿过通道，而 `zex-core` 是通道类型所在的地方，
//! 不该反过来依赖策略层。
//!
//! ## 为什么按范围而不是按开关
//!
//! 一个全局的"自动批准"开关，用起来就会变成"反正我总是点同意"的翻版。
//! 而自动任务是没人盯着的场景，一次的放松会持续生效上百次。范围声明把
//! 每个任务能碰的东西写在明面上，看得见也就改得动。

use serde::{Deserialize, Serialize};

/// 一个自动任务声明的权限范围。
///
/// 默认全空 = 什么都不能改。这是正确的一侧：新任务本该什么都不允许，
/// 由用户逐项打开。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoScope {
    /// 允许写的路径（glob）。例如 `~/Downloads/**`。
    pub write: Vec<String>,
    /// 允许执行的程序名。例如 `mv`、`mkdir`。
    ///
    /// 只匹配**程序名**，不匹配整条命令行：`mv a b` 和
    /// `mv a b; rm -rf /` 的第一段是一样的，放行整条会连后半段一起放行。
    pub shell: Vec<String>,
    /// 是否允许访问网络。
    pub network: bool,
}

impl AutoScope {
    /// 从数据库里的 JSON 读回来。坏 JSON 当"什么都不能做"处理 ——
    /// 权限声明解析失败时应该更保守，而不是更宽松。
    pub fn from_json(raw: &str) -> Self {
        serde_json::from_str(raw).unwrap_or_default()
    }

    /// 序列化成数据库里存的形式。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// 是不是一条权限都没给。
    pub fn is_empty(&self) -> bool {
        self.write.is_empty() && self.shell.is_empty() && !self.network
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_allows_nothing() {
        let s = AutoScope::default();
        assert!(s.is_empty());
        assert!(s.write.is_empty());
        assert!(s.shell.is_empty());
        assert!(!s.network);
    }

    #[test]
    fn round_trips_through_json() {
        let s = AutoScope {
            write: vec!["~/Downloads/**".into()],
            shell: vec!["mv".into()],
            network: true,
        };
        assert_eq!(AutoScope::from_json(&s.to_json()), s);
    }

    /// 坏 JSON 退化成"什么都不能做"，不能退化成"什么都能做"。
    #[test]
    fn broken_json_degrades_to_empty() {
        assert!(AutoScope::from_json("这不是 json").is_empty());
        assert!(AutoScope::from_json("").is_empty());
        // 缺字段也要能用
        let partial = AutoScope::from_json(r#"{"network":true}"#);
        assert!(partial.network);
        assert!(partial.write.is_empty());
    }
}
