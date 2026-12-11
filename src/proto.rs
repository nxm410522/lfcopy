//! 线协议：长度前缀 + 标签 + 负载。
//!
//! 帧格式：
//! ```text
//! u32  body_len (LE)   // 含 tag 字节
//! u8   tag             // 1 = 控制消息(JSON)，2 = 数据块(二进制)
//! [body]
//! ```
//!
//! 数据块体：`u32 file_idx | u64 offset | [u8;32] blake3 | data`
//!
//! 控制消息用 JSON 编码：体积小、易调试；单块数据走裸二进制，避免序列化开销。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 握手魔数，同时充当协议标识。
pub const MAGIC: &str = "LFCopy";
pub const PROTO_VERSION: u16 = 1;

pub const TAG_CONTROL: u8 = 1;
pub const TAG_CHUNK: u8 = 2;

/// 块帧固定头长度：file_idx + offset + hash。
pub const CHUNK_HEADER_LEN: usize = 4 + 8 + 32;

/// 控制帧上限（清单可能有几十万个文件）。
pub const MAX_CONTROL_FRAME: usize = 256 * 1024 * 1024;
/// 块帧上限，实际还会被对端协商的块大小进一步限制。
pub const MAX_CHUNK_FRAME: usize = 32 * 1024 * 1024;

/// 清单中的一项。`dir` 为真时表示目录（用于还原空目录）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    /// 相对接收根目录的路径，统一使用 `/` 分隔。
    pub path: String,
    #[serde(default)]
    pub size: u64,
    /// 修改时间（Unix 毫秒），0 表示未知。
    #[serde(default)]
    pub mtime_ms: i64,
    #[serde(default)]
    pub dir: bool,
}

/// 控制平面消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Control {
    /// 发起方 -> 接收方：握手。
    Hello {
        magic: String,
        proto: u16,
        name: String,
        os: String,
        /// 发起方使用的块大小，接收方据此决定单帧上限。
        chunk: u32,
    },
    /// 接收方 -> 发起方：是否同意本次连接。
    HelloAck {
        accepted: bool,
        name: String,
        reason: String,
    },
    /// 发送方 -> 接收方：本次要发送的文件清单。
    Offer {
        /// 展示用的名称，不影响落盘路径。
        root: String,
        files: Vec<FileEntry>,
        bytes: u64,
    },
    /// 接收方 -> 发送方：保存目录已确定，`skip` 为无需传输（已存在且一致）的条目下标。
    OfferReady { dest: String, skip: Vec<u32> },
    /// 接收方累计确认：`end` 之前的字节都已落盘。
    Ack { file: u32, end: u64 },
    /// 接收方校验失败，请求重传该块。
    Nack { file: u32, off: u64, why: String },
    /// 接收方 -> 发送方：单文件完成及其整文件 blake3。
    FileDone { file: u32, hash: String, bytes: u64 },
    /// 发送方 -> 接收方：全部文件发送完毕。
    TransferDone { files: u32, bytes: u64 },
    /// 接收方 -> 发送方：最终校验报告（JSON）。
    Report { json: String },
    Error { code: u16, message: String },
    Cancel { reason: String },
}

pub const ERR_BAD_HELLO: u16 = 1;
pub const ERR_IO: u16 = 3;

#[derive(Debug)]
pub enum Frame {
    Control(Control),
    Chunk {
        file: u32,
        off: u64,
        hash: [u8; 32],
        data: Vec<u8>,
    },
}

/// 读取一个完整帧。`max_chunk` 为本地允许的最大块负载。
pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, max_chunk: usize) -> Result<Frame> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf)
        .await
        .context("读取帧长度失败（连接可能已断开）")?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        bail!("非法帧长度 0");
    }

    let mut tag = [0u8; 1];
    r.read_exact(&mut tag).await.context("读取帧标签失败")?;

    match tag[0] {
        TAG_CONTROL => {
            if len > MAX_CONTROL_FRAME {
                bail!("控制帧过大：{len} 字节");
            }
            let mut body = vec![0u8; len - 1];
            r.read_exact(&mut body).await.context("读取控制帧失败")?;
            let msg: Control = serde_json::from_slice(&body).context("控制消息解析失败")?;
            Ok(Frame::Control(msg))
        }
        TAG_CHUNK => {
            let limit = max_chunk + CHUNK_HEADER_LEN + 64;
            if len > limit {
                bail!("数据块过大：{len} 字节（上限 {limit}）");
            }
            if len < CHUNK_HEADER_LEN + 1 {
                bail!("数据块帧过短：{len} 字节");
            }
            let mut hdr = [0u8; CHUNK_HEADER_LEN];
            r.read_exact(&mut hdr).await.context("读取块头失败")?;
            let file = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let off = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&hdr[12..44]);
            let data_len = len - CHUNK_HEADER_LEN - 1;
            let mut data = vec![0u8; data_len];
            r.read_exact(&mut data).await.context("读取块数据失败")?;
            Ok(Frame::Chunk {
                file,
                off,
                hash,
                data,
            })
        }
        other => bail!("未知帧标签 {other}（协议版本不一致？）"),
    }
}

pub async fn write_control<W: AsyncWrite + Unpin>(w: &mut W, msg: &Control) -> Result<()> {
    let body = serde_json::to_vec(msg).context("控制消息序列化失败")?;
    let len = 1 + body.len();
    if len > MAX_CONTROL_FRAME {
        bail!("控制消息过大：{len} 字节");
    }
    let mut head = [0u8; 5];
    head[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    head[4] = TAG_CONTROL;
    w.write_all(&head).await?;
    w.write_all(&body).await?;
    w.flush().await?;
    Ok(())
}

pub async fn write_chunk<W: AsyncWrite + Unpin>(
    w: &mut W,
    file: u32,
    off: u64,
    hash: &[u8; 32],
    data: &[u8],
) -> Result<()> {
    let len = 1 + CHUNK_HEADER_LEN + data.len();
    if len > MAX_CHUNK_FRAME {
        bail!("数据块过大：{len} 字节");
    }
    let mut head = [0u8; 5];
    head[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    head[4] = TAG_CHUNK;
    let mut hdr = [0u8; CHUNK_HEADER_LEN];
    hdr[0..4].copy_from_slice(&file.to_le_bytes());
    hdr[4..12].copy_from_slice(&off.to_le_bytes());
    hdr[12..44].copy_from_slice(hash);
    w.write_all(&head).await?;
    w.write_all(&hdr).await?;
    w.write_all(data).await?;
    w.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    #[tokio::test]
    async fn control_roundtrip() {
        let (mut a, mut b) = duplex(64 * 1024);
        let msg = Control::Hello {
            magic: MAGIC.into(),
            proto: PROTO_VERSION,
            name: "测试机".into(),
            os: "windows".into(),
            chunk: 4 * 1024 * 1024,
        };
        write_control(&mut a, &msg).await.unwrap();
        match read_frame(&mut b, 4096).await.unwrap() {
            Frame::Control(Control::Hello { name, proto, .. }) => {
                assert_eq!(name, "测试机");
                assert_eq!(proto, PROTO_VERSION);
            }
            other => panic!("意外的帧：{other:?}"),
        }
    }

    #[tokio::test]
    async fn chunk_roundtrip() {
        let (mut a, mut b) = duplex(1024 * 1024);
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        let hash: [u8; 32] = blake3::hash(&data).into();
        write_chunk(&mut a, 7, 4096, &hash, &data).await.unwrap();
        match read_frame(&mut b, 1 << 20).await.unwrap() {
            Frame::Chunk {
                file,
                off,
                hash: h,
                data: d,
            } => {
                assert_eq!(file, 7);
                assert_eq!(off, 4096);
                assert_eq!(h, hash);
                assert_eq!(d, data);
            }
            other => panic!("意外的帧：{other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_oversized_chunk() {
        let (mut a, mut b) = duplex(64 * 1024);
        let data = vec![0u8; 10_000];
        let hash = [0u8; 32];
        write_chunk(&mut a, 0, 0, &hash, &data).await.unwrap();
        let err = read_frame(&mut b, 1024).await.unwrap_err();
        assert!(err.to_string().contains("过大"), "{err}");
    }
}
