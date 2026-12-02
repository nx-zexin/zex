//! S3 协议客户端。
//!
//! 只覆盖文件管理需要的操作。刻意不走 aws-sdk-s3：那个 SDK 为了覆盖全部
//! 服务和全部边缘情况，会把编译时间推到几分钟、依赖树推到两百多个 crate，
//! 而我们只需要 list / get / put / delete / head 五个动词。

use chrono::Utc;
use reqwest::{Client, Method, StatusCode};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::sigv4::{self, SignRequest, Signer};

/// 一个目录项或文件项。
#[derive(Debug, Clone)]
pub struct Entry {
    /// 完整 key（带前缀）
    pub key: String,
    /// 字节数。目录项为 0。
    pub size: u64,
    /// 最后修改时间（RFC3339）。目录项可能为空。
    pub modified: String,
    /// 是否目录（以 `/` 结尾的公共前缀或占位对象）
    pub is_dir: bool,
}

/// 一次列举的结果。
#[derive(Debug, Default)]
pub struct Listing {
    /// 子目录与文件
    pub entries: Vec<Entry>,
    /// 是否还有下一页
    pub truncated: bool,
    /// 下一页的续传令牌
    pub next_token: Option<String>,
}

/// RustFS / S3 客户端。
pub struct S3 {
    http: Client,
    signer: Signer,
    endpoint: String,
    host: String,
    bucket: String,
}

impl S3 {
    /// 按配置构造客户端。
    pub fn new(cfg: &Config) -> Result<Self> {
        let http = Client::builder()
            // 大文件上传可能很久；超时交给调用方按场景设，这里只防「永远挂着」
            .timeout(std::time::Duration::from_secs(3600))
            .build()?;
        Ok(Self {
            http,
            signer: Signer {
                access_key: cfg.access_key.clone(),
                secret_key: cfg.secret_key.clone(),
                region: cfg.region.clone(),
            },
            endpoint: cfg.endpoint.clone(),
            host: cfg.host_header(),
            bucket: cfg.bucket.clone(),
        })
    }

    /// 列出某个前缀下的直接子项（不递归）。
    ///
    /// `prefix` 为空表示桶根。分页最多翻 `max_pages` 页，防止某人在一个
    /// 大目录里把内存和耐心一起耗光。
    pub async fn list(&self, prefix: &str, max_pages: usize) -> Result<Listing> {
        let mut out = Listing::default();
        let mut token: Option<String> = None;

        for _ in 0..max_pages {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("delimiter".to_string(), "/".to_string()),
                ("max-keys".to_string(), "1000".to_string()),
            ];
            if !prefix.is_empty() {
                query.push(("prefix".to_string(), prefix.to_string()));
            }
            if let Some(t) = &token {
                query.push(("continuation-token".to_string(), t.clone()));
            }

            let body = self.get_xml(&query).await?;
            let page = parse_listing(&body, prefix)?;
            out.entries.extend(page.entries);
            out.truncated = page.truncated;
            out.next_token = page.next_token.clone();

            match (page.truncated, page.next_token) {
                (true, Some(t)) => token = Some(t),
                _ => break,
            }
        }

        Ok(out)
    }

    /// 递归列出所有对象（给 `tree` 用）。
    pub async fn list_recursive(&self, prefix: &str, max_pages: usize) -> Result<Listing> {
        let mut out = Listing::default();
        let mut token: Option<String> = None;

        for _ in 0..max_pages {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("max-keys".to_string(), "1000".to_string()),
            ];
            if !prefix.is_empty() {
                query.push(("prefix".to_string(), prefix.to_string()));
            }
            if let Some(t) = &token {
                query.push(("continuation-token".to_string(), t.clone()));
            }

            let body = self.get_xml(&query).await?;
            let page = parse_listing(&body, prefix)?;
            out.entries.extend(page.entries);
            out.truncated = page.truncated;
            out.next_token = page.next_token.clone();

            match (page.truncated, page.next_token) {
                (true, Some(t)) => token = Some(t),
                _ => break,
            }
        }

        Ok(out)
    }

    /// 判断 key 是否存在，存在则返回大小。
    pub async fn head(&self, key: &str) -> Result<Option<u64>> {
        let resp = self
            .send(Method::HEAD, key, "", sigv4::empty_payload_hash())
            .await?;
        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(Some(
            resp.headers()
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        ))
    }

    /// 把本地文件上传到 key。
    ///
    /// 用流式 body，文件多大都不进内存。
    ///
    /// 必须显式带 `content-length`：`wrap_stream` 出来的 body 是未知长度的，
    /// reqwest 会退化成 `Transfer-Encoding: chunked`，而 RustFS（和多数
    /// S3 兼容实现）对 PUT 直接返回 `411 MissingContentLength` ——
    /// 它不做分片解码。第一次实现漏了这个头，上传全挂。
    pub async fn put_file(&self, local: &std::path::Path, key: &str) -> Result<u64> {
        let file = tokio::fs::File::open(local).await.map_err(|e| Error::Io {
            path: local.display().to_string(),
            source: e,
        })?;
        let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
        let body = reqwest::Body::wrap_stream(tokio_util_read_stream(file, len));

        let resp = self
            .request(
                Method::PUT,
                key,
                "",
                "UNSIGNED-PAYLOAD",
                Some(body),
                Some(len),
            )
            .await?;

        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(len)
    }

    /// 上传内存里的字节（小文件、或调用方已经读进内存的场景）。
    pub async fn put_bytes(&self, data: Vec<u8>, key: &str) -> Result<u64> {
        let len = data.len() as u64;
        let hash = sigv4::sha256_hex(&data);
        let resp = self
            .request(
                Method::PUT,
                key,
                "",
                &hash,
                Some(reqwest::Body::from(data)),
                Some(len),
            )
            .await?;
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(len)
    }

    /// 下载到本地文件。返回字节数。
    pub async fn get_to_file(&self, key: &str, local: &std::path::Path) -> Result<u64> {
        let resp = self
            .send(Method::GET, key, "", sigv4::empty_payload_hash())
            .await?;
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }

        // 先写临时文件再改名：中途失败不会留下半截文件冒充完整下载。
        if let Some(parent) = local.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await.ok();
            }
        }
        let tmp = local.with_extension(format!(
            "{}.part",
            local.extension().and_then(|e| e.to_str()).unwrap_or("")
        ));

        let mut file = tokio::fs::File::create(&tmp).await.map_err(|e| Error::Io {
            path: tmp.display().to_string(),
            source: e,
        })?;
        let mut stream = resp.bytes_stream();
        let mut total = 0u64;
        use futures::StreamExt;
        use tokio::io::AsyncWriteExt;

        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            total += chunk.len() as u64;
            file.write_all(&chunk).await.map_err(|e| Error::Io {
                path: tmp.display().to_string(),
                source: e,
            })?;
        }
        file.flush().await.ok();
        drop(file);

        tokio::fs::rename(&tmp, local)
            .await
            .map_err(|e| Error::Io {
                path: local.display().to_string(),
                source: e,
            })?;
        Ok(total)
    }

    /// 把对象读进内存。调用方自己保证对象不会太大 —— 超过 `max` 直接拒绝，
    /// 免得一个误操作把几百 MB 的日志读进进程。
    pub async fn get_bytes(&self, key: &str, max: u64) -> Result<Vec<u8>> {
        if let Some(size) = self.head(key).await?
            && size > max
        {
            return Err(Error::Usage {
                message: format!(
                    "对象 {} 有 {:.1} MiB，超过 --max-bytes 允许的 {:.1} MiB。\
                     要整份取回请用 download。",
                    key,
                    size as f64 / 1048576.0,
                    max as f64 / 1048576.0
                ),
            });
        }

        let resp = self
            .send(Method::GET, key, "", sigv4::empty_payload_hash())
            .await?;
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(resp.bytes().await?.to_vec())
    }

    /// 删除单个对象。
    pub async fn delete(&self, key: &str) -> Result<()> {
        let resp = self
            .send(Method::DELETE, key, "", sigv4::empty_payload_hash())
            .await?;
        // S3 的 DELETE 是幂等的：删不存在的对象也返回 204。
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(())
    }

    /// 服务端拷贝单个对象。
    ///
    /// 走 `x-amz-copy-source` 而不是「下载再上传」：数据不经过本机，
    /// 大文件也是秒级，而且不占本地带宽和磁盘。
    ///
    /// 注意这个头分两步编码：先是 `/{bucket}/{key}` 整体做一次 URL 编码
    /// （空格要变 `%20`，中文要变 `%E7...`），那一串再作为头的值发出去。
    /// 少编一次、或者编了两次，都会得到 `SignatureDoesNotMatch`
    /// 或者 `NoSuchKey` —— 而且报错信息完全看不出是编码问题。
    pub async fn copy_object(&self, from_key: &str, to_key: &str) -> Result<()> {
        let source = format!("/{}/{}", self.bucket, from_key.trim_start_matches('/'));
        let encoded = sigv4::uri_encode(&source, false);

        let path = format!("/{}/{}", self.bucket, to_key.trim_start_matches('/'));
        let uri = sigv4::canonical_uri_for_key(&path);

        let resp = self
            .raw_request_with_headers(
                Method::PUT,
                &uri,
                "",
                sigv4::empty_payload_hash(),
                None,
                // CopyObject 的请求体是空的，但服务端要看到 content-length: 0，
                // 否则和普通 PUT 一样会 411。
                Some(0),
                vec![("x-amz-copy-source".to_string(), encoded)],
            )
            .await?;

        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }

        // CopyObject 即使失败也可能返回 200，把错误写在响应体里。
        // 必须读一遍 body 才知道到底成没成。
        let body = resp.text().await.unwrap_or_default();
        if let Some(code) = extract_tag(&body, "Code") {
            let message = extract_tag(&body, "Message").unwrap_or_else(|| "拷贝失败".into());
            return Err(Error::Server {
                status: 200,
                code,
                message,
            });
        }

        Ok(())
    }

    /// 建目录：S3 没有真目录，建一个以 `/` 结尾的零字节对象。
    pub async fn make_dir(&self, key: &str) -> Result<()> {
        let dir = if key.ends_with('/') {
            key.to_string()
        } else {
            format!("{}/", key)
        };
        self.put_bytes(Vec::new(), &dir).await.map(|_| ())
    }

    /// 生成预签名下载 URL，交给浏览器或 curl 直接取，不用暴露密钥。
    pub fn presign(&self, key: &str, expires_secs: u64) -> String {
        let path = format!("/{}/{}", self.bucket, key.trim_start_matches('/'));
        let uri = sigv4::canonical_uri_for_key(&path);
        let query = sigv4::presign_query(
            &self.signer,
            "GET",
            &uri,
            &self.host,
            &[],
            expires_secs.clamp(60, 604_800),
        );
        format!("{}{}?{}", self.endpoint, uri, query)
    }

    // ─── 内部：签名与发送 ───

    /// 发一个 GET 类请求并取回正文文本。
    async fn get_xml(&self, query: &[(String, String)]) -> Result<String> {
        let mut sorted = query.to_vec();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        let canonical_query = sorted
            .iter()
            .map(|(k, v)| {
                format!(
                    "{}={}",
                    sigv4::uri_encode(k, true),
                    sigv4::uri_encode(v, true)
                )
            })
            .collect::<Vec<_>>()
            .join("&");

        let resp = self
            .raw_request(
                Method::GET,
                // 必须是 /{bucket}，不能是 "/" —— 后者是 ListBuckets，
                // 返回的是 ListAllMyBucketsResult，里面根本没有 Contents，
                // 表现为「列目录永远是空」。这个错很隐蔽：HTTP 200、XML 合法。
                &sigv4::canonical_uri_for_key(&self.bucket),
                &canonical_query,
                sigv4::empty_payload_hash(),
                None,
                None,
            )
            .await?;

        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        Ok(resp.text().await?)
    }

    async fn send(
        &self,
        method: Method,
        key: &str,
        extra_query: &str,
        payload_hash: &str,
    ) -> Result<reqwest::Response> {
        self.request(method, key, extra_query, payload_hash, None, None)
            .await
    }

    async fn request(
        &self,
        method: Method,
        key: &str,
        extra_query: &str,
        payload_hash: &str,
        body: Option<reqwest::Body>,
        content_length: Option<u64>,
    ) -> Result<reqwest::Response> {
        let path = format!("/{}/{}", self.bucket, key.trim_start_matches('/'));
        let uri = sigv4::canonical_uri_for_key(&path);
        self.raw_request(
            method,
            &uri,
            extra_query,
            payload_hash,
            body,
            content_length,
        )
        .await
    }

    async fn raw_request(
        &self,
        method: Method,
        canonical_uri: &str,
        canonical_query: &str,
        payload_hash: &str,
        body: Option<reqwest::Body>,
        content_length: Option<u64>,
    ) -> Result<reqwest::Response> {
        self.raw_request_with_headers(
            method,
            canonical_uri,
            canonical_query,
            payload_hash,
            body,
            content_length,
            Vec::new(),
        )
        .await
    }

    /// 同上，但允许带额外的签名头。
    ///
    /// `extra_headers` 里的名字必须已经小写 —— 它们会直接进 canonical request，
    /// 大小写不一致会让服务端重算出不同的签名。CopyObject 靠这个传
    /// `x-amz-copy-source`。
    #[allow(clippy::too_many_arguments)]
    async fn raw_request_with_headers(
        &self,
        method: Method,
        canonical_uri: &str,
        canonical_query: &str,
        payload_hash: &str,
        body: Option<reqwest::Body>,
        content_length: Option<u64>,
        extra_headers: Vec<(String, String)>,
    ) -> Result<reqwest::Response> {
        let amz_date = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();

        let mut headers = vec![
            ("host".to_string(), self.host.clone()),
            ("x-amz-content-sha256".to_string(), payload_hash.to_string()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        headers.extend(extra_headers.iter().cloned());

        let req = SignRequest {
            method: method.as_str(),
            canonical_uri,
            canonical_query,
            headers: headers.clone(),
            payload_hash,
        };
        let auth = sigv4::authorization(&self.signer, &req, &amz_date);

        let url = if canonical_query.is_empty() {
            format!("{}{}", self.endpoint, canonical_uri)
        } else {
            format!("{}{}?{}", self.endpoint, canonical_uri, canonical_query)
        };

        let mut builder = self
            .http
            .request(method, &url)
            .header("x-amz-date", &amz_date)
            .header("x-amz-content-sha256", payload_hash)
            .header("authorization", auth);

        for (k, v) in &extra_headers {
            builder = builder.header(k.as_str(), v.as_str());
        }

        if let Some(len) = content_length {
            builder = builder.header("content-length", len);
        }
        if let Some(b) = body {
            builder = builder.body(b);
        }

        Ok(builder.send().await?)
    }
}

/// 把错误响应解析成 S3 的 `code` / `message`，读不出来就退回状态码。
async fn server_error(resp: reqwest::Response) -> Error {
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    let code = extract_tag(&body, "Code").unwrap_or_else(|| "Unknown".into());
    let message = extract_tag(&body, "Message").unwrap_or_else(|| body.trim().to_string());

    let hint = match code.as_str() {
        "AccessDenied" => "（当前账号对该路径没有权限；你只能访问自己的个人目录和共享目录）",
        "NoSuchKey" => "（对象不存在）",
        "NoSuchBucket" => "（桶名不对，用 `rustfs-cli whoami` 看当前配置）",
        "SignatureDoesNotMatch" => "（密钥不对，或者服务端时钟与本机差太多）",
        _ => "",
    };

    Error::Server {
        status,
        code: format!("{}{}", code, hint),
        message,
    }
}

fn extract_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].to_string())
}

/// 解析 ListBucketResult。刻意手写而不是引 quick-xml：
/// 结构固定、只有四种元素，多一个依赖不值得。
fn parse_listing(xml: &str, prefix: &str) -> Result<Listing> {
    let mut out = Listing::default();

    for chunk in xml.split("<CommonPrefixes>").skip(1) {
        if let Some(prefix) = extract_tag(chunk, "Prefix") {
            out.entries.push(Entry {
                key: prefix,
                size: 0,
                modified: String::new(),
                is_dir: true,
            });
        }
    }

    for chunk in xml.split("<Contents>").skip(1) {
        let Some(key) = extract_tag(chunk, "Key") else {
            continue;
        };
        let size = extract_tag(chunk, "Size")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let modified = extract_tag(chunk, "LastModified").unwrap_or_default();
        // 目录占位对象（key 以 / 结尾且大小为 0）显示成目录更符合直觉
        let is_dir = key.ends_with('/');
        out.entries.push(Entry {
            key,
            size,
            modified,
            is_dir,
        });
    }

    out.truncated = extract_tag(xml, "IsTruncated")
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    out.next_token = extract_tag(xml, "NextContinuationToken");

    // 列 `a/b/` 时服务端会返回一个 key 恰好等于 `a/b/`、大小为 0 的对象 ——
    // 那是目录占位符本身，不是子项。不过滤的话它在这层显示成 `/`，
    // 看上去像个幽灵文件。
    out.entries.retain(|e| e.key != prefix);

    out.entries.sort_by(|a, b| {
        // 目录在前，然后按名字
        b.is_dir.cmp(&a.is_dir).then_with(|| a.key.cmp(&b.key))
    });

    Ok(out)
}

/// 把 tokio 的 File 包成 reqwest 能吃的字节流。
fn tokio_util_read_stream(
    file: tokio::fs::File,
    _len: u64,
) -> impl futures::Stream<Item = std::io::Result<bytes::Bytes>> {
    use tokio_util::io::ReaderStream;
    ReaderStream::new(file)
}
