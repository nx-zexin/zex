//! rustfs-cli —— RustFS / S3 文件管理命令行。
//!
//! 设计目标是「智能体能放心调」：每个命令都有 `--json` 模式、错误走 stderr
//! 且带非零退出码、路径用 `~/` 和 `@shared/` 别名省掉长前缀。

mod cli;
mod config;
mod error;
mod output;
mod s3;
mod sigv4;
mod transfer;

use std::path::PathBuf;

use cli::Args;
use config::Config;
use error::{Error, Result};
use output::Reporter;
use s3::S3;

const USAGE: &str = r#"rustfs-cli —— RustFS / S3 文件管理

用法：
  rustfs-cli <命令> [参数] [--json]

路径别名（推荐用它们，省掉长前缀）：
  me:/notes/x.md    → 个人目录下的 notes/x.md
  me:               → 个人目录本身
  shared:/模板/     → 共享目录
  /研发部/杨文涛/a  → 桶根开始的完整路径

（别名不用 ~/ 是因为它会被 shell 展开成 $HOME，程序看不到波浪号。）

命令：
  ls [路径]              列出目录（不递归）
  tree [路径]            递归列出全部对象
  upload <本地> [远端]   上传文件。远端省略则传到当前个人目录同名
  download <远端> [本地] 下载文件。本地省略则存到当前目录同名
  cat <远端>             把对象内容打到 stdout
  cp [-r] <源> <目标>    复制。目标已存在当目录，不存在当新名字
  mv [-r] <源> <目标>    移动。本质是「复制 + 删源」，不是原子操作
  rm [-r] <路径...>      删除对象；删目录必须加 -r
  mkdir <路径>           建目录
  share <路径>           生成预签名下载链接
  stat <路径>            看单个对象的大小与修改时间
  whoami                 显示当前配置（不打印密钥）

全局开关：
  -r, --recursive        目录操作必须显式加这个（和 cp/mv 一致）
  --json                 输出单行 JSON，供程序解析
  --bucket <名>          临时换桶
  --pages <n>            列举最多翻几页（默认 20，每页 1000）
  --max-bytes <n>        cat 允许的最大字节数（默认 8 MiB）

cp / mv 语义（与系统命令对齐）：
  目标是已存在的目录 → 拷成 目标/源名
  目标不存在         → 当成新的文件名
  源是目录           → 必须加 -r
"#;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let args = match Args::from_env() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{}", e);
            return e.exit_code();
        }
    };

    let json = args.flag("json");
    let use_color = std::io::IsTerminal::is_terminal(&std::io::stdout()) && !json;
    let reporter = Reporter::new(json, use_color);

    if args.command.is_empty() || args.command == "help" || args.flag("help") {
        if json {
            reporter.info("用 --json 时需要给一个命令；直接运行 rustfs-cli 看用法");
        } else {
            print!("{}", USAGE);
        }
        return std::process::ExitCode::SUCCESS;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .init();

    match run(&args, &reporter).await {
        Ok(code) => code,
        Err(e) => {
            reporter.error(&e);
            e.exit_code()
        }
    }
}

async fn run(args: &Args, reporter: &Reporter) -> Result<std::process::ExitCode> {
    let mut cfg = Config::load()?;
    // 命令行换桶优先于配置
    if let Some(b) = args.option("bucket") {
        cfg.bucket = b.to_string();
    }

    let client = S3::new(&cfg)?;
    let pages: usize = args
        .option("pages")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20);

    match args.command.as_str() {
        "whoami" => {
            let info = serde_json::json!({
                "endpoint": cfg.endpoint,
                "bucket": cfg.bucket,
                "region": cfg.region,
                "access_key": cfg.access_key,
                "home": cfg.home,
                "shared": cfg.shared,
            });
            if reporter.is_json() {
                reporter.success("配置已加载", info);
            } else {
                println!("endpoint    {}", cfg.endpoint);
                println!("bucket      {}", cfg.bucket);
                println!("region      {}", cfg.region);
                println!("access_key  {}", cfg.access_key);
                println!("home        {}", cfg.home);
                println!("shared      {}", cfg.shared);
            }
        }

        "ls" => {
            let path = args.arg(0).unwrap_or("");
            let key = resolve_dir(&cfg, path)?;
            let listing = client.list(&key, pages).await?;

            // 空的列举结果有两种含义：空目录，或者这个目录根本不存在。
            // 区分它们要额外一次 HEAD —— 但「我明明传上去了却说空目录」
            // 是最容易让人怀疑工具坏了的场景，这一下值得花。
            if listing.entries.is_empty() && !key.is_empty() {
                let exists = match client.head(&key).await? {
                    Some(_) => true,
                    None => !client.list(&key, 1).await?.entries.is_empty(),
                };
                if !exists {
                    return Err(Error::Usage {
                        message: format!(
                            "目录不存在：{}\n  用 `rustfs-cli ls {}` 看上一层有什么",
                            key,
                            key.trim_end_matches('/')
                                .rsplit_once('/')
                                .map(|(parent, _)| parent.to_string())
                                .unwrap_or_else(|| "me:".to_string())
                        ),
                    });
                }
            }

            reporter.listing(&key, &listing.entries, listing.truncated);
        }

        "tree" => {
            let path = args.arg(0).unwrap_or("");
            let key = resolve_dir(&cfg, path)?;
            let listing = client.list_recursive(&key, pages).await?;
            for e in &listing.entries {
                if e.is_dir {
                    continue;
                }
                let name = e.key.strip_prefix(&key).unwrap_or(&e.key);
                println!("{:<12} {}", output::human_size(e.size), name);
            }
            if !reporter.is_json() {
                println!(
                    "\n{} 个文件",
                    listing.entries.iter().filter(|e| !e.is_dir).count()
                );
            }
        }

        "upload" => {
            let local = args.need_arg(0, "rustfs-cli upload <本地文件> [远端路径]")?;
            let local_path = PathBuf::from(local);
            if !local_path.is_file() {
                return Err(Error::Usage {
                    message: format!("{} 不是文件或不存在", local),
                });
            }

            let file_name = local_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::Usage {
                    message: format!("从 {} 取不出文件名，请显式给远端路径", local),
                })?;

            // 第二个参数是「放到哪里」而不是「完整的 key」：
            //   `upload a.txt me:/_zex_test/`  → …/_zex_test/a.txt
            //   `upload a.txt me:/b.txt`       → …/b.txt（显式改名）
            // 少了这一步，`me:/_zex_test/` 会被当成完整 key，文件内容就写进
            // 目录占位对象里 —— 表现为「上传成功但 ls 看不到」。
            let key = match args.arg(1) {
                Some(remote) => {
                    let resolved = resolve_file(&cfg, remote)?;
                    if remote.ends_with('/') || resolved.is_empty() {
                        format!("{}{}", resolved, file_name)
                    } else {
                        resolved
                    }
                }
                None => resolve_file(&cfg, file_name)?,
            };

            let bytes = client.put_file(&local_path, &key).await?;
            reporter.success(
                &format!("已上传 {} → {} ({})", local, key, output::human_size(bytes)),
                serde_json::json!({ "key": key, "bytes": bytes }),
            );
        }

        "download" => {
            let remote = args.need_arg(0, "rustfs-cli download <远端路径> [本地路径]")?;
            let key = resolve_file(&cfg, remote)?;

            let base_name = key
                .rsplit('/')
                .next()
                .filter(|n| !n.is_empty())
                .unwrap_or("download.bin");

            // 目标是个目录（以 / 结尾或本来就是目录）就落成 「目录/原名」，
            // 否则当成完整文件名。和 cp 的直觉一致。
            let local = match args.arg(1) {
                Some(p) => {
                    let as_dir = p.ends_with('/') || std::path::Path::new(p).is_dir() || p == ".";
                    if as_dir {
                        PathBuf::from(p).join(base_name)
                    } else {
                        PathBuf::from(p)
                    }
                }
                None => PathBuf::from(base_name),
            };

            let bytes = client.get_to_file(&key, &local).await?;
            reporter.success(
                &format!(
                    "已下载 {} → {} ({})",
                    key,
                    local.display(),
                    output::human_size(bytes)
                ),
                serde_json::json!({
                    "key": key,
                    "path": local.display().to_string(),
                    "bytes": bytes
                }),
            );
        }

        "cat" => {
            let remote = args.need_arg(0, "rustfs-cli cat <远端路径>")?;
            let key = resolve_file(&cfg, remote)?;
            let max: u64 = args
                .option("max-bytes")
                .and_then(|v| v.parse().ok())
                .unwrap_or(8 * 1024 * 1024);
            let data = client.get_bytes(&key, max).await?;

            use std::io::Write;
            std::io::stdout().write_all(&data).map_err(|e| Error::Io {
                path: "<stdout>".into(),
                source: e,
            })?;
            // 文件末尾没换行时补一个，免得和下一个 shell 提示符黏在一起
            if !data.is_empty() && !data.ends_with(b"\n") {
                println!();
            }
        }

        "rm" => {
            if args.positional.is_empty() {
                return Err(Error::Usage {
                    message: "用法：rustfs-cli rm [-r] <路径...>".into(),
                });
            }

            let recursive = args.flag("recursive") || args.flag("r");
            let mut removed = Vec::new();
            let mut objects = 0usize;

            for p in &args.positional {
                let key = resolve_file(&cfg, p)?;

                // 先判断是不是目录：有 `key/` 这个占位对象，或者
                // `key/` 下还有对象，都算目录。
                let dir = if key.ends_with('/') {
                    key.clone()
                } else {
                    format!("{}/", key)
                };
                let is_dir = client.head(&dir).await?.is_some()
                    || !client.list(&dir, 1).await?.entries.is_empty();

                if is_dir {
                    if !recursive {
                        // 不加 -r 就拒绝，而不是静默只删掉那个占位对象 ——
                        // 「rm 目录后 ls 还在」比报错难查得多。
                        return Err(Error::Usage {
                            message: format!(
                                "{} 是目录，删除目录需要加 -r\n  例：rustfs-cli rm -r {}",
                                key, key
                            ),
                        });
                    }
                    objects += transfer::delete_recursive(&client, &dir, pages).await?;
                } else {
                    client.delete(&key).await?;
                    objects += 1;
                }
                removed.push(key);
            }

            reporter.success(
                &format!("已删除 {} 个对象", objects),
                serde_json::json!({ "removed": removed, "objects": objects }),
            );
        }

        "cp" => {
            let src_arg = args.need_arg(0, "rustfs-cli cp [-r] <源> <目标>")?;
            let dst_arg = args.need_arg(1, "rustfs-cli cp [-r] <源> <目标>")?;
            let src = resolve_file(&cfg, src_arg)?;
            let dst = resolve_file(&cfg, dst_arg)?;
            let recursive = args.flag("recursive") || args.flag("r");

            let outcome = transfer::run_copy(&client, &src, &dst, recursive, pages).await?;

            let msg = format!(
                "已复制 {} 个对象（{}）",
                outcome.copied,
                output::human_size(outcome.bytes)
            );
            reporter.success(
                &msg,
                serde_json::json!({
                    "source": src,
                    "target": dst,
                    "copied": outcome.copied,
                    "bytes": outcome.bytes,
                }),
            );
        }

        "mv" => {
            let src_arg = args.need_arg(0, "rustfs-cli mv [-r] <源> <目标>")?;
            let dst_arg = args.need_arg(1, "rustfs-cli mv [-r] <源> <目标>")?;
            let src = resolve_file(&cfg, src_arg)?;
            let dst = resolve_file(&cfg, dst_arg)?;
            let recursive = args.flag("recursive") || args.flag("r");

            let outcome = transfer::run_move(&client, &src, &dst, recursive, pages).await?;

            let msg = format!(
                "已移动 {} 个对象（{}）",
                outcome.copied,
                output::human_size(outcome.bytes)
            );
            reporter.success(
                &msg,
                serde_json::json!({
                    "source": src,
                    "target": dst,
                    "moved": outcome.copied,
                    "bytes": outcome.bytes,
                }),
            );
        }

        "mkdir" => {
            let p = args.need_arg(0, "rustfs-cli mkdir <路径>")?;
            let key = resolve_file(&cfg, p)?;
            client.make_dir(&key).await?;
            reporter.success(
                &format!("已建目录 {}", key),
                serde_json::json!({ "key": key }),
            );
        }

        "share" => {
            let p = args.need_arg(0, "rustfs-cli share <路径> [--expires 秒]")?;
            let key = resolve_file(&cfg, p)?;
            let expires: u64 = args
                .option("expires")
                .and_then(|v| v.parse().ok())
                .unwrap_or(3600);
            let url = client.presign(&key, expires);

            if reporter.is_json() {
                reporter.success(
                    "已生成下载链接",
                    serde_json::json!({ "url": url, "key": key, "expires_in": expires }),
                );
            } else {
                println!("{}", url);
                println!("\n{} 秒内有效", expires);
            }
        }

        "stat" => {
            let p = args.need_arg(0, "rustfs-cli stat <路径>")?;
            let key = resolve_file(&cfg, p)?;
            match client.head(&key).await? {
                Some(size) => reporter.success(
                    &format!("{}  {} ({})", key, output::human_size(size), size),
                    serde_json::json!({ "key": key, "bytes": size, "exists": true }),
                ),
                None => reporter.success(
                    &format!("{} 不存在", key),
                    serde_json::json!({ "key": key, "exists": false }),
                ),
            }
        }

        other => {
            return Err(Error::Usage {
                message: format!("未知命令 `{}`。运行 rustfs-cli help 看可用命令", other),
            });
        }
    }

    Ok(std::process::ExitCode::SUCCESS)
}

/// 把用户给的路径解析成列举用的目录前缀（一定以 `/` 结尾）。
fn resolve_dir(cfg: &Config, path: &str) -> Result<String> {
    let resolved = resolve_file(cfg, path)?;
    if resolved.is_empty() || resolved.ends_with('/') {
        Ok(resolved)
    } else {
        Ok(format!("{}/", resolved))
    }
}

/// 把别名路径展开成完整 key。
///
/// - 空 / `/` → 桶根
/// - `~/x` → 个人目录下的 x
/// - `@shared/x` → 共享目录下的 x
/// - 其他 → 原样（去掉开头的 `/`）
///
/// 展开后校验不会跑出个人目录：智能体不该能用 `~/../别人/` 越过策略，
/// 虽然服务端也会拦，但在本地拦下来能给出更清楚的错误。
fn resolve_file(cfg: &Config, path: &str) -> Result<String> {
    let path = path.trim();

    // 别名刻意不用 `~/`：那个前缀在 bash / zsh 里会被展开成 $HOME，
    // 程序永远看不到波浪号本身。第一次实现就踩了这个坑 ——
    // `rustfs-cli ls ~` 实际收到的是 `/home/adam`。
    let (base, rest) = if let Some(rest) = path.strip_prefix("me:/") {
        (Some(cfg.home.as_str()), rest)
    } else if path == "me:" || path == "me" {
        (Some(cfg.home.as_str()), "")
    } else if let Some(rest) = path.strip_prefix("shared:/") {
        (Some(cfg.shared.as_str()), rest)
    } else if path == "shared:" || path == "shared" {
        (Some(cfg.shared.as_str()), "")
    } else {
        (None, path.trim_start_matches('/'))
    };

    let joined = match base {
        Some(b) => {
            let b = if b.ends_with('/') {
                b.to_string()
            } else {
                format!("{}/", b)
            };
            format!("{}{}", b, rest)
        }
        None => rest.to_string(),
    };

    // 归一化 `..` 与重复斜杠，并确认没越界
    let normalized = normalize_key(&joined)?;

    // 别名的语义是「相对个人/共享目录」，所以越界检查只对它们生效
    if let Some(b) = base {
        let bnorm = normalize_key(&format!("{}/", b.trim_end_matches('/')))?;
        if !normalized.starts_with(&bnorm) {
            return Err(Error::Usage {
                message: format!("路径 `{}` 解析后跑出了 {}，不允许", path, b),
            });
        }
    }

    Ok(normalized)
}

/// 消掉 `.` `..` 和连续斜杠，保留结尾斜杠。
fn normalize_key(key: &str) -> Result<String> {
    let trailing_slash = key.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();

    for seg in key.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(Error::Usage {
                        message: format!("路径 `{}` 里的 .. 越过了桶根", key),
                    });
                }
            }
            s => parts.push(s),
        }
    }

    let mut out = parts.join("/");
    if trailing_slash && !out.is_empty() {
        out.push('/');
    }
    Ok(out)
}

#[cfg(test)]
// 测试里 unwrap 失败就是断言失败，位置由 backtrace 指出来；
// 换成 ? 或 match 只会让每个断言多三行，读起来更糟。
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            endpoint: "http://x:9000".into(),
            region: "us-east-1".into(),
            access_key: "a".into(),
            secret_key: "s".into(),
            bucket: "b".into(),
            home: "研发部/杨文涛/".into(),
            shared: "研发部/共享/".into(),
        }
    }

    #[test]
    fn home_alias_expands() {
        assert_eq!(
            resolve_file(&cfg(), "me:/a.txt").unwrap(),
            "研发部/杨文涛/a.txt"
        );
        assert_eq!(resolve_file(&cfg(), "me:").unwrap(), "研发部/杨文涛/");
        assert_eq!(resolve_file(&cfg(), "me").unwrap(), "研发部/杨文涛/");
    }

    #[test]
    fn shared_alias_expands() {
        assert_eq!(
            resolve_file(&cfg(), "shared:/模板/a.docx").unwrap(),
            "研发部/共享/模板/a.docx"
        );
    }

    #[test]
    fn absolute_path_kept() {
        assert_eq!(
            resolve_file(&cfg(), "/研发部/杨文涛/a").unwrap(),
            "研发部/杨文涛/a"
        );
    }

    #[test]
    fn escaping_home_is_rejected() {
        let err = resolve_file(&cfg(), "me:/../刘云/secret.txt");
        assert!(err.is_err(), "应当拒绝越界路径");
    }

    #[test]
    fn dir_resolution_appends_slash() {
        assert_eq!(resolve_dir(&cfg(), "me:").unwrap(), "研发部/杨文涛/");
        assert_eq!(resolve_dir(&cfg(), "").unwrap(), "");
    }

    #[test]
    fn normalize_collapses_noise() {
        assert_eq!(normalize_key("a//b/./c").unwrap(), "a/b/c");
        assert_eq!(normalize_key("a/b/../c").unwrap(), "a/c");
        assert_eq!(normalize_key("a/b/").unwrap(), "a/b/");
    }
}
