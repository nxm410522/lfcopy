//! 端到端集成测试：真实 TCP、真实磁盘。
//!
//! 覆盖两点单测覆盖不到的行为：
//! 1. 传输中数据被破坏时，接收端能识别并请求重传，最终结果仍一致；
//! 2. 恶意清单里的 `../` 路径会被拒绝，且不会写到目标目录之外。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::events::{Ctl, Emitter, Ev};
use crate::proto::{self, Control, FileEntry, Frame, MAGIC, PROTO_VERSION};
use crate::receiver::{self, RecvCfg};
use crate::report::Report;
use crate::sender::{self, SendCfg};

fn temp_dir(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("lfcopy-e2e-{tag}-{}", std::process::id()))
}

fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut s = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    (0..len)
        .map(|_| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as u8
        })
        .collect()
}

/// 收集会话事件里的报告。
async fn collect_reports(mut rx: mpsc::UnboundedReceiver<Ev>) -> Vec<Report> {
    let mut out = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let Ev::Report { report, .. } = ev {
            out.push(report);
        }
    }
    out
}

/// 中间人代理：只破坏第一块数据的负载（保留原哈希），模拟线路误码。
async fn corrupting_proxy(listener: TcpListener, target: SocketAddr) -> Result<()> {
    let (client, _) = listener.accept().await?;
    let server = TcpStream::connect(target).await?;
    client.set_nodelay(true).ok();
    server.set_nodelay(true).ok();
    let (mut cr, mut cw) = client.into_split();
    let (mut sr, mut sw) = server.into_split();

    let back = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut sr, &mut cw).await;
    });
    let forward = tokio::spawn(async move {
        let mut corrupted = false;
        loop {
            match proto::read_frame(&mut cr, proto::MAX_CHUNK_FRAME).await {
                Ok(Frame::Chunk {
                    file,
                    off,
                    hash,
                    mut data,
                }) => {
                    if !corrupted && !data.is_empty() {
                        let mid = data.len() / 2;
                        data[mid] ^= 0xFF;
                        corrupted = true;
                    }
                    if proto::write_chunk(&mut sw, file, off, &hash, &data)
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Frame::Control(c)) => {
                    if proto::write_control(&mut sw, &c).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let _ = back.await;
    let _ = forward.await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupted_chunk_is_retransmitted() -> Result<()> {
    let base = temp_dir("corrupt");
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    std::fs::create_dir_all(&src)?;
    std::fs::create_dir_all(&dst)?;
    std::fs::write(src.join("a.bin"), pattern(1024 * 1024 * 3 + 123, 11))?;
    std::fs::write(src.join("b.txt"), b"second file")?;

    let recv_listener = TcpListener::bind("127.0.0.1:0").await?;
    let recv_addr = recv_listener.local_addr()?;

    let (tx_ev, rx_ev) = mpsc::unbounded_channel();
    let collector = tokio::spawn(collect_reports(rx_ev));

    let dst2 = dst.clone();
    let recv_task = {
        let em = Emitter::new(tx_ev.clone(), 1);
        tokio::spawn(async move {
            let (stream, addr) = recv_listener.accept().await?;
            receiver::run(
                stream,
                addr.to_string(),
                RecvCfg {
                    name: "测试接收端".into(),
                    fsync: false,
                    report_dir: None,
                },
                Ctl::auto_recv(dst2),
                em,
            )
            .await
        })
    };

    let proxy_listener = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_addr = proxy_listener.local_addr()?;
    let proxy_handle = tokio::spawn(corrupting_proxy(proxy_listener, recv_addr));
    tokio::time::sleep(Duration::from_millis(50)).await;

    let stream = TcpStream::connect(proxy_addr).await?;
    let send_em = Emitter::new(tx_ev.clone(), 2);
    let sent = sender::run(
        stream,
        proxy_addr.to_string(),
        SendCfg {
            name: "测试发送端".into(),
            chunk: 1024 * 1024,
            window: 4,
            report_dir: std::env::temp_dir(),
        },
        Ctl::auto_send(vec![src.clone()]),
        send_em,
    )
    .await;
    sent.context("发送端失败")?;

    tokio::time::timeout(Duration::from_secs(30), recv_task)
        .await
        .context("接收端超时")???;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(tx_ev);
    let reports = tokio::time::timeout(Duration::from_secs(5), collector)
        .await
        .context("报告收集超时")?
        .context("报告收集任务失败")?;
    let _ = proxy_handle.await;

    let recv_report = reports
        .into_iter()
        .find(|r| r.direction == "receive")
        .context("没有接收端报告")?;
    assert!(recv_report.ok, "接收端报告应通过：{recv_report:#?}");
    assert!(
        recv_report.chunk_hash_failures >= 1,
        "应至少有一次块校验失败，实际 {}",
        recv_report.chunk_hash_failures
    );

    // 内容必须与源一致（重传后的数据正确落盘）
    let a = std::fs::read(src.join("a.bin"))?;
    let b = std::fs::read(dst.join("src").join("a.bin"))?;
    assert_eq!(a.len(), b.len());
    assert_eq!(blake3::hash(&a), blake3::hash(&b));
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_traversal_in_manifest() -> Result<()> {
    let base = temp_dir("traversal");
    let _ = std::fs::remove_dir_all(&base);
    let dst = base.join("dst");
    std::fs::create_dir_all(&dst)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx_ev, _rx_ev) = mpsc::unbounded_channel();
    let em = Emitter::new(tx_ev, 1);
    let dst2 = dst.clone();
    let recv_task = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await?;
        receiver::run(
            stream,
            peer.to_string(),
            RecvCfg {
                name: "测试接收端".into(),
                fsync: false,
                report_dir: None,
            },
            Ctl::auto_recv(dst2),
            em,
        )
        .await
    });

    let mut stream = TcpStream::connect(addr).await?;
    proto::write_control(
        &mut stream,
        &Control::Hello {
            magic: MAGIC.into(),
            proto: PROTO_VERSION,
            name: "恶意发送端".into(),
            os: "test".into(),
            chunk: 1024 * 1024,
        },
    )
    .await?;
    match proto::read_frame(&mut stream, 1024 * 1024).await? {
        Frame::Control(Control::HelloAck { accepted, .. }) => assert!(accepted),
        other => bail!("期望 HelloAck，得到 {other:?}"),
    }

    let files = vec![
        FileEntry {
            path: "../evil.txt".into(),
            size: 4,
            mtime_ms: 0,
            dir: false,
        },
        FileEntry {
            path: "ok.txt".into(),
            size: 0,
            mtime_ms: 0,
            dir: false,
        },
    ];
    proto::write_control(
        &mut stream,
        &Control::Offer {
            root: "恶意".into(),
            files,
            bytes: 4,
        },
    )
    .await?;

    let skip = match proto::read_frame(&mut stream, 1024 * 1024).await? {
        Frame::Control(Control::OfferReady { skip, .. }) => skip,
        other => bail!("期望 OfferReady，得到 {other:?}"),
    };
    assert_eq!(skip, vec![0], "越界路径应被跳过");

    proto::write_control(
        &mut stream,
        &Control::TransferDone {
            files: 0,
            bytes: 0,
        },
    )
    .await?;

    // 接收端会先发报告、再结束
    let report = loop {
        match tokio::time::timeout(Duration::from_secs(10), proto::read_frame(&mut stream, 1024 * 1024))
            .await
            .context("等报告超时")?
            .map_err(|e| anyhow::anyhow!(e))?
        {
            Frame::Control(Control::Report { json }) => {
                break serde_json::from_str::<Report>(&json)?;
            }
            _ => continue,
        }
    };
    assert_eq!(report.failed_files, 1);
    assert!(!report.ok);

    // 关键断言：绝不能写到 dst 之外
    let escaped = base.join("evil.txt");
    assert!(
        !escaped.exists(),
        "越界文件被写入：{}",
        escaped.display()
    );
    assert!(!dst.join("..").join("evil.txt").exists());

    drop(stream);
    let _ = recv_task.await;
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_and_unicode_paths_roundtrip() -> Result<()> {
    let base = temp_dir("names");
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    std::fs::create_dir_all(src.join("空 目录"))?;
    std::fs::create_dir_all(&dst)?;
    std::fs::write(src.join("中文.txt"), "内容")?;
    std::fs::write(src.join("empty.bin"), b"")?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx_ev, _rx_ev) = mpsc::unbounded_channel();
    let dst2 = dst.clone();
    let em = Emitter::new(tx_ev.clone(), 1);
    let recv_task = tokio::spawn(async move {
        let (stream, peer) = listener.accept().await?;
        receiver::run(
            stream,
            peer.to_string(),
            RecvCfg {
                name: "接收".into(),
                fsync: false,
                report_dir: None,
            },
            Ctl::auto_recv(dst2),
            em,
        )
        .await
    });

    let stream = TcpStream::connect(addr).await?;
    sender::run(
        stream,
        addr.to_string(),
        SendCfg {
            name: "发送".into(),
            chunk: 64 * 1024,
            window: 2,
            report_dir: std::env::temp_dir(),
        },
        Ctl::auto_send(vec![src.clone()]),
        Emitter::new(tx_ev, 2),
    )
    .await?;
    recv_task.await??;

    let root = dst.join("src");
    assert_eq!(std::fs::read_to_string(root.join("中文.txt"))?, "内容");
    assert!(root.join("empty.bin").is_file());
    assert_eq!(
        std::fs::metadata(root.join("empty.bin"))?.len(),
        0,
        "空文件应为 0 字节"
    );
    assert!(
        root.join("空 目录").is_dir(),
        "空目录应被还原：{}",
        root.display()
    );
    let _ = std::fs::remove_dir_all(&base);
    Ok(())
}
