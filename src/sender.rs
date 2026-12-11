//! 发送端会话：分块读取 → 边发边校验 → 滑动窗口等确认 → 校验失败重传。

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::events::{Cmd, Ctl, Dir, Emitter, Ev, ProgressEv};
use crate::manifest;
use crate::proto::{self, Control, FileEntry, Frame, MAGIC, PROTO_VERSION};
use crate::report::{self, FileReport, Report};
use crate::util;

/// 默认分块大小与滑动窗口（未确认块数）。
pub const DEFAULT_CHUNK: usize = 4 * 1024 * 1024;
pub const DEFAULT_WINDOW: usize = 8;

/// 握手 / 等待对方确认的超时。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// 等待对方选择保存目录的超时（对方可能正在慢慢挑目录）。
const PEER_DECIDE_TIMEOUT: Duration = Duration::from_secs(1800);
/// 单个数据块等确认的超时。
const ACK_TIMEOUT: Duration = Duration::from_secs(180);
/// 等待最终报告的额外宽限（对方还要刷盘、算总哈希）。
const FINAL_TIMEOUT: Duration = Duration::from_secs(1800);

pub struct SendCfg {    pub name: String,
    pub chunk: usize,
    pub window: usize,
    pub report_dir: PathBuf,
}

#[derive(Default)]
struct Stats {
    chunks: u64,
    retransmits: u64,
    hash_failures: u64,
    total_done: u64,
}

/// 发送端主循环。连接建立后一直存活，可连续发送多次。
pub async fn run(stream: TcpStream, peer: String, cfg: SendCfg, mut ctl: Ctl, em: Emitter) -> Result<()> {
    stream.set_nodelay(true).ok();
    let (mut rd, mut wr) = stream.into_split();

    let (ftx, mut frx) = mpsc::channel::<Result<Frame>>(64);
    tokio::spawn(async move {
        loop {
            let f = proto::read_frame(&mut rd, proto::MAX_CHUNK_FRAME).await;
            let failed = f.is_err();
            if ftx.send(f).await.is_err() || failed {
                break;
            }
        }
    });

    let hello = Control::Hello {
        magic: MAGIC.to_string(),
        proto: PROTO_VERSION,
        name: cfg.name.clone(),
        os: util::os_name(),
        chunk: cfg.chunk as u32,
    };
    proto::write_control(&mut wr, &hello).await?;
    em.phase("已连接，等待对方确认…");

    let peer_name = match timeout(HANDSHAKE_TIMEOUT, wait_control(&mut frx, &mut ctl)).await {
        Err(_) => bail!("等待对方确认超时"),
        Ok(r) => match r? {
            Control::HelloAck {
                accepted: true,
                name,
                ..
            } => name,
            Control::HelloAck {
                accepted: false,
                reason,
                ..
            } => {
                em.warn(format!("对方拒绝连接：{reason}"));
                return Ok(());
            }
            Control::Error { message, .. } => bail!("对方报告错误：{message}"),
            other => bail!("握手阶段收到意外消息：{other:?}"),
        },
    };
    em.send(Ev::Connected {
        session: em.session(),
        peer: peer.clone(),
        name: peer_name.clone(),
    });
    em.log(format!("与 {peer_name}（{peer}）建立连接"));

    // 自动模式（自检 / 集成测试）只发一批。
    if let Some(paths) = ctl.auto_paths().map(|p| p.to_vec()) {
        send_batch(&mut wr, &mut frx, &mut ctl, &cfg, &em, &peer_name, &peer, paths).await?;
        return Ok(());
    }

    loop {
        em.phase("已连接，可选择文件后发送");
        let Some(cmd) = ctl.next().await else {
            break;
        };
        match cmd {
            Cmd::Send(paths) => {
                if let Err(e) =
                    send_batch(&mut wr, &mut frx, &mut ctl, &cfg, &em, &peer_name, &peer, paths)
                        .await
                {
                    let msg = format!("{e:#}");
                    if msg.contains("已取消") {
                        em.warn(msg);
                        let _ = proto::write_control(
                            &mut wr,
                            &Control::Cancel {
                                reason: "发送方取消".into(),
                            },
                        )
                        .await;
                    } else {
                        return Err(e);
                    }
                }
            }
            Cmd::Disconnect | Cmd::Cancel => {
                let _ = proto::write_control(
                    &mut wr,
                    &Control::Cancel {
                        reason: "发送方断开".into(),
                    },
                )
                .await;
                break;
            }
            _ => {}
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn send_batch(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    frx: &mut mpsc::Receiver<Result<Frame>>,
    ctl: &mut Ctl,
    cfg: &SendCfg,
    em: &Emitter,
    peer_name: &str,
    peer: &str,
    paths: Vec<PathBuf>,
) -> Result<()> {
    let started = Instant::now();
    em.phase("正在扫描源文件…");
    let manifest = tokio::task::spawn_blocking(move || manifest::build_manifest(&paths))
        .await
        .context("扫描任务异常退出")?;
    let manifest = match manifest {
        Ok(m) => m,
        Err(e) => {
            em.warn(format!("扫描失败：{e:#}"));
            return Ok(());
        }
    };
    for w in manifest.warnings.iter().take(20) {
        em.warn(w.clone());
    }
    if manifest.file_count() == 0 {
        em.warn("所选内容中没有文件（只有空目录或符号链接？）");
        return Ok(());
    }

    proto::write_control(
        wr,
        &Control::Offer {
            root: manifest.root.clone(),
            files: manifest.entries.clone(),
            bytes: manifest.total_bytes,
        },
    )
    .await?;
    em.phase(format!(
        "已发送清单：{} 个文件 / {}，等待对方选择保存目录…",
        manifest.file_count(),
        util::fmt_bytes(manifest.total_bytes)
    ));

    let skip: HashSet<u32> = match timeout(PEER_DECIDE_TIMEOUT, wait_control(frx, ctl)).await {
        Err(_) => bail!("等待对方选择保存目录超时"),
        Ok(r) => match r? {
            Control::OfferReady { skip, dest } => {
                em.log(format!("对方保存目录：{dest}"));
                skip.into_iter().collect()
            }
            Control::Cancel { reason } => bail!("对方取消了传输：{reason}"),
            Control::Error { message, .. } => bail!("对方报告错误：{message}"),
            other => bail!("等待保存目录时收到意外消息：{other:?}"),
        },
    };

    let mut todo: Vec<usize> = Vec::new();
    for (i, e) in manifest.entries.iter().enumerate() {
        if e.dir || skip.contains(&(i as u32)) {
            continue;
        }
        todo.push(i);
    }
    let total_bytes: u64 = todo.iter().map(|&i| manifest.entries[i].size).sum();
    let file_count = todo.len();
    if skip.is_empty() {
        em.log(format!("对方已就绪，开始发送 {file_count} 个文件"));
    } else {
        em.log(format!(
            "对方已就绪，开始发送 {file_count} 个文件（对方跳过 {} 项）",
            skip.len()
        ));
    }
    em.send(Ev::Start {
        session: em.session(),
        dir: Dir::Send,
        files: file_count as u32,
        bytes: total_bytes,
    });

    let mut stats = Stats::default();
    let mut files: Vec<FileReport> = Vec::new();

    for (n, &mi) in todo.iter().enumerate() {
        let entry = &manifest.entries[mi];
        if entry.size == 0 {
            files.push(FileReport::ok(entry.path.clone(), 0, Some(empty_hash())));
            em.send(Ev::FileDone {
                session: em.session(),
                path: entry.path.clone(),
                ok: true,
                note: "空文件".into(),
            });
            continue;
        }
        let src = manifest.sources[mi].clone();
        let res = send_one(
            wr, frx, ctl, cfg, em, mi as u32, entry, &src, &mut stats, total_bytes, file_count, n,
        )
        .await;
        match res {
            Ok(peer_hash) => {
                em.send(Ev::FileDone {
                    session: em.session(),
                    path: entry.path.clone(),
                    ok: true,
                    note: "块校验通过".into(),
                });
                files.push(FileReport::ok(entry.path.clone(), entry.size, peer_hash));
            }
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("已取消") {
                    return Err(e);
                }
                em.send(Ev::FileDone {
                    session: em.session(),
                    path: entry.path.clone(),
                    ok: false,
                    note: msg.clone(),
                });
                files.push(FileReport::failed(entry.path.clone(), entry.size, msg));
            }
        }
    }

    proto::write_control(
        wr,
        &Control::TransferDone {
            files: file_count as u32,
            bytes: stats.total_done,
        },
    )
    .await?;
    em.phase("全部数据已发出，等待对方最终校验…");

    let report = match timeout(FINAL_TIMEOUT, wait_control(frx, ctl)).await {
        Ok(Ok(Control::Report { json })) => match serde_json::from_str::<Report>(&json) {
            Ok(mut r) => {
                r.direction = "send".into();
                r.peer = peer.to_string();
                r.peer_name = peer_name.to_string();
                r.local_name = cfg.name.clone();
                r
            }
            Err(e) => {
                em.warn(format!("对方报告解析失败：{e}"));
                local_report(&manifest, files, &stats, cfg, peer_name, peer, started)
            }
        },
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            em.warn("未收到对方报告，以下为本地统计");
            local_report(&manifest, files, &stats, cfg, peer_name, peer, started)
        }
        Ok(Ok(_other)) => {
            em.warn("未收到对方报告（收到其他消息），以下为本地统计");
            local_report(&manifest, files, &stats, cfg, peer_name, peer, started)
        }
    };

    em.send(Ev::Report {
        session: em.session(),
        report: report.clone(),
    });
    match report.save(&cfg.report_dir) {
        Ok(p) => em.log(format!("报告已保存：{}", p.display())),
        Err(e) => em.warn(format!("报告保存失败：{e:#}")),
    }
    Ok(())
}

fn empty_hash() -> String {
    blake3::Hasher::new().finalize().to_hex().to_string()
}

fn local_report(
    manifest: &manifest::Manifest,
    files: Vec<FileReport>,
    stats: &Stats,
    cfg: &SendCfg,
    peer_name: &str,
    peer: &str,
    started: Instant,
) -> Report {
    Report {
        tool: "lfcopy".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        direction: "send".into(),
        started_at: report::now_string(),
        finished_at: String::new(),
        duration_ms: report::elapsed_ms(started),
        peer: peer.into(),
        peer_name: peer_name.into(),
        local_name: cfg.name.clone(),
        root: manifest.root.clone(),
        dest_root: None,
        total_files: manifest.file_count(),
        total_bytes: manifest.total_bytes,
        ok_files: 0,
        skipped_files: 0,
        failed_files: 0,
        transferred_bytes: 0,
        avg_mbps: 0.0,
        chunks: stats.chunks,
        retransmits: stats.retransmits,
        chunk_hash_failures: stats.hash_failures,
        warnings: manifest.warnings.clone(),
        ok: false,
        files,
    }
    .finish()
}

async fn wait_control(frx: &mut mpsc::Receiver<Result<Frame>>, ctl: &mut Ctl) -> Result<Control> {
    loop {
        match wait_frame(frx, ctl).await? {
            Frame::Control(c) => return Ok(c),
            Frame::Chunk { .. } => continue,
        }
    }
}

async fn wait_frame(frx: &mut mpsc::Receiver<Result<Frame>>, ctl: &mut Ctl) -> Result<Frame> {
    if ctl.is_auto() {
        return recv_frame(frx).await;
    }
    loop {
        tokio::select! {
            f = recv_frame(frx) => return f,
            c = ctl.next() => match c {
                None => bail!("界面已关闭，会话结束"),
                Some(Cmd::Cancel) | Some(Cmd::Disconnect) => bail!("已取消"),
                Some(_) => continue,
            },
        }
    }
}

async fn recv_frame(frx: &mut mpsc::Receiver<Result<Frame>>) -> Result<Frame> {
    match frx.recv().await {
        Some(Ok(f)) => Ok(f),
        Some(Err(e)) => Err(e),
        None => bail!("连接已断开"),
    }
}

async fn read_at(f: &mut File, off: u64, buf: &mut [u8], want: usize) -> Result<usize> {
    f.seek(std::io::SeekFrom::Start(off)).await?;
    let mut got = 0;
    while got < want {
        let n = f.read(&mut buf[got..want]).await?;
        if n == 0 {
            bail!("源文件意外结束（偏移 {off}）");
        }
        got += n;
    }
    Ok(got)
}

#[allow(clippy::too_many_arguments)]
async fn send_one(
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    frx: &mut mpsc::Receiver<Result<Frame>>,
    ctl: &mut Ctl,
    cfg: &SendCfg,
    em: &Emitter,
    idx: u32,
    entry: &FileEntry,
    src: &std::path::Path,
    stats: &mut Stats,
    total_bytes: u64,
    file_count: usize,
    file_index: usize,
) -> Result<Option<String>> {
    let mut f = File::open(src)
        .await
        .with_context(|| format!("无法打开 {}", src.display()))?;
    let md = f.metadata().await?;
    if md.len() != entry.size {
        bail!(
            "源文件在扫描后被修改（{} 字节 -> {} 字节）",
            entry.size,
            md.len()
        );
    }
    let size = entry.size;
    let mut hasher = blake3::Hasher::new();
    let mut hashed_upto = 0u64;
    let mut next = 0u64;
    let mut sent: BTreeMap<u64, usize> = BTreeMap::new();
    let mut resend: VecDeque<u64> = VecDeque::new();
    // 对端的 FileDone 可能在本文件最后一个 Ack 之后立刻到达，
    // 此时我们可能还在收尾循环里，所以先存下来再去等。
    let mut peer_hash: Option<String> = None;
    let chunk = cfg.chunk;
    let mut buf = vec![0u8; chunk.min(size as usize)];

    loop {
        while let Ok(item) = frx.try_recv() {
            handle_ctrl(
                item?,
                idx,
                &mut sent,
                &mut resend,
                &mut peer_hash,
                stats,
                em,
            )?;
        }
        if let Some(Cmd::Cancel | Cmd::Disconnect) = ctl.poll() {
            bail!("已取消");
        }

        if let Some(off) = resend.pop_front() {
            if let Some(&len) = sent.get(&off) {
                let n = read_at(&mut f, off, &mut buf, len).await?;
                let h: [u8; 32] = blake3::hash(&buf[..n]).into();
                proto::write_chunk(wr, idx, off, &h, &buf[..n]).await?;
                stats.retransmits += 1;
            }
            continue;
        }

        if next < size && sent.len() < cfg.window {
            let want = (size - next).min(chunk as u64) as usize;
            let n = read_at(&mut f, next, &mut buf, want).await?;
            if next == hashed_upto {
                hasher.update(&buf[..n]);
                hashed_upto += n as u64;
            }
            let h: [u8; 32] = blake3::hash(&buf[..n]).into();
            proto::write_chunk(wr, idx, next, &h, &buf[..n]).await?;
            crate::trace!("发送 文件#{idx} 偏移 {next} 长度 {n}");
            sent.insert(next, n);
            stats.chunks += 1;
            stats.total_done += n as u64;
            next += n as u64;
            em.send(Ev::Progress(ProgressEv {
                session: em.session(),
                file_index,
                file_count,
                file_name: entry.path.clone(),
                file_done: next,
                file_size: size,
                total_done: stats.total_done,
                total_bytes,
                retransmits: stats.retransmits,
            }));
            continue;
        }

        if next >= size && sent.is_empty() {
            break;
        }

        let frame = timeout(ACK_TIMEOUT, wait_frame(frx, ctl))
            .await
            .context("等待对端确认超时")??;
        handle_ctrl(
            frame,
            idx,
            &mut sent,
            &mut resend,
            &mut peer_hash,
            stats,
            em,
        )?;
    }

    // 等待对端给出整文件哈希，做一次端到端的二次确认。
    let their = match peer_hash {
        Some(h) => h,
        None => timeout(ACK_TIMEOUT, async {
            loop {
                match wait_frame(frx, ctl).await? {
                    Frame::Control(Control::FileDone { file, hash, .. }) if file == idx => {
                        return Ok::<String, anyhow::Error>(hash);
                    }
                    Frame::Control(Control::Cancel { reason }) => {
                        bail!("对方取消了传输：{reason}");
                    }
                    _ => continue,
                }
            }
        })
        .await
        .context("等待对端完成校验超时")??,
    };

    let ours = hasher.finalize().to_hex().to_string();
    if ours != their {
        bail!("整文件校验不一致（本地 {ours}，对端 {their}）");
    }
    if let Ok(md2) = std::fs::metadata(src)
        && md2.len() != size {
            bail!("源文件在传输期间被修改（大小已变化）");
        }
    Ok(Some(their))
}

fn handle_ctrl(
    frame: Frame,
    idx: u32,
    sent: &mut BTreeMap<u64, usize>,
    resend: &mut VecDeque<u64>,
    peer_hash: &mut Option<String>,
    stats: &mut Stats,
    em: &Emitter,
) -> Result<()> {
    match frame {
        Frame::Control(Control::Ack { file, end }) if file == idx => {
            crate::trace!("收到 Ack 文件#{file} end={end}");
            sent.retain(|&off, &mut len| off + len as u64 > end);
        }
        Frame::Control(Control::FileDone { file, hash, .. }) if file == idx => {
            crate::trace!("收到 FileDone 文件#{file}");
            *peer_hash = Some(hash);
        }
        Frame::Control(Control::Nack { file, off, why }) if file == idx => {
            stats.hash_failures += 1;
            if sent.contains_key(&off) {
                resend.push_back(off);
            }
            em.warn(format!("对端块校验失败，重传偏移 {off}（{why}）"));
        }
        Frame::Control(Control::Cancel { reason }) => bail!("对方取消了传输：{reason}"),
        Frame::Control(Control::Error { message, .. }) => bail!("对方报告错误：{message}"),
        _ => {}
    }
    Ok(())
}
