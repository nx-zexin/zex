//! 二进制附件（图片为主）的落盘仓库。
//!
//! 早先图片是 base64 内联进消息 JSON 的：一条 14 MB 的截图就那样躺在
//! `messages.payload` 里 —— 数据库被撑到 128 MB，读回内存后还要留两份
//! 副本（原 base64 一份、解码出的字节一份）。
//!
//! 这里按**内容寻址**存成独立文件：文件名是内容的 sha256，消息里只留
//! `blob:<hex>` 一行引用。同样的图重复贴只占一份，数据库里只剩文本。

use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use zex_core::Result;

/// 引用前缀。
///
/// 历史数据里 `blob_id` 存的是 base64 本身（动辄上兆），新数据存
/// `blob:<hex>`。靠这个前缀就能分开两种语义，不必迁移旧记录 ——
/// base64 字符集里没有冒号，不会误判。
const REF: &str = "blob:";

/// 内容寻址的附件仓库。
#[derive(Clone, Debug)]
pub struct BlobStore {
    dir: PathBuf,
}

impl BlobStore {
    /// 在 `dir` 下开一个仓库（目录按需创建）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 仓库根目录。
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// `id` 是不是一条引用（而不是内联的 base64）。
    pub fn is_ref(id: &str) -> bool {
        id.starts_with(REF)
    }

    /// 存一份字节，返回引用串。
    ///
    /// 同一份内容重复存不会占第二份 —— 文件名就是内容的摘要。
    pub fn put(&self, bytes: &[u8]) -> Result<String> {
        let hex = digest(bytes);
        let path = self.path_of(&hex);
        if path.exists() {
            return Ok(format!("{REF}{hex}"));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // 先写临时文件再 rename：中途崩了也不会在库里留半张图。
        // 临时名带进程号，两个进程同时存同一张图不会互相踩。
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &path)?;
        Ok(format!("{REF}{hex}"))
    }

    /// 按引用取回字节。
    ///
    /// 不是引用（旧的内联 base64）或文件已不在，都返回 `None` ——
    /// 调用方据此回退到"把 blob_id 当 base64 用"的老路径。
    pub fn get(&self, id: &str) -> Result<Option<Vec<u8>>> {
        let Some(hex) = id.strip_prefix(REF) else {
            return Ok(None);
        };
        let path = self.path_of(hex);
        if !path.exists() {
            return Ok(None);
        }
        Ok(Some(std::fs::read(path)?))
    }

    /// 按引用取回字节的 base64。
    ///
    /// 发给模型时必须展开成 base64（接口要的就是这个），但只在构造请求
    /// 那一瞬间用，发出去就丢 —— 不留在内存里。
    pub fn get_base64(&self, id: &str) -> Result<Option<String>> {
        Ok(self.get(id)?.map(|b| base64_encode(&b)))
    }

    /// 文件路径：按摘要前两位分桶，避免一个目录堆上万文件。
    fn path_of(&self, hex: &str) -> PathBuf {
        let bucket = &hex[..2.min(hex.len())];
        self.dir.join(bucket).join(hex)
    }
}

/// 内容的 sha256（小写 hex）。
fn digest(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 标准 base64 解码，遇非法字符返回 `None`。
///
/// 只在迁移旧数据时用到：那些消息把图片直接存成了 base64。
pub fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => u32::from(ch - b'A'),
            b'a'..=b'z' => u32::from(ch - b'a') + 26,
            b'0'..=b'9' => u32::from(ch - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            // 换行、空白是 MIME 换行留下的，跳过
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// 标准 base64 编码（带 `=` 补齐）。
fn base64_encode(bytes: &[u8]) -> String {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            T[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            T[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, BlobStore) {
        let dir = tempfile::tempdir().expect("临时目录");
        let store = BlobStore::new(dir.path().join("blobs"));
        (dir, store)
    }

    /// 存进去能原样取回来。
    #[test]
    fn round_trips_bytes() {
        let (_d, s) = store();
        let data = vec![0x89, b'P', b'N', b'G', 0, 1, 2, 255];
        let id = s.put(&data).expect("存");
        assert!(BlobStore::is_ref(&id), "应带回 blob: 前缀");
        assert_eq!(s.get(&id).expect("取").as_deref(), Some(&data[..]));
    }

    /// 同样的内容存两次，只落一份文件。
    #[test]
    fn deduplicates_by_content() {
        let (_d, s) = store();
        let data = b"same picture";
        let a = s.put(data).expect("第一次");
        let b = s.put(data).expect("第二次");
        assert_eq!(a, b, "内容相同就该是同一个引用");
        let files = walk(s.dir()).len();
        assert_eq!(files, 1, "只该有一个文件，实际 {files}");
    }

    /// 内容不同 → 引用不同。
    #[test]
    fn different_content_different_ref() {
        let (_d, s) = store();
        let a = s.put(b"one").expect("a");
        let b = s.put(b"two").expect("b");
        assert_ne!(a, b);
    }

    /// 旧数据是裸 base64，不能被当成引用。
    #[test]
    fn legacy_base64_is_not_a_ref() {
        assert!(!BlobStore::is_ref("iVBORw0KGgoAAAANSUhEUg=="));
        assert!(!BlobStore::is_ref(""));
        assert!(BlobStore::is_ref("blob:abc"));
    }

    /// 引用指向的文件不在（被手工删了）→ None，而不是报错。
    #[test]
    fn missing_file_returns_none() {
        let (_d, s) = store();
        assert_eq!(s.get("blob:deadbeef").expect("不该报错"), None);
        assert_eq!(s.get("裸base64").expect("不该报错"), None);
    }

    /// 取 base64 用于发给模型。
    #[test]
    fn get_base64_encodes() {
        let (_d, s) = store();
        let id = s.put(b"abc").expect("存");
        // "abc" 的标准 base64
        assert_eq!(s.get_base64(&id).expect("取").as_deref(), Some("YWJj"));
    }

    /// 编解码往返：迁移旧数据靠它。
    #[test]
    fn base64_round_trip() {
        for data in [
            &b"abc"[..],
            &b"abcd"[..],
            &[0u8, 255, 128, 7][..],
            &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'][..],
        ] {
            let enc = base64_encode(data);
            assert_eq!(
                base64_decode(&enc).as_deref(),
                Some(data),
                "往返失败: {enc}"
            );
        }
    }

    /// 非法输入返回 None，而不是瞎猜。
    #[test]
    fn base64_rejects_garbage() {
        assert!(base64_decode("!!!!").is_none());
        assert!(base64_decode("").is_none());
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(dir) else {
            return out;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else if p.extension().is_none() || p.extension().is_some_and(|x| x != "tmp") {
                out.push(p);
            }
        }
        out
    }
}
