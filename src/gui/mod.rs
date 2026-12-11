//! egui 界面：连接、选择文件、发送、接收确认、进度与校验报告。

mod browser;
mod fonts;

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::events::{Cmd, Dir, Ev, ProgressEv, SessionId};
use crate::net::{Net, Settings};
use crate::report::Report;
#[cfg(debug_assertions)]
use crate::report::FileReport;
use crate::util;
use browser::Browser;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Conn {
    Idle,
    Connecting,
    Connected,
}

struct LogLine {
    at: String,
    text: String,
    error: bool,
}

struct Incoming {
    session: SessionId,
    peer: String,
    name: String,
}

struct DestReq {
    session: SessionId,
    root: String,
    files: u32,
    bytes: u64,
}

struct Xfer {
    session: SessionId,
    dir: Dir,
    files: u32,
    bytes: u64,
    done: u64,
    file_name: String,
    file_done: u64,
    file_size: u64,
    file_index: usize,
    file_count: usize,
    retransmits: u64,
    files_done: u32,
    started: Instant,
    last_at: Instant,
    last_done: u64,
    speed: f64,
    finished: bool,
}

impl Xfer {
    fn new(session: SessionId, dir: Dir, files: u32, bytes: u64) -> Self {
        let now = Instant::now();
        Self {
            session,
            dir,
            files,
            bytes,
            done: 0,
            file_name: String::new(),
            file_done: 0,
            file_size: 0,
            file_index: 0,
            file_count: files as usize,
            retransmits: 0,
            files_done: 0,
            started: now,
            last_at: now,
            last_done: 0,
            speed: 0.0,
            finished: false,
        }
    }

    fn update(&mut self, p: &ProgressEv) {
        self.done = p.total_done;
        if self.bytes == 0 && p.total_bytes > 0 {
            self.bytes = p.total_bytes;
        }
        self.file_name = p.file_name.clone();
        self.file_done = p.file_done;
        self.file_size = p.file_size;
        self.file_index = p.file_index;
        self.file_count = p.file_count;
        self.retransmits = p.retransmits;
        let now = Instant::now();
        let dt = now.duration_since(self.last_at).as_secs_f64();
        if dt >= 0.2 {
            let inst = (p.total_done.saturating_sub(self.last_done)) as f64 / dt;
            self.speed = if self.speed <= 0.0 {
                inst
            } else {
                self.speed * 0.65 + inst * 0.35
            };
            self.last_at = now;
            self.last_done = p.total_done;
        }
    }

    fn percent(&self) -> f32 {
        if self.bytes == 0 {
            if self.finished { 1.0 } else { 0.0 }
        } else {
            (self.done as f64 / self.bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

pub struct App {
    net: Net,
    settings: Settings,

    listen_port: String,
    listening: bool,

    peer_ip: String,
    peer_port: String,
    conn: Conn,
    out_session: Option<SessionId>,
    peer_label: String,

    sending: bool,
    browser: Browser,

    incoming: VecDeque<Incoming>,
    dest_reqs: VecDeque<DestReq>,
    dest_browser: Option<Browser>,
    last_dest: PathBuf,

    xfer: Option<Xfer>,
    phase: String,

    report: Option<Report>,
    show_report: bool,

    log: VecDeque<LogLine>,

    screenshot: Option<PathBuf>,
    frames: u64,
    font_note: String,
    toast: Option<(String, bool, Instant)>,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        net: Net,
        screenshot: Option<PathBuf>,
        initial: AppInit,
    ) -> Self {
        let font_note = fonts::install(&cc.egui_ctx).unwrap_or_else(|| "未找到中文字体".into());
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        cc.egui_ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
            style.spacing.button_padding = egui::vec2(10.0, 5.0);
        });

        let mut app = Self {
            net,
            settings: Settings::default(),
            listen_port: initial.port.to_string(),
            listening: false,
            peer_ip: initial.peer.clone().unwrap_or_else(|| "127.0.0.1".into()),
            peer_port: initial.port.to_string(),
            conn: Conn::Idle,
            out_session: None,
            peer_label: String::new(),
            sending: false,
            browser: Browser::new(browser::Mode::Source, util::home_dir()),
            incoming: VecDeque::new(),
            dest_reqs: VecDeque::new(),
            dest_browser: None,
            last_dest: util::home_dir(),
            xfer: None,
            phase: "未连接".into(),
            report: None,
            show_report: false,
            log: VecDeque::new(),
            screenshot,
            frames: 0,
            font_note,
            toast: None,
        };
        app.settings.chunk = initial.chunk;
        app.settings.window = initial.window;
        app.settings.fsync = initial.fsync;
        app.log("就绪");
        if initial.listen {
            app.net.start_listen(initial.port, app.settings.clone());
            app.listening = true;
            app.listen_port = initial.port.to_string();
        }
        if let Some(peer) = initial.peer {
            app.peer_ip = peer;
            app.try_connect();
        }
        #[cfg(debug_assertions)]
        if let Some(state) = initial.demo.as_deref() {
            app.seed_demo(state);
        }
        app
    }

    fn settings(&self) -> Settings {
        self.settings.clone()
    }

    fn log(&mut self, text: impl Into<String>) {
        self.log_at(text, false);
    }

    fn log_err(&mut self, text: impl Into<String>) {
        self.log_at(text, true);
    }

    fn log_at(&mut self, text: impl Into<String>, error: bool) {
        self.log.push_back(LogLine {
            at: chrono::Local::now().format("%H:%M:%S").to_string(),
            text: text.into(),
            error,
        });
        while self.log.len() > 800 {
            self.log.pop_front();
        }
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some((text.into(), error, Instant::now()));
    }

    fn try_connect(&mut self) {
        let ip: IpAddr = match self.peer_ip.trim().parse() {
            Ok(v) => v,
            Err(_) => {
                self.toast("对端 IP 格式不正确", true);
                return;
            }
        };
        let port: u16 = match self.peer_port.trim().parse() {
            Ok(v) => v,
            Err(_) => {
                self.toast("端口格式不正确", true);
                return;
            }
        };
        let addr = SocketAddr::new(ip, port);
        let id = self.net.connect(addr, self.settings());
        self.out_session = Some(id);
        self.conn = Conn::Connecting;
        self.peer_label = addr.to_string();
        self.report = None;
        self.show_report = false;
        self.log(format!("正在连接 {addr} …"));
    }

    fn is_connected(&self) -> bool {
        self.conn == Conn::Connected && self.out_session.is_some()
    }

    /// 仅调试构建：为截图预置界面状态。
    #[cfg(debug_assertions)]
    fn seed_demo(&mut self, state: &str) {
        let fake = 9_001;
        self.conn = Conn::Connected;
        self.out_session = Some(fake);
        self.peer_label = "DESKTOP-7F3K（192.168.1.42:51820）".into();
        self.phase = "传输中".into();
        match state {
            "incoming" => {
                self.incoming.push_back(Incoming {
                    session: fake,
                    peer: "192.168.1.42:51820".into(),
                    name: "DESKTOP-7F3K".into(),
                });
            }
            "dest" => {
                self.dest_reqs.push_back(DestReq {
                    session: fake,
                    root: "photos".into(),
                    files: 1284,
                    bytes: 8_412_345_678,
                });
                self.dest_browser = Some(Browser::new(browser::Mode::Dir, util::home_dir()));
            }
            "progress" => {
                self.browser.selected.insert(PathBuf::from(r"C:\data\backup"));
                self.browser.selected_bytes = 8_412_345_678;
                self.sending = true;
                let mut x = Xfer::new(fake, Dir::Send, 1284, 8_412_345_678);
                x.update(&ProgressEv {
                    session: fake,
                    file_index: 217,
                    file_count: 1284,
                    file_name: "backup/2026-12-10/数据库快照.tar.zst".into(),
                    file_done: 1_612_345_678,
                    file_size: 3_221_225_472,
                    total_done: 3_004_000_000,
                    total_bytes: 8_412_345_678,
                    retransmits: 3,
                });
                x.files_done = 216;
                x.speed = 213.7 * 1024.0 * 1024.0;
                self.xfer = Some(x);
                self.log("✔ backup/2026-12-10/配置.json（块校验通过）");
                self.log("对端块校验失败，重传偏移 4194304（块哈希不一致）");
            }
            "report" => {
                let mut r = Report {
                    tool: "lfcopy".into(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    direction: "receive".into(),
                    started_at: "2026-12-10 09:41:02".into(),
                    finished_at: String::new(),
                    duration_ms: 41_912,
                    peer: "192.168.1.42:51820".into(),
                    peer_name: "DESKTOP-7F3K".into(),
                    local_name: util::host_name(),
                    root: "photos".into(),
                    dest_root: Some(r"D:\backup".into()),
                    total_files: 1284,
                    total_bytes: 8_412_345_678,
                    ok_files: 0,
                    skipped_files: 0,
                    failed_files: 0,
                    transferred_bytes: 0,
                    avg_mbps: 0.0,
                    chunks: 2005,
                    retransmits: 1,
                    chunk_hash_failures: 1,
                    warnings: vec![],
                    ok: false,
                    files: vec![
                        FileReport::ok("photos/IMG_0001.jpg", 3_120_004, Some("a1b2".into())),
                        FileReport::ok("photos/IMG_0002.jpg", 2_980_112, Some("c3d4".into())),
                        FileReport::failed("photos/IMG_0003.jpg", 3_004_551, "整文件校验不一致"),
                    ],
                };
                r.ok_files = 2;
                r.failed_files = 1;
                r.transferred_bytes = 8_409_341_127;
                r.avg_mbps = 200.4;
                r.finished_at = "2026-12-10 09:41:44".into();
                r.ok = false;
                self.report = Some(r);
                self.show_report = true;
            }
            _ => {}
        }
    }

    fn drain_events(&mut self) {
        while let Ok(ev) = self.net.events().try_recv() {
            self.apply(ev);
        }
    }

    fn apply(&mut self, ev: Ev) {
        match ev {
            Ev::ListenStarted { port } => {
                self.listening = true;
                self.listen_port = port.to_string();
                self.log(format!("正在监听 0.0.0.0:{port}（本机 {}）", util::local_ipv4()));
            }
            Ev::ListenFailed { port, err } => {
                self.listening = false;
                let msg = format!("无法监听端口 {port}：{err}");
                self.log_err(msg.clone());
                self.toast(msg, true);
            }
            Ev::ListenStopped => {
                self.listening = false;
                self.log("已停止监听");
            }
            Ev::Incoming {
                session,
                peer,
                name,
            } => {
                self.log(format!("{name}（{peer}）申请连接"));
                self.incoming.push_back(Incoming {
                    session,
                    peer,
                    name,
                });
            }
            Ev::Connected {
                session,
                peer,
                name,
            } => {
                self.log(format!("已连接 {name}（{peer}）"));
                if self.out_session == Some(session) {
                    self.conn = Conn::Connected;
                    self.peer_label = format!("{name}（{peer}）");
                }
            }
            Ev::ConnectFailed { session, err } => {
                if self.out_session == Some(session) {
                    self.out_session = None;
                    self.conn = Conn::Idle;
                }
                self.log_err(err.clone());
                self.toast(err, true);
            }
            Ev::Phase { session, text } => {
                if self.is_active(session) {
                    self.phase = text.clone();
                }
                self.log(text);
            }
            Ev::Offer {
                session,
                root,
                files,
                bytes,
            } => {
                self.log(format!(
                    "收到发送请求：{root}，{files} 个文件 / {}",
                    util::fmt_bytes(bytes)
                ));
                self.dest_reqs.push_back(DestReq {
                    session,
                    root: root.clone(),
                    files,
                    bytes,
                });
                if self.dest_browser.is_none() {
                    self.dest_browser = Some(Browser::new(
                        browser::Mode::Dir,
                        self.last_dest.clone(),
                    ));
                }
            }
            Ev::Start {
                session,
                dir,
                files,
                bytes,
            } => {
                self.log(format!(
                    "{}开始：{files} 个文件 / {}",
                    if dir == Dir::Send { "发送" } else { "接收" },
                    util::fmt_bytes(bytes)
                ));
                self.xfer = Some(Xfer::new(session, dir, files, bytes));
            }
            Ev::Progress(p) => {
                if let Some(x) = self.xfer.as_mut()
                    && x.session == p.session {
                        x.update(&p);
                    }
            }
            Ev::FileDone {
                session,
                path,
                ok,
                note,
            } => {
                if let Some(x) = self.xfer.as_mut()
                    && ok && x.session == session {
                        x.files_done += 1;
                    }
                if ok {
                    self.log(format!("✔ {path}（{note}）"));
                } else {
                    self.log_err(format!("✘ {path}：{note}"));
                }
            }
            Ev::Report { session, report } => {
                self.log(if report.ok {
                    format!("校验完成：{} 个文件全部通过", report.ok_files)
                } else {
                    format!("校验完成：{} 个文件失败", report.failed_files)
                });
                for line in report.summary() {
                    self.log(line);
                }
                if let Some(x) = self.xfer.as_mut()
                    && x.session == session {
                        x.finished = true;
                        x.done = x.bytes;
                        x.speed = 0.0;
                    }
                if self.out_session == Some(session) {
                    self.sending = false;
                }
                self.report = Some(report);
                self.show_report = true;
            }
            Ev::Closed { session, reason } => {
                self.log(format!("会话结束：{reason}"));
                if self.out_session == Some(session) {
                    self.out_session = None;
                    self.conn = Conn::Idle;
                    self.sending = false;
                }
                self.incoming.retain(|i| i.session != session);
                let had_dest = self.dest_reqs.iter().any(|d| d.session == session);
                self.dest_reqs.retain(|d| d.session != session);
                if had_dest {
                    self.dest_browser = if self.dest_reqs.is_empty() {
                        None
                    } else {
                        Some(Browser::new(browser::Mode::Dir, self.last_dest.clone()))
                    };
                }
                if self.xfer.as_ref().map(|x| x.session) == Some(session)
                    && let Some(x) = self.xfer.as_mut() {
                        x.finished = true;
                    }
            }
            Ev::Log { text, error } => {
                if error {
                    self.log_err(text);
                } else {
                    self.log(text);
                }
            }
        }
    }

    fn is_active(&self, session: SessionId) -> bool {
        self.out_session == Some(session)
            || self.xfer.as_ref().map(|x| x.session) == Some(session)
            || self.dest_reqs.iter().any(|d| d.session == session)
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("LFCopy");
            ui.label(egui::RichText::new("局域网高速文件拷贝 · 分块校验").weak());
            ui.separator();
            ui.label("监听端口");
            ui.add(egui::TextEdit::singleline(&mut self.listen_port).desired_width(64.0));
            if self.listening {
                if ui.button("停止监听").clicked() {
                    self.net.stop_listen();
                }
                ui.label(
                    egui::RichText::new(format!("● 监听中 · {}", util::local_ipv4()))
                        .color(egui::Color32::from_rgb(90, 200, 120)),
                );
            } else if ui.button("开始监听").clicked() {
                match self.listen_port.trim().parse::<u16>() {
                    Ok(p) => {
                        self.net.start_listen(p, self.settings());
                        self.listening = true;
                    }
                    Err(_) => {
                        self.toast("监听端口不正确", true);
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("字体：{}", self.font_note)).weak().small());
            });
        });
    }

    fn left_panel(&mut self, ui: &mut egui::Ui) {
        // 固定最小宽度，避免面板随内容（例如进度条）忽宽忽窄。
        ui.set_min_width(318.0);
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.add_space(4.0);
            ui.group(|ui| {
                // 让分组框撑满面板宽度，避免每个框宽窄不一。
                ui.set_min_width(ui.available_width());
                ui.label(egui::RichText::new("连接").strong());
                ui.horizontal(|ui| {
                    ui.label("对端 IP");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.peer_ip)
                            .desired_width(130.0)
                            .hint_text("192.168.1.10"),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("端口");
                    ui.add(egui::TextEdit::singleline(&mut self.peer_port).desired_width(64.0));
                });
                ui.horizontal(|ui| {
                    let can_connect = self.conn == Conn::Idle;
                    if ui
                        .add_enabled(can_connect, egui::Button::new("连接"))
                        .clicked()
                    {
                        self.try_connect();
                    }
                    let can_disconnect = self.conn != Conn::Idle;
                    if ui
                        .add_enabled(can_disconnect, egui::Button::new("断开"))
                        .clicked()
                        && let Some(s) = self.out_session {
                            self.net.disconnect(s);
                        }
                });
                let (text, color) = match self.conn {
                    Conn::Idle => ("● 未连接".to_string(), egui::Color32::GRAY),
                    Conn::Connecting => (
                        format!("● 正在连接 {} …", self.peer_label),
                        egui::Color32::from_rgb(220, 180, 80),
                    ),
                    Conn::Connected => (
                        format!("● 已连接 {}", self.peer_label),
                        egui::Color32::from_rgb(90, 200, 120),
                    ),
                };
                ui.label(egui::RichText::new(text).color(color));
            });

            ui.add_space(4.0);
            ui.group(|ui| {
                ui.set_min_width(ui.available_width());
                ui.label(egui::RichText::new("发送").strong());
                let n = self.browser.selected.len();
                ui.label(format!(
                    "已选 {n} 项 / {}",
                    util::fmt_bytes(self.browser.selected_bytes)
                ));
                ui.horizontal(|ui| {
                    // 需求：连接成功前发送按钮保持灰色不可用。
                    let can_send = self.is_connected() && n > 0 && !self.sending;
                    if ui
                        .add_enabled(can_send, egui::Button::new("发送"))
                        .on_hover_text("向对端发送所选文件/文件夹")
                        .clicked()
                        && let Some(s) = self.out_session {
                            let paths: Vec<PathBuf> = self.browser.selected.iter().cloned().collect();
                            self.net.send_cmd(s, Cmd::Send(paths));
                            self.sending = true;
                            self.report = None;
                            self.show_report = false;
                            self.log("已提交发送任务");
                        }
                    let can_cancel = self.sending || self.xfer.as_ref().is_some_and(|x| !x.finished);
                    if ui
                        .add_enabled(can_cancel, egui::Button::new("取消"))
                        .clicked()
                    {
                        if let Some(x) = &self.xfer {
                            self.net.send_cmd(x.session, Cmd::Cancel);
                        } else if let Some(s) = self.out_session {
                            self.net.send_cmd(s, Cmd::Cancel);
                        }
                    }
                });
                if !self.is_connected() && n > 0 {
                    ui.label(
                        egui::RichText::new("先连接对端，发送按钮才会激活")
                            .weak()
                            .small(),
                    );
                }
            });

            ui.add_space(4.0);
            if let Some(x) = &self.xfer {
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(egui::RichText::new("传输").strong());
                    let dir = if x.dir == Dir::Send { "发送" } else { "接收" };
                    ui.label(format!(
                        "{dir} · 文件 {}/{}，{}",
                        x.files_done.min(x.files),
                        x.files,
                        util::fmt_speed(x.speed)
                    ));
                    ui.add(
                        egui::ProgressBar::new(x.percent())
                            .show_percentage()
                            .desired_width(f32::INFINITY)
                            .text(format!(
                                "{} / {}",
                                util::fmt_bytes(x.done),
                                util::fmt_bytes(x.bytes)
                            )),
                    );
                    if !x.file_name.is_empty() && !x.finished {
                        ui.label(
                            egui::RichText::new(&x.file_name)
                                .small()
                                .color(egui::Color32::LIGHT_GRAY),
                        );
                        let fp = if x.file_size > 0 {
                            x.file_done as f32 / x.file_size as f32
                        } else {
                            0.0
                        };
                        ui.add(
                            egui::ProgressBar::new(fp)
                                .desired_width(f32::INFINITY)
                                .text(format!(
                                    "{} / {}",
                                    util::fmt_bytes(x.file_done),
                                    util::fmt_bytes(x.file_size)
                                )),
                        );
                    }
                    ui.horizontal(|ui| {
                        if let Some(eta) = util::eta(
                            x.done,
                            x.bytes,
                            x.started.elapsed(),
                        ) {
                            ui.label(
                                egui::RichText::new(format!("剩余约 {}", util::fmt_duration(eta)))
                                    .small(),
                            );
                        }
                        if x.retransmits > 0 {
                            ui.label(
                                egui::RichText::new(format!("重传 {}", x.retransmits))
                                    .small()
                                    .color(egui::Color32::from_rgb(220, 180, 80)),
                            );
                        }
                    });
                });
            }

            ui.add_space(4.0);
            ui.label(egui::RichText::new(&self.phase).weak().small());
            if !self.incoming.is_empty() {
                ui.label(
                    egui::RichText::new(format!("{} 个连接请求待处理", self.incoming.len()))
                        .color(egui::Color32::from_rgb(220, 180, 80)),
                );
            }
            egui::CollapsingHeader::new("参数").show(ui, |ui| {
                let mut mib = self.settings.chunk / (1024 * 1024);
                if ui
                    .add(egui::Slider::new(&mut mib, 1..=16).text("块大小 (MiB)"))
                    .changed()
                {
                    self.settings.chunk = mib * 1024 * 1024;
                }
                ui.add(egui::Slider::new(&mut self.settings.window, 1..=32).text("窗口 (块)"));
                ui.checkbox(&mut self.settings.fsync, "完成后刷盘 (fsync)");
                ui.label(
                    egui::RichText::new("块大小与窗口在下次连接/会话生效")
                        .small()
                        .weak(),
                );
            });
        });
    }

    fn bottom_log(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("日志").strong());
            if ui.small_button("清空").clicked() {
                self.log.clear();
            }
        });
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .max_height(150.0)
            .show(ui, |ui| {
                for line in &self.log {
                    let color = if line.error {
                        egui::Color32::from_rgb(230, 120, 120)
                    } else {
                        egui::Color32::LIGHT_GRAY
                    };
                    ui.label(
                        egui::RichText::new(format!("{}  {}", line.at, line.text))
                            .color(color)
                            .small(),
                    );
                }
            });
    }

    fn modals(&mut self, ctx: &egui::Context) {
        // 1) 连接请求
        let next_incoming = self
            .incoming
            .front()
            .map(|r| (r.session, r.peer.clone(), r.name.clone()));
        if let Some((session, peer, name)) = next_incoming {
            let mut decide: Option<bool> = None;
            egui::Modal::new(egui::Id::unique("incoming-confirm")).show(ctx, |ui| {
                ui.set_width(420.0);
                ui.heading("连接请求");
                ui.add_space(6.0);
                ui.label(format!("{name}（{peer}）请求连接到本机。"));
                ui.label(
                    egui::RichText::new("同意后对方即可发送文件。")
                        .weak()
                        .small(),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui.button("同意").clicked() {
                        decide = Some(true);
                    }
                    if ui.button("拒绝").clicked() {
                        decide = Some(false);
                    }
                });
            });
            if let Some(ok) = decide {
                self.incoming.pop_front();
                if ok {
                    self.net.send_cmd(session, Cmd::Accept);
                    self.log(format!("已同意 {name}（{peer}）连接"));
                } else {
                    self.net.send_cmd(session, Cmd::Reject("对方拒绝".into()));
                    self.log(format!("已拒绝 {name}（{peer}）连接"));
                }
            }
            return;
        }

        // 2) 选择保存目录（多个请求排队，逐个处理）
        let dest_info = self
            .dest_reqs
            .front()
            .map(|r| (r.session, r.root.clone(), r.files, r.bytes));
        if let Some((session, root, files, bytes)) = dest_info {
            let mut browser = self.dest_browser.take();
            let mut confirm: Option<PathBuf> = None;
            let mut cancel = false;
            egui::Modal::new(egui::Id::unique("dest-pick")).show(ctx, |ui| {
                ui.set_width(760.0);
                ui.heading("选择保存目录");
                let extra = self.dest_reqs.len().saturating_sub(1);
                ui.label(format!(
                    "对方要发送「{root}」：{files} 个文件，共 {}{}",
                    util::fmt_bytes(bytes),
                    if extra > 0 {
                        format!("（另有 {extra} 个请求排队）")
                    } else {
                        String::new()
                    }
                ));
                ui.add_space(6.0);
                // 给浏览器一个确定高度，避免模态窗口被内容撑出屏幕。
                ui.allocate_ui(egui::vec2(ui.available_width(), 430.0), |ui| {
                    if let Some(b) = browser.as_mut()
                        && let Some(dir) = b.ui(ui) {
                            confirm = Some(dir);
                        }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("取消接收").clicked() {
                        cancel = true;
                    }
                });
                ui.label(
                    egui::RichText::new("提示：进入目标文件夹后点「选择此目录」确认")
                        .weak()
                        .small(),
                );
            });
            if let Some(b) = browser.as_ref() {
                self.last_dest = b.cwd.clone();
            }
            self.dest_browser = browser;
            if let Some(dir) = confirm {
                self.last_dest = dir.clone();
                self.net.send_cmd(session, Cmd::SetDest(dir.clone()));
                self.log(format!("保存目录：{}", dir.display()));
                self.dest_reqs.pop_front();
                self.dest_browser = if self.dest_reqs.is_empty() {
                    None
                } else {
                    Some(Browser::new(browser::Mode::Dir, self.last_dest.clone()))
                };
            } else if cancel {
                self.net.send_cmd(session, Cmd::Cancel);
                self.dest_reqs.pop_front();
                self.dest_browser = if self.dest_reqs.is_empty() {
                    None
                } else {
                    Some(Browser::new(browser::Mode::Dir, self.last_dest.clone()))
                };
            }
            return;
        }

        // 3) 校验报告
        if self.show_report
            && let Some(report) = self.report.clone() {
                let mut close = false;
                let mut save = false;
                let mut json = report.to_json();
                egui::Modal::new(egui::Id::unique("report")).show(ctx, |ui| {
                    ui.set_width(720.0);
                    ui.heading(if report.ok {
                        "传输完成 · 校验通过"
                    } else {
                        "传输完成 · 存在失败项"
                    });
                    ui.add_space(6.0);
                    for line in report.summary() {
                        ui.label(line);
                    }
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new("完整 JSON 报告").show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut json)
                                        .desired_width(f32::INFINITY)
                                        .font(egui::TextStyle::Monospace),
                                );
                            });
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存报告到文件").clicked() {
                            save = true;
                        }
                        if ui.button("关闭").clicked() {
                            close = true;
                        }
                    });
                });
                if save {
                    let dir = self.settings.report_dir.clone();
                    match report.save(&dir) {
                        Ok(p) => self.toast(format!("报告已保存：{}", p.display()), false),
                        Err(e) => self.toast(format!("保存失败：{e:#}"), true),
                    }
                }
                if close {
                    self.show_report = false;
                }
            }
    }
}

pub struct AppInit {
    pub listen: bool,
    pub port: u16,
    pub peer: Option<String>,
    pub chunk: usize,
    pub window: usize,
    pub fsync: bool,
    /// 仅调试构建使用：预置某个界面状态，便于截图检查。
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    pub demo: Option<String>,
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.frames += 1;
        self.drain_events();

        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("bottom").show(ui, |ui| self.bottom_log(ui));
        egui::Panel::left("left")
            .exact_size(340.0)
            .show(ui, |ui| self.left_panel(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("本地文件").strong());
                ui.label(
                    egui::RichText::new("勾选要发送的文件或文件夹")
                        .weak()
                        .small(),
                );
            });
            self.browser.ui(ui);
        });

        self.modals(&ctx);

        if let Some((text, error, at)) = &self.toast
            && at.elapsed() < Duration::from_secs(6) {
                let color = if *error {
                    egui::Color32::from_rgb(120, 40, 40)
                } else {
                    egui::Color32::from_rgb(40, 90, 60)
                };
                egui::Area::new(egui::Id::unique("toast"))
                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -24.0))
                    .show(&ctx, |ui| {
                        egui::Frame::new()
                            .fill(color)
                            .inner_margin(10.0)
                            .corner_radius(6.0)
                            .show(ui, |ui| {
                                ui.label(egui::RichText::new(text).color(egui::Color32::WHITE));
                            });
                    });
                ctx.request_repaint_after(Duration::from_millis(200));
            }

        // 有活动任务时保持刷新，保证进度条平滑。
        if self.sending || self.xfer.as_ref().is_some_and(|x| !x.finished) || !self.incoming.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        // `--screenshot` 自检：渲染两帧后截图并退出。
        if let Some(path) = self.screenshot.clone() {
            if self.frames == 2 {
                let p = path.clone();
                ctx.request_screenshot(move |image| {
                    if let Err(e) = save_png(&image, &p) {
                        eprintln!("lfcopy: 截图保存失败：{e}");
                    }
                });
            }
            if self.frames >= 6 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ctx.request_repaint();
        }
    }
}

fn save_png(image: &egui::ColorImage, path: &std::path::Path) -> anyhow::Result<()> {
    let [w, h] = image.resolution();
    let mut buf = image::RgbaImage::new(w as u32, h as u32);
    for (i, px) in image.pixels().iter().enumerate() {
        let [r, g, b, a] = px.to_srgba_unmultiplied();
        let x = (i % w) as u32;
        let y = (i / w) as u32;
        buf.put_pixel(x, y, image::Rgba([r, g, b, a]));
    }
    buf.save(path)
        .map_err(|e| anyhow::anyhow!("写入 PNG 失败：{e}"))?;
    eprintln!("lfcopy: 截图已保存 {}", path.display());
    Ok(())
}
