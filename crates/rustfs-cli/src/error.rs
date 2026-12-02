//! 错误类型。
//!
//! 面向智能体使用，所以每个变体都要能自己说清「哪里错了、下一步怎么办」，
//! 不能只抛一个 `reqwest::Error` 让调用方去猜。

use std::process::ExitCode;

/// 所有可能的失败。
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// 配置缺失或不合法
    #[error("{message}")]
    Config {
        /// 人话描述
        message: String,
    },

    /// 网络层失败（连不上、超时、TLS）
    #[error("网络错误：{0}")]
    Network(#[from] reqwest::Error),

    /// 本地文件读写失败
    #[error("本地文件 {path} 操作失败：{source}")]
    Io {
        /// 出问题的路径
        path: String,
        /// 底层错误
        #[source]
        source: std::io::Error,
    },

    /// 服务端返回了错误响应
    #[error("服务端拒绝：HTTP {status} {code} {message}")]
    Server {
        /// HTTP 状态码
        status: u16,
        /// S3 错误码，如 `AccessDenied`
        code: String,
        /// S3 错误描述
        message: String,
    },

    /// 用法错误（参数不合法、路径越界）
    #[error("{message}")]
    Usage {
        /// 人话描述
        message: String,
    },
}

impl Error {
    /// 进程退出码。非 0 即失败，让 shell 里的 `&&` 和脚本能判断。
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Usage { .. } | Self::Config { .. } => ExitCode::from(2),
            Self::Server { status, .. } => ExitCode::from((*status).min(255) as u8),
            _ => ExitCode::FAILURE,
        }
    }
}

/// 便捷别名。
pub type Result<T> = std::result::Result<T, Error>;
