//! 接收端会话：逐块校验 → 落盘 → 累计确认；完成后刷盘并回传校验报告。
//!
//! 关键点：
//! - 每块先算 blake3，与发送端给的摘要比对，通过后才写盘；
//! - 乱序到达的块先缓存，按序写入（保证整文件哈希与文件内容顺序一致）；
//! - 写临时文件，成功后再重命名，避免半成品被误认为完整文件；
//! - 结束时 `sync_all` 刷盘，避免"校验通过但还在页缓存里"的假象。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::fs::File;
use tokio::io::{AsyncWriteExt, BufWriter};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::events::{Cmd, Ctl, Dir, Emitter, Ev, ProgressEv};
use crate::manifest::{self, Skip};
use crate::proto::{self, Control, FileEntry, Frame, MAGIC};
use crate::report::{self, FileReport, Report};
use crate::util;

/// 等待对端握手。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(120);
/// 等待用户选择保存目录。
const DEST_TIMEOUT: Duration = Duration::from_secs(1800);
/// 等待用户确认连接。
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(300);
/// 乱序缓冲的块数上限（正常情况下不会超过发送窗口）。
const MAX_PENDING: usize = 128;

pub struct RecvCfg {
    pub name: String,
    pub fsync: bool,
    /// 报告输出目录；为空则写到接收目录。
    pub report_dir: Option<PathBuf>,
}

pub async fn run(
    mut stream: TcpStream,
    peer: String,
    cfg: RecvCfg,
    mut ctl: Ctl,
    em: Emitter,
) -> Result<()> {
    stream.set_nodelay(true).ok();

    let hello = match timeout(HANDSHAKE_TIMEOUT, wait_control(&mut stream, &mut ctl, 0)).await {
        Err(_) => bail!("等待握手超时"),
        Ok(r) => r?,
    };
    let (peer_name, chunk) = match hello {
        Control::Hello {
            magic,
            name,
            os,
            chunk,
            ..
        } => {
            if magic != MAGIC {
                let _ = emit_error(&mut stream, proto::ERR_BAD_HELLO, "协议不匹配").await;
                bail!("对方协议不匹配（{magic}）");
            }
            em.log(format!("{name}（{os}）请求连接，来自 {peer}"));
            let chunk = (chunk as usize).clamp(64 * 1024, proto::MAX_CHUNK_FRAME - 4096);
            (name, chunk)
        }
        other => bail!("握手阶段收到意外消息：{other:?}"),
    };

    em.send(Ev::Incoming {
        session: em.session(),
        peer: peer.clone(),
        name: peer_name.clone(),
    });

    let accepted = if ctl.auto_dir().is_some() {
        true
    } else {
        em.phase("有连接请求，等待确认…");
        timeout(ACCEPT_TIMEOUT, async {
            loop {
                match ctl.next().await {
                    Some(Cmd::Accept) => return true,
                    Some(Cmd::Reject(reason)) => {
                        em.log(format!("已拒绝连接：{reason}"));
                        return false;
                    }
                    Some(Cmd::Disconnect | Cmd::Cancel) | None => return false,
                    Some(_) => continue,
                }
            }
        })
        .await
        .unwrap_or_default()
    };

    if !accepted {
        let _ = proto::write_control(
            &mut stream,
            &Control::HelloAck {
                accepted: false,
                name: cfg.name.clone(),
                reason: "对方未同意本次连接".into(),
            },
        )
        .await;
        em.closed("未接受连接");
        return Ok(());
    }

    proto::write_control(
        &mut stream,
        &Control::HelloAck {
            accepted: true,
            name: cfg.name.clone(),
            reason: String::new(),
        },
    )
    .await?;
    em.send(Ev::Connected {
        session: em.session(),
        peer: peer.clone(),
        name: peer_name.clone(),
    });
    em.phase("已连接，等待对方发送文件…");

    loop {
        let frame = match wait_frame(&mut stream, &mut ctl, chunk).await {
            Ok(f) => f,
            Err(e) => {
                em.log(format!("连接结束：{e:#}"));
                break;
            }
        };
        match frame {
            Frame::Control(Control::Offer {
                root,
                files,
                bytes,
            }) => {
                match handle_offer(
                    &mut stream,
                    &mut ctl,
                    &cfg,
                    &em,
                    &peer_name,
                    &peer,
                    chunk,
                    root,
                    files,
                    bytes,
                )
                .await
                {
                    Ok(()) => {}
                    Err(e) if format!("{e:#}").contains("已取消") => {
                        em.warn(format!("{e:#}"));
                    }
                    Err(e) => {
                        let _ = emit_error(&mut stream, proto::ERR_IO, &format!("{e:#}")).await;
                        em.warn(format!("接收失败：{e:#}"));
                        return Err(e);
                    }
                }
            }
            Frame::Control(Control::Cancel { reason }) => {
                em.warn(format!("对方取消了传输：{reason}"));
                break;
            }
            Frame::Control(Control::Error { message, .. }) => {
                em.warn(format!("对方报告错误：{message}"));
                break;
            }
            Frame::Chunk { .. } => em.warn("收到清单之前的数据块，已忽略"),
            Frame::Control(_) => {}
        }
    }
    Ok(())
}

async fn emit_error(stream: &mut TcpStream, code: u16, message: &str) -> Result<()> {
    proto::write_control(
        stream,
        &Control::Error {
            code,
            message: message.to_string(),
        },
    )
    .await
}

/// 接收一个帧，期间允许用户取消。
async fn wait_frame(stream: &mut TcpStream, ctl: &mut Ctl, chunk: usize) -> Result<Frame> {
    if ctl.is_auto() {
        return proto::read_frame(stream, chunk).await;
    }
    loop {
        tokio::select! {
            f = proto::read_frame(stream, chunk) => return f,
            c = ctl.next() => match c {
                None => bail!("界面已关闭"),
                Some(Cmd::Cancel | Cmd::Disconnect) => {
                    let _ = proto::write_control(stream, &Control::Cancel { reason: "接收方取消".into() }).await;
                    bail!("已取消");
                }
                Some(_) => continue,
            },
        }
    }
}

async fn wait_control(stream: &mut TcpStream, ctl: &mut Ctl, chunk: usize) -> Result<Control> {
    loop {
        match wait_frame(stream, ctl, chunk).await? {
            Frame::Control(c) => return Ok(c),
            Frame::Chunk { .. } => continue,
        }
    }
}

struct PlanItem {
    idx: u32,
    entry: FileEntry,
    dest: PathBuf,
    skip: bool,
}

#[allow(clippy::too_many_arguments)]
async fn handle_offer(
    stream: &mut TcpStream,
    ctl: &mut Ctl,
    cfg: &RecvCfg,
    em: &Emitter,
    peer_name: &str,
    peer: &str,
    chunk: usize,
    root: String,
    files: Vec<FileEntry>,
    bytes: u64,
) -> Result<()> {
    let started = Instant::now();
    let total_files = files.iter().filter(|e| !e.dir).count() as u32;
    let total_bytes: u64 = files.iter().filter(|e| !e.dir).map(|e| e.size).sum();
    em.send(Ev::Offer {
        session: em.session(),
        root: root.clone(),
        files: total_files,
        bytes: total_bytes.max(bytes),
    });

    // 1) 保存目录
    let dest_root = match ctl.auto_dir().cloned() {
        Some(d) => d,
        None => {
            em.phase("等待选择保存目录…");
            let chosen = timeout(DEST_TIMEOUT, async {
                loop {
                    match ctl.next().await {
                        Some(Cmd::SetDest(d)) => return Ok::<PathBuf, anyhow::Error>(d),
                        Some(Cmd::Cancel | Cmd::Reject(_) | Cmd::Disconnect) | None => {
                            bail!("已取消：未选择保存目录")
                        }
                        Some(_) => continue,
                    }
                }
            })
            .await;
            match chosen {
                Ok(Ok(d)) => d,
                Ok(Err(e)) => {
                    let _ = proto::write_control(
                        stream,
                        &Control::Cancel {
                            reason: "接收方未选择保存目录".into(),
                        },
                    )
                    .await;
                    return Err(e);
                }
                Err(_) => {
                    let _ = proto::write_control(
                        stream,
                        &Control::Cancel {
                            reason: "等待选择保存目录超时".into(),
                        },
                    )
                    .await;
                    bail!("已取消：等待选择保存目录超时");
                }
            }
        }
    };

    tokio::fs::create_dir_all(&dest_root)
        .await
        .with_context(|| format!("无法创建保存目录 {}", dest_root.display()))?;

    // 2) 路径校验 + 大小/时间戳预检
    let mut plan: Vec<PlanItem> = Vec::with_capacity(files.len());
    let mut skip: Vec<u32> = Vec::new();
    let mut results: Vec<FileReport> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for (i, e) in files.iter().enumerate() {
        let idx = i as u32;
        let dest = match manifest::dest_path(&dest_root, &e.path) {
            Ok(d) => d,
            Err(err) => {
                results.push(FileReport::failed(
                    e.path.clone(),
                    e.size,
                    format!("路径不合法：{err:#}"),
                ));
                skip.push(idx);
                continue;
            }
        };
        if !seen.insert(e.path.to_lowercase()) {
            results.push(FileReport::failed(
                e.path.clone(),
                e.size,
                "与清单中其他条目重名（大小写不敏感）".to_string(),
            ));
            skip.push(idx);
            continue;
        }
        let skip_this = !e.dir && manifest::skip_decision(&dest, e) == Skip::Same;
        if skip_this {
            skip.push(idx);
            results.push(FileReport::skipped(e.path.clone(), e.size));
        }
        plan.push(PlanItem {
            idx,
            entry: e.clone(),
            dest,
            skip: skip_this,
        });
    }

    // 3) 建目录（含空目录），建空文件
    for item in &plan {
        if item.entry.dir
            && let Err(e) = tokio::fs::create_dir_all(&item.dest).await {
                warnings.push(format!("无法创建目录 {}：{e}", item.dest.display()));
            }
    }
    for item in &plan {
        if item.entry.dir || item.skip || item.entry.size != 0 {
            continue;
        }
        match create_empty(&item.dest, &item.entry, cfg.fsync).await {
            Ok(()) => results.push(FileReport::ok(
                item.entry.path.clone(),
                0,
                Some(empty_hash()),
            )),
            Err(e) => results.push(FileReport::failed(
                item.entry.path.clone(),
                0,
                format!("{e:#}"),
            )),
        }
    }

    let todo: Vec<&PlanItem> = plan
        .iter()
        .filter(|i| !i.entry.dir && !i.skip && i.entry.size > 0)
        .collect();
    let todo_bytes: u64 = todo.iter().map(|i| i.entry.size).sum();
    let todo_files = todo.len();

    proto::write_control(
        stream,
        &Control::OfferReady {
            dest: dest_root.display().to_string(),
            skip: skip.clone(),
        },
    )
    .await?;

    em.log(format!(
        "开始接收 {todo_files} 个文件 / {}（跳过 {} 项）",
        util::fmt_bytes(todo_bytes),
        skip.len()
    ));
    em.send(Ev::Start {
        session: em.session(),
        dir: Dir::Recv,
        files: todo_files as u32,
        bytes: todo_bytes,
    });

    // 4) 收数据
    let mut cur: Option<CurFile> = None;
    let mut done_bytes = 0u64;
    let mut chunks = 0u64;
    let mut duplicates = 0u64;
    let mut hash_failures = 0u64;
    let mut file_index = 0usize;

    let outcome: Result<()> = async {
        loop {
            let frame = wait_frame(stream, ctl, chunk).await?;
            match frame {
                Frame::Chunk {
                    file,
                    off,
                    hash,
                    data,
                } => {
                    crate::trace!("收到块 文件#{file} 偏移 {off} 长度 {}", data.len());
                    let Some(item) = plan.iter().find(|p| p.idx == file) else {
                        bail!("收到未知文件下标 {file} 的数据块");
                    };
                    if item.skip || item.entry.dir {
                        bail!("收到已跳过条目的数据块（下标 {file}）");
                    }
                    if cur.as_ref().map(|c| c.idx) != Some(file) {
                        if let Some(c) = cur.take() {
                            bail!(
                                "文件 {} 未接收完整（{} / {} 字节）",
                                c.entry.path,
                                c.written,
                                c.entry.size
                            );
                        }
                        file_index = todo.iter().position(|p| p.idx == file).unwrap_or(0);
                        cur = Some(CurFile::open(file, item.entry.clone(), item.dest.clone()).await?);
                    }

                    let want = (item.entry.size - off).min(chunk as u64) as usize;
                    if data.len() != want {
                        bail!(
                            "数据块长度不符：文件 {} 偏移 {off} 期望 {want}，实际 {}",
                            item.entry.path,
                            data.len()
                        );
                    }
                    // 先校验，再写盘。
                    if blake3::hash(&data).as_bytes() != &hash {
                        hash_failures += 1;
                        proto::write_control(
                            stream,
                            &Control::Nack {
                                file,
                                off,
                                why: "块哈希不一致".into(),
                            },
                        )
                        .await?;
                        continue;
                    }

                    let c = cur.as_mut().expect("当前文件已打开");
                    if off == c.written {
                        c.write(&data).await?;
                        c.drain_pending().await?;
                        proto::write_control(
                            stream,
                            &Control::Ack {
                                file,
                                end: c.written,
                            },
                        )
                        .await?;
                        chunks += 1;
                        crate::trace!("发送 Ack 文件#{file} end={}", c.written);
                        em.send(Ev::Progress(ProgressEv {
                            session: em.session(),
                            file_index,
                            file_count: todo_files,
                            file_name: c.entry.path.clone(),
                            file_done: c.written,
                            file_size: c.entry.size,
                            total_done: done_bytes + c.written,
                            total_bytes: todo_bytes,
                            retransmits: duplicates,
                        }));
                        if c.written == c.entry.size {
                            let c = cur.take().expect("当前文件已打开");
                            let (rep, size) = c.finalize(cfg.fsync).await?;
                            let path = rep.path.clone();
                            crate::trace!("文件完成 {path}（{size} 字节）");
                            done_bytes += size;
                            // 把整文件哈希回给发送端做端到端确认。
                            proto::write_control(
                                stream,
                                &Control::FileDone {
                                    file,
                                    hash: rep.blake3.clone().unwrap_or_default(),
                                    bytes: size,
                                },
                            )
                            .await?;
                            results.push(rep);
                            em.send(Ev::FileDone {
                                session: em.session(),
                                path,
                                ok: true,
                                note: "已写入并校验".into(),
                            });
                        }
                    } else if off > c.written {
                        if c.pending.len() >= MAX_PENDING {
                            bail!("乱序缓冲溢出（文件 {}，偏移 {off}）", c.entry.path);
                        }
                        c.pending.insert(off, data);
                    } else {
                        duplicates += 1;
                        proto::write_control(
                            stream,
                            &Control::Ack {
                                file,
                                end: c.written,
                            },
                        )
                        .await?;
                    }
                }
                Frame::Control(Control::TransferDone { .. }) => {
                    if let Some(c) = cur.take() {
                        bail!(
                            "文件 {} 未接收完整（{} / {} 字节）",
                            c.entry.path,
                            c.written,
                            c.entry.size
                        );
                    }
                    break;
                }
                Frame::Control(Control::Cancel { reason }) => {
                    bail!("对方取消了传输：{reason}");
                }
                Frame::Control(Control::Error { message, .. }) => {
                    bail!("对方报告错误：{message}");
                }
                _ => {}
            }
        }
        Ok(())
    }
    .await;

    if let Some(c) = cur.take() {
        c.abandon().await;
    }
    for item in &todo {
        if !results.iter().any(|r| r.path == item.entry.path) {
            results.push(FileReport::failed(
                item.entry.path.clone(),
                item.entry.size,
                "未完成接收".to_string(),
            ));
        }
    }
    for w in &warnings {
        em.warn(w.clone());
    }

    let mut report = Report {
        tool: "lfcopy".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        direction: "receive".into(),
        started_at: report::now_string(),
        finished_at: String::new(),
        duration_ms: report::elapsed_ms(started),
        peer: peer.into(),
        peer_name: peer_name.into(),
        local_name: cfg.name.clone(),
        root,
        dest_root: Some(dest_root.display().to_string()),
        total_files,
        total_bytes,
        ok_files: 0,
        skipped_files: 0,
        failed_files: 0,
        transferred_bytes: 0,
        avg_mbps: 0.0,
        chunks,
        retransmits: duplicates,
        chunk_hash_failures: hash_failures,
        warnings,
        ok: false,
        files: results,
    };
    if let Err(e) = &outcome {
        report.warnings.push(format!("{e:#}"));
    }
    let report = report.finish();

    em.send(Ev::Report {
        session: em.session(),
        report: report.clone(),
    });
    let dir = cfg.report_dir.clone().unwrap_or_else(|| dest_root.clone());
    match report.save(&dir) {
        Ok(p) => em.log(format!("报告已保存：{}", p.display())),
        Err(e) => em.warn(format!("报告保存失败：{e:#}")),
    }
    if report.ok {
        em.phase(format!(
            "接收完成：{} 个文件，校验通过",
            report.ok_files + report.skipped_files
        ));
    } else {
        em.warn(format!("接收完成但有 {} 个文件失败", report.failed_files));
    }

    // 回传报告；失败也发，让对方知道发生了什么。
    if let Err(e) = proto::write_control(stream, &Control::Report { json: report.to_json() }).await {
        em.warn(format!("回传报告失败：{e:#}"));
    }
    outcome
}

struct CurFile {
    idx: u32,
    entry: FileEntry,
    dest: PathBuf,
    tmp: PathBuf,
    file: BufWriter<File>,
    hasher: blake3::Hasher,
    written: u64,
    pending: BTreeMap<u64, Vec<u8>>,
}

impl CurFile {
    async fn open(idx: u32, entry: FileEntry, dest: PathBuf) -> Result<Self> {
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("无法创建目录 {}", parent.display()))?;
        }
        let tmp = tmp_path(&dest);
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)
            .await
            .with_context(|| format!("无法创建临时文件 {}", tmp.display()))?;
        Ok(Self {
            idx,
            entry,
            dest,
            tmp,
            file: BufWriter::with_capacity(1024 * 1024, file),
            hasher: blake3::Hasher::new(),
            written: 0,
            pending: BTreeMap::new(),
        })
    }

    async fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .await
            .with_context(|| format!("写入失败：{}", self.dest.display()))?;
        self.hasher.update(data);
        self.written += data.len() as u64;
        Ok(())
    }

    async fn drain_pending(&mut self) -> Result<()> {
        while let Some(data) = self.pending.remove(&self.written) {
            self.write(&data).await?;
        }
        Ok(())
    }

    /// 刷盘、同步时间戳、重命名，返回（文件报告，字节数）。
    async fn finalize(mut self, fsync: bool) -> Result<(FileReport, u64)> {
        if self.written != self.entry.size {
            bail!(
                "文件 {} 未接收完整（{} / {} 字节）",
                self.entry.path,
                self.written,
                self.entry.size
            );
        }
        self.file.flush().await?;
        if fsync {
            self.file
                .get_ref()
                .sync_all()
                .await
                .with_context(|| format!("刷盘失败：{}", self.dest.display()))?;
        }
        let size = self.written;
        let hash = self.hasher.finalize().to_hex().to_string();
        drop(self.file);
        apply_mtime_path(&self.tmp, self.entry.mtime_ms);
        std::fs::rename(&self.tmp, &self.dest)
            .with_context(|| format!("重命名失败：{}", self.dest.display()))?;
        Ok((
            FileReport::ok(self.entry.path.clone(), size, Some(hash)),
            size,
        ))
    }

    /// 中断时放弃：删掉半成品临时文件，不动目标路径。
    async fn abandon(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.tmp);
    }
}

fn tmp_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.lfcopy-part"))
}

/// 按路径设置修改时间（Windows 需要写属性权限，所以用 write(true) 打开）。
fn apply_mtime_path(path: &Path, mtime_ms: i64) {
    if mtime_ms <= 0 {
        return;
    }
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms as u64);
    let times = std::fs::FileTimes::new().set_modified(t);
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = f.set_times(times);
    }
}

fn empty_hash() -> String {
    blake3::Hasher::new().finalize().to_hex().to_string()
}

async fn create_empty(dest: &Path, entry: &FileEntry, fsync: bool) -> Result<()> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = tmp_path(dest);
    let f = File::create(&tmp)
        .await
        .with_context(|| format!("无法创建 {}", tmp.display()))?;
    if fsync {
        f.sync_all().await?;
    }
    drop(f);
    apply_mtime_path(&tmp, entry.mtime_ms);
    std::fs::rename(&tmp, dest)
        .with_context(|| format!("重命名失败：{}", dest.display()))?;
    Ok(())
}
