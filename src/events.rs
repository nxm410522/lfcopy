//! 界面与网络任务之间的命令 / 事件通道。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::mpsc;

use crate::report::Report;

pub type SessionId = u64;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub fn next_session_id() -> SessionId {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

/// 界面 -> 会话任务。
#[derive(Debug, Clone)]
pub enum Cmd {
    /// 接收端同意建立连接。
    Accept,
    /// 接收端拒绝。
    Reject(String),
    /// 发送端：开始发送这些路径。
    Send(Vec<PathBuf>),
    /// 接收端：选择保存目录。
    SetDest(PathBuf),
    /// 中断当前传输。
    Cancel,
    /// 主动断开连接。
    Disconnect,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Send,
    Recv,
}

#[derive(Debug, Clone)]
pub struct ProgressEv {
    pub session: SessionId,
    pub file_index: usize,
    pub file_count: usize,
    pub file_name: String,
    pub file_done: u64,
    pub file_size: u64,
    pub total_done: u64,
    pub total_bytes: u64,
    pub retransmits: u64,
}

/// 会话任务 -> 界面。
// `Report` 变体较大，但事件数量少（每次传输一条），不做装箱以避免多余分配。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Ev {
    ListenStarted {
        port: u16,
    },
    ListenFailed {
        port: u16,
        err: String,
    },
    ListenStopped,
    /// 有人申请连入，等待用户同意。
    Incoming {
        session: SessionId,
        peer: String,
        name: String,
    },
    Connected {
        session: SessionId,
        peer: String,
        name: String,
    },
    ConnectFailed {
        session: SessionId,
        err: String,
    },
    /// 阶段提示（等待对方确认 / 正在扫描 / 正在校验 …）。
    Phase {
        session: SessionId,
        text: String,
    },
    Offer {
        session: SessionId,
        root: String,
        files: u32,
        bytes: u64,
    },
    Start {
        session: SessionId,
        dir: Dir,
        files: u32,
        bytes: u64,
    },
    Progress(ProgressEv),
    FileDone {
        session: SessionId,
        path: String,
        ok: bool,
        note: String,
    },
    Report {
        session: SessionId,
        report: Report,
    },
    Closed {
        session: SessionId,
        reason: String,
    },
    Log {
        text: String,
        error: bool,
    },
}

/// 会话控制端：GUI 模式下等待界面命令，自动模式下由预设策略驱动。
pub struct Ctl {
    rx: Option<mpsc::UnboundedReceiver<Cmd>>,
    auto_send: Option<Vec<PathBuf>>,
    auto_recv: Option<PathBuf>,
}

impl Ctl {
    pub fn gui(rx: mpsc::UnboundedReceiver<Cmd>) -> Self {
        Self {
            rx: Some(rx),
            auto_send: None,
            auto_recv: None,
        }
    }

    pub fn auto_send(paths: Vec<PathBuf>) -> Self {
        Self {
            rx: None,
            auto_send: Some(paths),
            auto_recv: None,
        }
    }

    pub fn auto_recv(dir: PathBuf) -> Self {
        Self {
            rx: None,
            auto_send: None,
            auto_recv: Some(dir),
        }
    }

    pub fn auto_paths(&self) -> Option<&[PathBuf]> {
        self.auto_send.as_deref()
    }

    pub fn auto_dir(&self) -> Option<&PathBuf> {
        self.auto_recv.as_ref()
    }

    pub fn is_auto(&self) -> bool {
        self.rx.is_none()
    }

    pub async fn next(&mut self) -> Option<Cmd> {
        match self.rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    pub fn poll(&mut self) -> Option<Cmd> {
        match self.rx.as_mut() {
            Some(rx) => rx.try_recv().ok(),
            None => None,
        }
    }
}

/// 会话内统一的事件发送封装，通道被关闭时静默丢弃（界面已退出）。
#[derive(Clone)]
pub struct Emitter {
    tx: mpsc::UnboundedSender<Ev>,
    session: SessionId,
}

impl Emitter {
    pub fn new(tx: mpsc::UnboundedSender<Ev>, session: SessionId) -> Self {
        Self { tx, session }
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    pub fn send(&self, ev: Ev) {
        let _ = self.tx.send(ev);
    }

    pub fn log(&self, text: impl Into<String>) {
        self.send(Ev::Log {
            text: text.into(),
            error: false,
        });
    }

    pub fn warn(&self, text: impl Into<String>) {
        self.send(Ev::Log {
            text: text.into(),
            error: true,
        });
    }

    pub fn phase(&self, text: impl Into<String>) {
        self.send(Ev::Phase {
            session: self.session,
            text: text.into(),
        });
    }

    pub fn closed(&self, reason: impl Into<String>) {
        self.send(Ev::Closed {
            session: self.session,
            reason: reason.into(),
        });
    }
}
