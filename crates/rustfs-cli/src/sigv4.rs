//! AWS Signature V4 签名。
//!
//! 只实现 S3 用到的那部分：对单次请求算 `Authorization` 头，以及生成
//! 供浏览器直接下载的预签名 URL。不涉及临时凭据（STS）、不涉及
//! 分片上传的多段签名。
//!
//! 参考：<https://docs.aws.amazon.com/IAM/latest/UserGuide/create-signed-request.html>

use chrono::Utc;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

/// 签名所需的凭据与区域。
#[derive(Debug, Clone)]
pub struct Signer {
    /// Access key（本例中是手机号）
    pub access_key: String,
    /// Secret key
    pub secret_key: String,
    /// 签名区域。RustFS / MinIO 这类兼容实现通常用 `us-east-1`。
    pub region: String,
}

/// 一个待签名的请求。头名必须已被调用方小写化。
pub struct SignRequest<'a> {
    /// HTTP 方法，大写
    pub method: &'a str,
    /// 已编码的路径（每个 segment 单独 percent-encode，斜杠保留）
    pub canonical_uri: &'a str,
    /// 已编码且已排序的查询串，没有就是空
    pub canonical_query: &'a str,
    /// 参与签名的头：名字必须小写，值必须已 trim
    pub headers: Vec<(String, String)>,
    /// 请求体载荷的 SHA256 十六进制。空的 GET 是空串的哈希。
    pub payload_hash: &'a str,
}

/// 对一个请求算出 `Authorization` 头的值。
///
/// `amz_date` 形如 `20261202T021741Z`。
pub fn authorization(signer: &Signer, req: &SignRequest<'_>, amz_date: &str) -> String {
    let (scope, signed_headers, signature) = sign(signer, req, amz_date);

    format!(
        "AWS4-HMAC-SHA256 Credential={}/{}, SignedHeaders={}, Signature={}",
        signer.access_key, scope, signed_headers, signature
    )
}

/// 生成预签名 URL 的查询串（不含 `?`）。
///
/// 预签名把签名放进 query 而不是头里：浏览器/curl 直接 GET 就能下载，
/// 不需要知道密钥。有效期最长 7 天（S3 协议上限）。
pub fn presign_query(
    signer: &Signer,
    method: &str,
    canonical_uri: &str,
    host: &str,
    extra_query: &[(&str, &str)],
    expires_secs: u64,
) -> String {
    let now = Utc::now();
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date = &amz_date[..8];
    let scope = format!("{}/{}/s3/aws4_request", date, signer.region);

    let mut params: Vec<(String, String)> = extra_query
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    params.push(("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()));
    params.push((
        "X-Amz-Credential".into(),
        format!("{}/{}", signer.access_key, scope),
    ));
    params.push(("X-Amz-Date".into(), amz_date.clone()));
    params.push(("X-Amz-Expires".into(), expires_secs.to_string()));
    params.push(("X-Amz-SignedHeaders".into(), "host".into()));
    params.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical_query = params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, true), uri_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&");

    // 六段：method / uri / query / canonical headers / signed headers / payload hash。
    // 第 4 段是 `主机名:实际值`，第 5 段是参与签名的头名列表 `host`。
    // 这两段是最容易写混的地方 —— 都写成 "host" 会得到一个格式合法但
    // 永远对不上的签名（服务端回 SignatureDoesNotMatch）。
    let canonical_headers = format!("host:{}\n", host);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method, canonical_uri, canonical_query, canonical_headers, "host", "UNSIGNED-PAYLOAD"
    );
    let string_to_sign = string_to_sign(&amz_date, &scope, &canonical_request);
    let key = signing_key(&signer.secret_key, date, &signer.region);
    let signature = hex::encode(hmac(&key, string_to_sign.as_bytes()));

    format!("{}&X-Amz-Signature={}", canonical_query, signature)
}

/// 返回 `(scope, signed_headers, signature)`。
fn sign(signer: &Signer, req: &SignRequest<'_>, amz_date: &str) -> (String, String, String) {
    let date = &amz_date[..8];
    let scope = format!("{}/{}/s3/aws4_request", date, signer.region);

    // 头必须按名字排序，且 `name:value` 之间无空格、行间用 \n
    let mut headers = req.headers.clone();
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_headers = headers
        .iter()
        .map(|(k, v)| format!("{}:{}\n", k, v))
        .collect::<String>();
    let signed_headers = headers
        .iter()
        .map(|(k, _)| k.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        req.method,
        req.canonical_uri,
        req.canonical_query,
        canonical_headers,
        signed_headers,
        req.payload_hash
    );

    let sts = string_to_sign(amz_date, &scope, &canonical_request);
    let key = signing_key(&signer.secret_key, date, &signer.region);
    let signature = hex::encode(hmac(&key, sts.as_bytes()));

    (scope, signed_headers, signature)
}

fn string_to_sign(amz_date: &str, scope: &str, canonical_request: &str) -> String {
    format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    )
}

fn signing_key(secret: &str, date: &str, region: &str) -> Vec<u8> {
    let k_date = hmac(format!("AWS4{}", secret).as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, region.as_bytes());
    let k_service = hmac(&k_region, b"s3");
    hmac(&k_service, b"aws4_request")
}

fn hmac(key: &[u8], msg: &[u8]) -> Vec<u8> {
    // `Hmac::new_from_slice` 对任意长度的 key 都返回 Ok（HMAC 的定义就是
    // 先对 key 做块大小规约），所以这里的 Err 分支实际不可达。仍然显式
    // 处理而不是 expect：这个 crate 会被智能体在无人值守的场合调用，
    // 一个不可能的 panic 也是 panic。
    let Ok(mut mac) = HmacSha256::new_from_slice(key) else {
        debug_assert!(false, "HMAC 拒绝了这个 key 长度，不该发生");
        return Vec::new();
    };
    mac.update(msg);
    mac.finalize().into_bytes().to_vec()
}

/// 计算空载荷的 SHA256，GET/DELETE 用。
pub fn empty_payload_hash() -> &'static str {
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
}

/// 计算任意字节的 SHA256 十六进制。
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// AWS 的 URI 编码规则。
///
/// 和标准 percent-encode 的差别：`/` 在编码路径时要保留，空格编成 `%20`
/// 而不是 `+`，并且 `~` 不编码。编码结果必须大写十六进制，否则服务端
/// 重算出来的 canonical request 对不上，签名直接失败。
pub fn uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char);
            }
            b'/' if !encode_slash => out.push('/'),
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

/// 把对象 key 编成 canonical URI：逐段编码，保留 `/`。
pub fn canonical_uri_for_key(key: &str) -> String {
    let trimmed = key.trim_start_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", uri_encode(trimmed, false))
    }
}

#[cfg(test)]
// 测试里 unwrap 失败就是断言失败，位置由 backtrace 指出来；
// 换成 ? 或 match 只会让每个断言多三行，读起来更糟。
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// AWS 官方文档里的示例（GET Object，examplebucket/test.txt）。
    /// 这条能对上，说明 canonical request 的换行、排序、编码都对。
    #[test]
    fn matches_aws_documented_example() {
        let signer = Signer {
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            region: "us-east-1".into(),
        };
        let req = SignRequest {
            method: "GET",
            canonical_uri: "/test.txt",
            canonical_query: "",
            headers: vec![
                ("host".into(), "examplebucket.s3.amazonaws.com".into()),
                ("range".into(), "bytes=0-9".into()),
                ("x-amz-content-sha256".into(), empty_payload_hash().into()),
                ("x-amz-date".into(), "20130524T000000Z".into()),
            ],
            payload_hash: empty_payload_hash(),
        };
        let auth = authorization(&signer, &req, "20130524T000000Z");
        assert!(
            auth.ends_with("f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"),
            "签名对不上 AWS 官方示例：{}",
            auth
        );
    }

    #[test]
    fn uri_encode_keeps_slash_and_escapes_space() {
        assert_eq!(uri_encode("a b/c", false), "a%20b/c");
        assert_eq!(uri_encode("a b/c", true), "a%20b%2Fc");
        assert_eq!(
            uri_encode("研发部/杨文涛/", false),
            "%E7%A0%94%E5%8F%91%E9%83%A8/%E6%9D%A8%E6%96%87%E6%B6%9B/"
        );
        assert_eq!(uri_encode("a~b", false), "a~b");
    }

    #[test]
    fn canonical_uri_strips_leading_slash() {
        assert_eq!(canonical_uri_for_key("/a/b"), "/a/b");
        assert_eq!(canonical_uri_for_key(""), "/");
    }

    #[test]
    fn empty_hash_is_the_well_known_value() {
        assert_eq!(
            empty_payload_hash(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }
}
