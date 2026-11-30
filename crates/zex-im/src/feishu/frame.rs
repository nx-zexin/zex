//! 飞书长连接的帧格式。
//!
//! 对应官方的 `pbbp2.Frame`（proto2）。只有两个消息、九个字段，
//! 所以手写 derive 而不是维护一套 `.proto` + codegen ——
//! 为这点东西引入构建期依赖不划算。
//!
//! # 一个必须知道的坑
//!
//! 原始 schema 是 **proto2**，`SeqID` / `LogID` / `service` / `method`
//! 都是 `required`。proto2 的 required 即使值为 0 也要出现在 wire 上，
//! 而 prost 的 derive 默认按 proto3 语义处理（0 值不编码）。
//!
//! 实践的结论是：**发出去的 ACK 用这套编码可以工作**（服务端不校验
//! required 的存在性），但这是被验证过的行为，不是规范保证。
//! 如果哪天 ACK 开始被拒、事件不停重推，先怀疑这里 ——
//! 解决办法是把前四个字段改成 `Option<u64>` 并在构造时显式给 `Some(0)`。

use prost::Message;

/// 长连接上的一帧。
#[derive(Clone, PartialEq, Message)]
pub struct Frame {
    /// 序号。ACK 原样带回。
    #[prost(uint64, tag = "1")]
    pub seq_id: u64,
    /// 日志 id，排障用。
    #[prost(uint64, tag = "2")]
    pub log_id: u64,
    /// 服务号。
    #[prost(int32, tag = "3")]
    pub service: i32,
    /// 0 = 控制帧，1 = 数据帧。
    #[prost(int32, tag = "4")]
    pub method: i32,
    /// 头部键值对。
    #[prost(message, repeated, tag = "5")]
    pub headers: Vec<Header>,
    /// 载荷编码（一般是 `json`）。
    #[prost(string, optional, tag = "6")]
    pub payload_encoding: Option<String>,
    /// 载荷类型。
    #[prost(string, optional, tag = "7")]
    pub payload_type: Option<String>,
    /// 载荷本体。数据帧里是 JSON 文本。
    #[prost(bytes = "vec", optional, tag = "8")]
    pub payload: Option<Vec<u8>>,
    /// 新版日志 id。
    #[prost(string, optional, tag = "9")]
    pub log_id_new: Option<String>,
}

/// 帧头的一个键值对。
#[derive(Clone, PartialEq, Message)]
pub struct Header {
    /// 键。
    #[prost(string, tag = "1")]
    pub key: String,
    /// 值。
    #[prost(string, tag = "2")]
    pub value: String,
}

impl Frame {
    /// 这是不是一个数据帧（事件），而不是控制帧（心跳）。
    pub fn is_data(&self) -> bool {
        self.method == 1
    }

    /// 载荷当文本取出来。
    pub fn payload_text(&self) -> Option<String> {
        self.payload
            .as_ref()
            .and_then(|p| String::from_utf8(p.clone()).ok())
    }

    /// 造一个 ACK：原样回执，只把载荷换成 `{"code":200}`。
    ///
    /// 飞书要求 3 秒内确认，否则重推 —— 重推会让同一条消息进内核算两遍，
    /// 所以 ACK 要在**处理之前**发，而不是处理完之后。
    pub fn ack(&self) -> Frame {
        Frame {
            payload: Some(br#"{"code":200}"#.to_vec()),
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_a_data_frame() {
        let f = Frame {
            seq_id: 7,
            log_id: 42,
            service: 1,
            method: 1,
            headers: vec![Header {
                key: "type".into(),
                value: "event".into(),
            }],
            payload_encoding: Some("json".into()),
            payload_type: Some("event".into()),
            payload: Some(br#"{"hello":"world"}"#.to_vec()),
            log_id_new: None,
        };
        let bytes = f.encode_to_vec();
        let back = Frame::decode(bytes.as_slice()).unwrap();
        assert_eq!(back, f);
        assert!(back.is_data());
        assert_eq!(back.payload_text().as_deref(), Some(r#"{"hello":"world"}"#));
    }

    #[test]
    fn ack_keeps_the_identity_but_replaces_payload() {
        // ACK 必须能被服务端对上号：seq_id / log_id / service / headers 都得在
        let f = Frame {
            seq_id: 9,
            log_id: 99,
            service: 1,
            method: 1,
            headers: vec![Header {
                key: "k".into(),
                value: "v".into(),
            }],
            payload: Some(b"event".to_vec()),
            ..Default::default()
        };
        let ack = f.ack();
        assert_eq!(ack.seq_id, 9);
        assert_eq!(ack.log_id, 99);
        assert_eq!(ack.headers, f.headers);
        assert_eq!(ack.payload_text().as_deref(), Some(r#"{"code":200}"#));
    }

    #[test]
    fn control_frames_are_not_data() {
        let f = Frame {
            method: 0,
            ..Default::default()
        };
        assert!(!f.is_data());
    }

    #[test]
    fn garbage_does_not_panic() {
        // 帧来自不可信网络，坏数据是常态不是 bug
        assert!(Frame::decode(&[0xff, 0xff, 0xff][..]).is_err());
        assert!(Frame::decode(&[][..]).is_ok(), "空输入是合法的空帧");
    }
}
