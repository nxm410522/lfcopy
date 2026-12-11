//! 网络服务：Tokio 运行时、监听任务、会话注册表。
//!
//! 界面与网络之间只通过两条通道交互：
//! 界面 -> `Cmd`（同意/拒绝/发送/选目录/取消），网络 -> `Ev`（进度/报告/日志）。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};

use crate::events::{next_session_id, Cmd, Ctl, Emitter, Ev, SessionId};
use crate::receiver::{self, RecvCfg};
use crate::sender::{self, SendCfg};

/// 运行参数（界面可直接修改）。
#[derive(Clone, Debug)]
pub struct Settings {
    pub name: String,
    pub chunk: usize,
    pub window: usize,
    pub fsync: bool,
    pub report_dir: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            name: crate::util::host_name(),
            chunk: 4 * 1024 * 1024,
            window: 8,
            fsync: true,
            report_dir: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }
    }
}

struct ListenHandle {
    stop: UnboundedSender<()>,
}

pub struct Net {
    pub rt: Runtime,
    ev_tx: UnboundedSender<Ev>,
    ev_rx: UnboundedReceiver<Ev>,
    registry: Arc<Mutex<HashMap<SessionId, UnboundedSender<Cmd>>>>,
    listen: Option<ListenHandle>,
}

impl Net {
    pub fn new() -> Result<Self> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("lfcopy-net")
            .enable_all()
            .build()
            .context("创建 Tokio 运行时失败")?;
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        Ok(Self {
            rt,
            ev_tx,
            ev_rx,
            registry: Arc::new(Mutex::new(HashMap::new())),
            listen: None,
        })
    }

    pub fn events(&mut self) -> &mut UnboundedReceiver<Ev> {
        &mut self.ev_rx
    }

    /// 开始监听。绑定失败会通过 `Ev::ListenFailed` 通知界面。
    pub fn start_listen(&mut self, port: u16, settings: Settings) {
        if self.listen.is_some() {
            return;
        }
        let (stop_tx, mut stop_rx) = mpsc::unbounded_channel::<()>();
        let ev_tx = self.ev_tx.clone();
        let registry = self.registry.clone();

        self.rt.spawn(async move {
            let listener = match TcpListener::bind(("0.0.0.0", port)).await {
                Ok(l) => l,
                Err(e) => {
                    let _ = ev_tx.send(Ev::ListenFailed {
                        port,
                        err: e.to_string(),
                    });
                    return;
                }
            };
            let _ = ev_tx.send(Ev::ListenStarted { port });
            loop {
                tokio::select! {
                    _ = stop_rx.recv() => {
                        let _ = ev_tx.send(Ev::ListenStopped);
                        break;
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, addr)) => {
                                spawn_incoming(
                                    stream,
                                    addr.to_string(),
                                    settings.clone(),
                                    ev_tx.clone(),
                                    registry.clone(),
                                );
                            }
                            Err(e) => {
                                let _ = ev_tx.send(Ev::Log {
                                    text: format!("accept 失败：{e}"),
                                    error: true,
                                });
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                        }
                    }
                }
            }
        });
        self.listen = Some(ListenHandle { stop: stop_tx });
    }

    pub fn stop_listen(&mut self) {
        if let Some(h) = self.listen.take() {
            let _ = h.stop.send(());
        }
    }

    /// 主动连接对端（本端作为发送方）。
    pub fn connect(&mut self, peer: SocketAddr, settings: Settings) -> SessionId {
        let id = next_session_id();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        self.registry.lock().unwrap().insert(id, cmd_tx);
        let ev_tx = self.ev_tx.clone();
        let registry = self.registry.clone();
        let em = Emitter::new(ev_tx.clone(), id);
        let cfg = SendCfg {
            name: settings.name.clone(),
            chunk: settings.chunk,
            window: settings.window,
            report_dir: settings.report_dir.clone(),
        };
        let peer_str = peer.to_string();

        self.rt.spawn(async move {
            let stream = match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                TcpStream::connect(peer),
            )
            .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    let _ = ev_tx.send(Ev::ConnectFailed {
                        session: id,
                        err: format!("无法连接 {peer_str}：{e}"),
                    });
                    registry.lock().unwrap().remove(&id);
                    return;
                }
                Err(_) => {
                    let _ = ev_tx.send(Ev::ConnectFailed {
                        session: id,
                        err: format!("连接 {peer_str} 超时"),
                    });
                    registry.lock().unwrap().remove(&id);
                    return;
                }
            };
            if let Err(e) = sender::run(stream, peer_str.clone(), cfg, Ctl::gui(cmd_rx), em.clone()).await {
                em.warn(format!("{e:#}"));
            }
            em.closed("连接已结束");
            registry.lock().unwrap().remove(&id);
        });
        id
    }

    pub fn send_cmd(&self, session: SessionId, cmd: Cmd) -> bool {
        let guard = self.registry.lock().unwrap();
        match guard.get(&session) {
            Some(tx) => tx.send(cmd).is_ok(),
            None => false,
        }
    }

    pub fn disconnect(&mut self, session: SessionId) {
        self.send_cmd(session, Cmd::Disconnect);
    }
}

fn spawn_incoming(
    stream: TcpStream,
    peer: String,
    settings: Settings,
    ev_tx: UnboundedSender<Ev>,
    registry: Arc<Mutex<HashMap<SessionId, UnboundedSender<Cmd>>>>,
) {
    let id = next_session_id();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    registry.lock().unwrap().insert(id, cmd_tx);
    let em = Emitter::new(ev_tx, id);
    let cfg = RecvCfg {
        name: settings.name.clone(),
        fsync: settings.fsync,
        report_dir: None,
    };
    tokio::spawn(async move {
        if let Err(e) = receiver::run(stream, peer, cfg, Ctl::gui(cmd_rx), em.clone()).await {
            em.warn(format!("{e:#}"));
        }
        em.closed("会话已结束");
        registry.lock().unwrap().remove(&id);
    });
}
