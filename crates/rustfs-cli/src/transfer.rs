//! `cp` / `mv` 的实现。
//!
//! S3 没有原生重命名，也没有原生递归拷贝。这两个命令都是在这层
//! 组合出来的：
//!
//! - 单文件复制 = 服务端 CopyObject（数据不过本机）
//! - 目录复制 = 列举出所有子对象，逐个 CopyObject
//! - 重命名   = CopyObject + DeleteObject
//!
//! 所以 `mv` **不是原子的**：拷贝成功、删除失败时会留下两份。这里不在
//! 失败时回滚已拷贝的目标 —— 那会让「删除失败」变成「源和目标都没了」，
//! 比留两份更糟。调用方会收到明确的错误和「源仍在」的说明。

use crate::error::{Error, Result};
use crate::s3::S3;

/// 一次操作的结果。
#[derive(Debug, Default)]
pub struct CopyOutcome {
    /// 成功复制的对象数
    pub copied: usize,
    /// 总字节数
    pub bytes: u64,
    /// 原本要复制但失败的对象（只在目录操作里可能出现）
    pub failed: Vec<(String, String)>,
}

/// 目标路径该被当成「目录」还是「新文件名」。
///
/// 判断顺序：
/// 1. 用户写了结尾 `/` → 一定是目录
/// 2. 服务端已有同名目录（存在 `dst/` 这个占位对象，或有 `dst/` 前缀的对象）
///    → 是目录
/// 3. 否则当成新文件名
pub async fn target_is_dir(client: &S3, dst: &str) -> Result<bool> {
    if dst.is_empty() || dst.ends_with('/') {
        return Ok(true);
    }

    // 探一下 dst/ 下面有没有东西。一次 list 就够，比 HEAD 准 ——
    // 有些客户端建目录不写占位对象，只有子对象。
    let listing = client.list(&format!("{}/", dst), 1).await?;
    Ok(!listing.entries.is_empty())
}

/// 把 src 的名字取出来，用于 `dst` 是目录时拼接。
fn base_name(key: &str) -> &str {
    key.trim_end_matches('/').rsplit('/').next().unwrap_or(key)
}

/// 解析最终目标 key。
///
/// - `dst` 是目录 → `dst/源名`
/// - 否则 → `dst` 本身
pub async fn resolve_target(client: &S3, src: &str, dst: &str) -> Result<String> {
    if target_is_dir(client, dst).await? {
        let dir = if dst.is_empty() {
            String::new()
        } else if dst.ends_with('/') {
            dst.to_string()
        } else {
            format!("{}/", dst)
        };
        Ok(format!("{}{}", dir, base_name(src)))
    } else {
        Ok(dst.to_string())
    }
}

/// 复制单个对象。
pub async fn copy_one(client: &S3, src: &str, dst: &str) -> Result<u64> {
    let size = match client.head(src).await? {
        Some(s) => s,
        None => {
            return Err(Error::Usage {
                message: format!("源对象不存在：{}", src),
            });
        }
    };

    // 拷到自己身上没有意义，而且服务端会直接报错。
    // 提前拦下来，给一句人话。
    if src == dst {
        return Err(Error::Usage {
            message: format!("源和目标是同一个对象：{}", src),
        });
    }

    client.copy_object(src, dst).await?;
    Ok(size)
}

/// 递归复制以 `src_prefix` 开头的全部对象到 `dst_prefix` 下。
///
/// 返回每个失败项而不是一遇错就中断：一个目录里有个别文件没权限时，
/// 尽量把能拷的都拷过去，最后一起报告。
pub async fn copy_tree(
    client: &S3,
    src_prefix: &str,
    dst_prefix: &str,
    pages: usize,
) -> Result<CopyOutcome> {
    let src_dir = if src_prefix.ends_with('/') {
        src_prefix.to_string()
    } else {
        format!("{}/", src_prefix)
    };
    let dst_dir = if dst_prefix.ends_with('/') {
        dst_prefix.to_string()
    } else {
        format!("{}/", dst_prefix)
    };

    let listing = client.list_recursive(&src_dir, pages).await?;

    // 空目录也要在目标建出来，否则拷完看不见这个目录
    if listing.entries.is_empty() {
        client.make_dir(&dst_dir).await?;
        return Ok(CopyOutcome::default());
    }

    let mut outcome = CopyOutcome::default();
    for entry in &listing.entries {
        if entry.key.ends_with('/') {
            // 目录占位对象：在目标建一个对应的空目录，保持结构
            let rel = entry.key.strip_prefix(&src_dir).unwrap_or(&entry.key);
            let target = format!("{}{}", dst_dir, rel);
            let _ = client.make_dir(&target).await;
            continue;
        }

        let rel = entry.key.strip_prefix(&src_dir).unwrap_or(&entry.key);
        let target = format!("{}{}", dst_dir, rel);

        match client.copy_object(&entry.key, &target).await {
            Ok(()) => {
                outcome.copied += 1;
                outcome.bytes += entry.size;
            }
            Err(e) => outcome.failed.push((entry.key.clone(), e.to_string())),
        }
    }

    Ok(outcome)
}

/// 删除一个 key，如果它是目录则连前缀下的所有对象一起删。
pub async fn delete_recursive(client: &S3, key: &str, pages: usize) -> Result<usize> {
    let dir = if key.ends_with('/') {
        key.to_string()
    } else {
        format!("{}/", key)
    };

    let listing = client.list_recursive(&dir, pages).await?;
    let mut deleted = 0;

    for entry in &listing.entries {
        client.delete(&entry.key).await?;
        deleted += 1;
    }

    // 目录占位对象本身
    if client.head(&dir).await?.is_some() {
        client.delete(&dir).await?;
        deleted += 1;
    }

    Ok(deleted)
}

/// `cp` 的完整流程（含目录递归）。
pub async fn run_copy(
    client: &S3,
    src: &str,
    dst: &str,
    recursive: bool,
    pages: usize,
) -> Result<CopyOutcome> {
    run_copy_named(client, src, dst, recursive, pages, "cp", "复制").await
}

/// `run_copy` 的带文案版本。
///
/// `cmd` / `verb` 只影响报错文案：`mv` 撞上目录时要说「移动需要 -r」，
/// 而不是让用户以为自己敲错了命令。这是我第一次实现时留下的毛病 ——
/// `mv` 报「复制目录需要加 -r」，读起来像工具搞错了命令。
pub async fn run_copy_named(
    client: &S3,
    src: &str,
    dst: &str,
    recursive: bool,
    pages: usize,
    cmd: &str,
    verb: &str,
) -> Result<CopyOutcome> {
    let is_dir = src.ends_with('/') || target_is_dir(client, src).await?;

    if is_dir {
        if !recursive {
            return Err(Error::Usage {
                message: format!(
                    "{} 是目录，{}目录需要加 -r\n  例：rustfs-cli {} -r {} {}",
                    src, verb, cmd, src, dst
                ),
            });
        }

        // 目录到目录：dst 本身就是目标目录，不再拼源名
        let dst_prefix = if dst.ends_with('/') {
            dst.to_string()
        } else {
            format!("{}/", dst)
        };
        return copy_tree(client, src, &dst_prefix, pages).await;
    }

    let target = resolve_target(client, src, dst).await?;
    let bytes = copy_one(client, src, &target).await?;
    Ok(CopyOutcome {
        copied: 1,
        bytes,
        failed: Vec::new(),
    })
}

/// `mv` 的完整流程：先复制，全部成功后再删源。
///
/// 关键在「全部成功后再删」：目录里有文件拷失败时，绝不能把整个源删掉。
pub async fn run_move(
    client: &S3,
    src: &str,
    dst: &str,
    recursive: bool,
    pages: usize,
) -> Result<CopyOutcome> {
    let outcome = run_copy_named(client, src, dst, recursive, pages, "mv", "移动").await?;

    // 有一项没拷过去就停下，不动源。宁可留两份，也不能丢数据。
    if !outcome.failed.is_empty() {
        let partial = outcome.copied > 0;
        let state = if partial {
            format!(
                "{} 个已拷过去、{} 个失败，**源全部未删除** —— 目标侧有部分副本，\
                 需要你自己决定是否清理。",
                outcome.copied,
                outcome.failed.len()
            )
        } else {
            "一个都没拷过去，**源完全没动**。".to_string()
        };

        return Err(Error::Server {
            status: 0,
            code: "PartialCopyFailed".into(),
            message: format!(
                "移动未完成：{}\n失败项：\n{}",
                state,
                outcome
                    .failed
                    .iter()
                    .map(|(k, e)| format!("  {}  —  {}", k, e))
                    .collect::<Vec<_>>()
                    .join("\n")
            ),
        });
    }

    // 复制全部成功，删源
    let is_dir = src.ends_with('/') || target_is_dir(client, src).await?;
    if is_dir {
        let dir = if src.ends_with('/') {
            src.to_string()
        } else {
            format!("{}/", src)
        };
        delete_recursive(client, &dir, pages).await?;
    } else {
        client.delete(src).await?;
    }

    Ok(outcome)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn base_name_takes_last_segment() {
        assert_eq!(base_name("a/b/c.txt"), "c.txt");
        assert_eq!(base_name("a/b/dir/"), "dir");
        assert_eq!(base_name("single.txt"), "single.txt");
    }
}
