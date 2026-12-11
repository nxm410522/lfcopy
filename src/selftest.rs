//! 本机端到端自检：真实 TCP + 真实文件，覆盖传输、校验、跳过与报告。
//!
//! `lfcopy --selftest` 会构造一棵临时目录树，起接收端和发送端跑一遍，
//! 再逐文件比对 blake3，最后跑第二轮验证"已存在则跳过"。

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::events::{Ctl, Emitter, Ev};
use crate::receiver::{self, RecvCfg};
use crate::report::Report;
use crate::sender::{self, SendCfg};
use crate::util;

pub fn run(chunk: usize, window: usize, fsync: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .context("创建运行时失败")?;
    rt.block_on(async move { selftest(chunk, window, fsync).await })
}

async fn selftest(chunk: usize, window: usize, fsync: bool) -> Result<()> {
    let base = std::env::temp_dir().join(format!("lfcopy-selftest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let src = base.join("src");
    let dst = base.join("dst");
    build_tree(&src, chunk)?;

    println!("== LFCopy 自检 ==");
    println!("临时目录：{}", base.display());
    println!(
        "参数：块 {} MiB，窗口 {}，fsync {}",
        chunk / 1024 / 1024,
        window,
        fsync
    );

    let first = transfer(&src, &dst, chunk, window, fsync).await?;
    if !first.ok {
        print_report(&first);
        bail!("第一轮传输校验失败");
    }
    verify_tree(&src, &dst.join("src"))?;
    println!(
        "第一轮：{} 个文件 / {} 校验通过",
        first.ok_files,
        util::fmt_bytes(first.total_bytes)
    );

    let second = transfer(&src, &dst, chunk, window, fsync).await?;
    print_report(&second);
    if !second.ok {
        bail!("第二轮（跳过）校验失败");
    }
    if second.skipped_files == 0 {
        bail!("第二轮本应全部跳过，但跳过数为 0");
    }
    println!(
        "第二轮：{} 个文件全部按\"大小 + 时间戳\"跳过，未重传数据",
        second.skipped_files
    );

    let _ = std::fs::remove_dir_all(&base);
    println!("== 自检通过 ==");
    Ok(())
}

fn print_report(r: &Report) {
    for line in r.summary() {
        println!("{line}");
    }
}

async fn transfer(
    src: &Path,
    dst: &Path,
    chunk: usize,
    window: usize,
    fsync: bool,
) -> Result<Report> {
    std::fs::create_dir_all(dst)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();

    let reports: Arc<Mutex<Vec<Report>>> = Arc::new(Mutex::new(Vec::new()));
    let (tx, mut rx) = mpsc::unbounded_channel::<Ev>();
    let collector = {
        let reports = reports.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    Ev::Report { report, .. } => reports.lock().unwrap().push(report),
                    Ev::Phase { text, .. } => println!("  · {text}"),
                    Ev::Log { text, error, .. }
                        if error => {
                            eprintln!("  ! {text}");
                        }
                    _ => {}
                }
            }
        })
    };

    let recv_dir = dst.to_path_buf();
    let recv_em = Emitter::new(tx.clone(), 1);
    let recv = tokio::spawn(async move {
        let (stream, addr) = listener.accept().await?;
        println!("  接收端：来自 {addr}");
        receiver::run(
            stream,
            addr.to_string(),
            RecvCfg {
                name: "自检接收端".into(),
                fsync,
                report_dir: Some(recv_dir.clone()),
            },
            Ctl::auto_recv(recv_dir),
            recv_em,
        )
        .await
    });

    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let send_em = Emitter::new(tx.clone(), 2);
    let cfg = SendCfg {
        name: "自检发送端".into(),
        chunk,
        window,
        report_dir: std::env::temp_dir(),
    };
    let sent = sender::run(
        stream,
        format!("127.0.0.1:{port}"),
        cfg,
        Ctl::auto_send(vec![src.to_path_buf()]),
        send_em,
    )
    .await;

    tokio::time::sleep(Duration::from_millis(150)).await;
    drop(tx);
    let received = tokio::time::timeout(Duration::from_secs(60), recv)
        .await
        .context("接收端超时未结束")?
        .context("接收任务 panic")?;
    sent.context("发送端失败")?;
    received?;
    let _ = tokio::time::timeout(Duration::from_secs(5), collector).await;

    let list = reports.lock().unwrap().clone();
    list.into_iter()
        .find(|r| r.direction == "receive")
        .context("未收到接收端报告")
}

fn build_tree(src: &Path, chunk: usize) -> Result<()> {
    std::fs::create_dir_all(src.join("sub").join("deep"))?;
    std::fs::create_dir_all(src.join("sub").join("空目录"))?;
    std::fs::write(src.join("hello.txt"), "你好，LFCopy！\n")?;
    std::fs::write(src.join("中文 文件名.txt"), "中文路径测试\n")?;
    std::fs::write(src.join("empty.bin"), b"")?;
    std::fs::write(src.join("one.bin"), [0xA5u8])?;
    std::fs::write(
        src.join("sub").join("big.bin"),
        pattern(chunk * 3 + 777, 42),
    )?;
    std::fs::write(
        src.join("sub").join("deep").join("mid.bin"),
        pattern(chunk + 1, 7),
    )?;
    Ok(())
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

fn hash_file(p: &Path) -> Result<String> {
    let data = std::fs::read(p).with_context(|| format!("读取失败：{}", p.display()))?;
    Ok(blake3::hash(&data).to_hex().to_string())
}

/// 逐文件对比源与目标（相对路径 + 内容哈希 + 大小）。
fn verify_tree(src: &Path, dst: &Path) -> Result<()> {
    let mut checked = 0usize;
    for entry in walkdir::WalkDir::new(src).sort_by_file_name() {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(src)?;
        let target = dst.join(rel);
        if !target.is_file() {
            bail!("目标缺失：{}", target.display());
        }
        let a = hash_file(entry.path())?;
        let b = hash_file(&target)?;
        if a != b {
            bail!("内容不一致：{}", target.display());
        }
        checked += 1;
    }
    if checked == 0 {
        bail!("没有可比对的文件");
    }
    println!("  逐文件比对：{checked} 个文件哈希一致");
    Ok(())
}
