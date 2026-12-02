//! 配置读取。
//!
//! 凭据优先从环境变量取（智能体调用时最省事），其次读配置文件。
//! 配置文件刻意放在 `~/.zex/` 之外的一个独立位置，并且要求 600 权限 ——
//! 里面是明文密钥，不能让同机其他用户读到。

use std::path::PathBuf;

use crate::error::{Error, Result};

/// 运行时配置。
#[derive(Debug, Clone)]
pub struct Config {
    /// 服务端地址，如 `http://10.10.10.198:9000`
    pub endpoint: String,
    /// 区域，RustFS 默认 `us-east-1`
    pub region: String,
    /// Access key
    pub access_key: String,
    /// Secret key
    pub secret_key: String,
    /// 默认桶
    pub bucket: String,
    /// 个人目录前缀，如 `研发部/杨文涛/`
    pub home: String,
    /// 共享目录前缀，如 `研发部/共享/`
    pub shared: String,
}

impl Config {
    /// 按「环境变量 → 配置文件」的顺序装配配置。
    ///
    /// 环境变量：
    /// - `RUSTFS_ENDPOINT` / `RUSTFS_REGION` / `RUSTFS_BUCKET`
    /// - `RUSTFS_ACCESS_KEY` / `RUSTFS_SECRET_KEY`
    /// - `RUSTFS_HOME` / `RUSTFS_SHARED`
    pub fn load() -> Result<Self> {
        let file = read_config_file()?;

        let pick = |env: &str, from_file: Option<String>, fallback: &str| -> String {
            std::env::var(env)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .or(from_file)
                .unwrap_or_else(|| fallback.to_string())
        };

        let access_key = pick(
            "RUSTFS_ACCESS_KEY",
            file.as_ref().and_then(|f| f.access_key.clone()),
            "",
        );
        let secret_key = pick(
            "RUSTFS_SECRET_KEY",
            file.as_ref().and_then(|f| f.secret_key.clone()),
            "",
        );

        if access_key.is_empty() || secret_key.is_empty() {
            return Err(Error::Config {
                message: format!(
                    "缺少凭据。要么设置 RUSTFS_ACCESS_KEY / RUSTFS_SECRET_KEY 环境变量，\
                     要么在 {} 里写 access_key / secret_key",
                    config_path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "配置目录".into())
                ),
            });
        }

        Ok(Config {
            endpoint: pick(
                "RUSTFS_ENDPOINT",
                file.as_ref().and_then(|f| f.endpoint.clone()),
                "http://10.10.10.198:9000",
            )
            .trim_end_matches('/')
            .to_string(),
            region: pick(
                "RUSTFS_REGION",
                file.as_ref().and_then(|f| f.region.clone()),
                "us-east-1",
            ),
            access_key,
            secret_key,
            bucket: pick(
                "RUSTFS_BUCKET",
                file.as_ref().and_then(|f| f.bucket.clone()),
                "company-archive",
            ),
            home: pick(
                "RUSTFS_HOME",
                file.as_ref().and_then(|f| f.home.clone()),
                "研发部/杨文涛/",
            ),
            shared: pick(
                "RUSTFS_SHARED",
                file.as_ref().and_then(|f| f.shared.clone()),
                "研发部/共享/",
            ),
        })
    }

    /// 凭据里去掉协议和端口的主机名，用于 Host 头与 TLS SNI。
    pub fn host_header(&self) -> String {
        self.endpoint
            .split("://")
            .nth(1)
            .unwrap_or(&self.endpoint)
            .trim_end_matches('/')
            .to_string()
    }
}

#[derive(Debug, Default, serde::Deserialize)]
struct ConfigFile {
    endpoint: Option<String>,
    region: Option<String>,
    access_key: Option<String>,
    secret_key: Option<String>,
    bucket: Option<String>,
    home: Option<String>,
    shared: Option<String>,
}

/// 配置文件路径：`$XDG_CONFIG_HOME/rustfs-cli/config.json`，
/// 没设就退回 `~/.config/rustfs-cli/config.json`。
pub fn config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs_home().map(|h| h.join(".config")))?;
    Some(base.join("rustfs-cli").join("config.json"))
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn read_config_file() -> Result<Option<ConfigFile>> {
    let Some(path) = config_path() else {
        return Ok(None);
    };
    if !path.exists() {
        return Ok(None);
    }

    check_permissions(&path)?;

    let text = std::fs::read_to_string(&path).map_err(|e| Error::Config {
        message: format!("读取 {} 失败：{}", path.display(), e),
    })?;

    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| Error::Config {
            message: format!("{} 不是合法 JSON：{}", path.display(), e),
        })
}

/// 配置文件里有明文密钥，权限放松了就拒绝使用 —— 与其静默将就，
/// 不如让用户知道需要 `chmod 600`。
#[cfg(unix)]
fn check_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| Error::Config {
        message: format!("读取 {} 的权限失败：{}", path.display(), e),
    })?;
    let mode = meta.permissions().mode() & 0o077;
    if mode != 0 {
        return Err(Error::Config {
            message: format!(
                "{} 权限过宽（同组或其他用户可读），里面是明文密钥。\n\
                 执行：chmod 600 {}",
                path.display(),
                path.display()
            ),
        });
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_permissions(_path: &std::path::Path) -> Result<()> {
    Ok(())
}
