//! LFCopy —— 局域网文件拷贝（分块校验 + blake3）。
//!
//! 默认启动图形界面；也支持无界面模式用于脚本与跨机验证。
//!
//! release 构建使用 GUI 子系统：双击不会出现黑色命令框（见 `console` 模块）。

// 调试构建保留控制台方便看日志；release 构建切成 GUI 子系统，双击不弹黑框。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod console;
mod events;
mod gui;
mod manifest;
mod net;
mod proto;
mod receiver;
mod report;
mod selftest;
mod sender;
mod trace;
mod util;

#[cfg(test)]
mod tests_e2e;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::TcpListener;

use crate::events::{Ctl, Emitter, Ev};
use crate::receiver::RecvCfg;
use crate::sender::SendCfg;

const DEFAULT_PORT: u16 = 7878;

#[derive(Debug, Clone)]
struct Options {
    port: u16,
    listen: bool,
    peer: Option<String>,
    chunk: usize,
    window: usize,
    fsync: bool,
    screenshot: Option<PathBuf>,
    selftest: bool,
    serve: Option<PathBuf>,
    send: Vec<PathBuf>,
    demo: Option<String>,
    help: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            listen: false,
            peer: None,
            chunk: sender::DEFAULT_CHUNK,
            window: sender::DEFAULT_WINDOW,
            fsync: true,
            screenshot: None,
            selftest: false,
            serve: None,
            send: Vec::new(),
            demo: None,
            help: false,
        }
    }
}

impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut o = Options::default();
        let mut i = 0;
        while i < args.len() {
            let a = args[i].as_str();
            match a {
                "--port" | "-p" => {
                    i += 1;
                    o.port = args.get(i).context("--port 缺少参数")?.parse()?;
                }
                "--listen" => o.listen = true,
                "--peer" => {
                    i += 1;
                    o.peer = Some(args.get(i).context("--peer 缺少参数")?.clone());
                }
                "--chunk" => {
                    i += 1;
                    let mib: usize = args.get(i).context("--chunk 缺少参数")?.parse()?;
                    o.chunk = mib.clamp(1, 16) * 1024 * 1024;
                }
                "--window" => {
                    i += 1;
                    o.window = args.get(i).context("--window 缺少参数")?.parse::<usize>()?.clamp(1, 32);
                }
                "--no-fsync" => o.fsync = false,
                "--screenshot" => {
                    i += 1;
                    o.screenshot = Some(PathBuf::from(
                        args.get(i).context("--screenshot 缺少参数")?,
                    ));
                }
                "--selftest" => o.selftest = true,
                "--serve" => {
                    i += 1;
                    o.serve = Some(PathBuf::from(args.get(i).context("--serve 缺少参数")?));
                }
                "--send" => {
                    i += 1;
                    o.send
                        .push(PathBuf::from(args.get(i).context("--send 缺少参数")?));
                }
                "--demo" => {
                    i += 1;
                    o.demo = Some(args.get(i).context("--demo 缺少参数")?.clone());
                }
                "--help" | "-h" => o.help = true,
                other => bail!("未知参数：{other}（用 --help 查看用法）"),
            }
            i += 1;
        }
        Ok(o)
    }
}

fn help() {
    println!(
        r#"LFCopy —— 局域网文件拷贝（分块校验 + blake3）

用法：
  lfcopy [选项]                     启动图形界面
  lfcopy --listen --port 7878       启动界面并立即监听
  lfcopy --peer 192.168.1.9 [--port 7878]
                                    启动界面并立即连接对端
  lfcopy --serve D:\incoming        无界面接收（自动同意、自动存盘）
  lfcopy --send D:\data --peer IP   无界面发送
  lfcopy --selftest                 本机端到端自检（含跳过与校验）
  lfcopy --screenshot a.png         渲染一帧界面截图后退出（自检用）

选项：
  -p, --port <PORT>     端口，默认 {DEFAULT_PORT}
      --chunk <MiB>     分块大小，默认 4 MiB（1..16）
      --window <N>      未确认块上限，默认 8
      --no-fsync        传输完成后不刷盘（更快，但校验不等于已持久化）
  -h, --help            显示本帮助
"#
    );
}

/// 这些参数意味着"命令行用途"，需要能看到输出（会尝试附到父控制台）。
fn wants_console(args: &[String]) -> bool {
    args.iter().any(|a| {
        matches!(
            a.as_str(),
            "--help" | "-h" | "--selftest" | "--serve" | "--send"
        )
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = wants_console(&args);
    // GUI 子系统下必须先处理标准句柄，否则任何 println! 都可能 panic。
    console::init(cli);

    if let Err(e) = run(args) {
        console::fatal("LFCopy 启动失败", &format!("{e:#}"), !cli);
        std::process::exit(1);
    }
}

fn run(args: Vec<String>) -> Result<()> {
    let opts = Options::parse(&args)?;
    if opts.help {
        help();
        return Ok(());
    }
    if opts.selftest {
        return selftest::run(opts.chunk, opts.window, opts.fsync);
    }
    if let Some(dir) = opts.serve.clone() {
        return headless_serve(dir, opts);
    }
    if !opts.send.is_empty() {
        return headless_send(opts);
    }
    run_gui(opts)
}

fn run_gui(opts: Options) -> Result<()> {
    let net = net::Net::new()?;
    let init = gui::AppInit {
        listen: opts.listen,
        port: opts.port,
        peer: opts.peer.clone(),
        chunk: opts.chunk,
        window: opts.window,
        fsync: opts.fsync,
        demo: opts.demo.clone(),
    };
    let screenshot = opts.screenshot.clone();
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([920.0, 600.0])
            .with_title("LFCopy — 局域网文件拷贝"),
        ..Default::default()
    };
    eframe::run_native(
        "LFCopy",
        native,
        Box::new(move |cc| Ok(Box::new(gui::App::new(cc, net, screenshot.clone(), init)))),
    )
    .map_err(|e| anyhow::anyhow!("图形界面启动失败：{e}"))
}

fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .context("创建运行时失败")
}

fn print_ev(ev: &Ev) {
    match ev {
        Ev::Incoming { peer, name, .. } => println!("[{peer}] {name} 请求连接（自动同意）"),
        Ev::Connected { peer, name, .. } => println!("已连接 {name}（{peer}）"),
        Ev::Phase { text, .. } => println!("{text}"),
        Ev::Offer {
            root, files, bytes, ..
        } => println!(
            "收到清单：{root}，{files} 个文件 / {}",
            util::fmt_bytes(*bytes)
        ),
        Ev::Start { files, bytes, .. } => println!(
            "开始：{files} 个文件 / {}",
            util::fmt_bytes(*bytes)
        ),
        Ev::FileDone {
            path, ok, note, ..
        } => println!("{} {path}（{note}）", if *ok { "✔" } else { "✘" }),
        Ev::Report { report, .. } => {
            for line in report.summary() {
                println!("{line}");
            }
            println!("{}", report.to_json());
            println!("报告：{}", if report.ok { "校验通过" } else { "存在失败项" });
        }
        Ev::Closed { reason, .. } => println!("会话结束：{reason}"),
        Ev::Log { text, error, .. } => {
            if *error {
                eprintln!("! {text}");
            } else {
                println!("{text}");
            }
        }
        _ => {}
    }
}

fn headless_serve(dir: PathBuf, opts: Options) -> Result<()> {
    let rt = build_runtime()?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("无法创建目录 {}", dir.display()))?;
    println!(
        "无界面接收模式：监听 0.0.0.0:{}，自动保存到 {}",
        opts.port,
        dir.display()
    );
    println!("注意：此模式不询问即接受任何连接，仅建议在可信局域网使用。");
    rt.block_on(async move {
        let listener = TcpListener::bind(("0.0.0.0", opts.port)).await?;
        loop {
            let (stream, addr) = listener.accept().await?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let em = Emitter::new(tx, 0);
            let cfg = RecvCfg {
                name: util::host_name(),
                fsync: opts.fsync,
                report_dir: None,
            };
            let ctl = Ctl::auto_recv(dir.clone());
            let em2 = em.clone();
            tokio::spawn(async move {
                if let Err(e) = receiver::run(stream, addr.to_string(), cfg, ctl, em2).await {
                    eprintln!("接收失败：{e:#}");
                }
            });
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    print_ev(&ev);
                }
            });
        }
    })
}

fn headless_send(opts: Options) -> Result<()> {
    let peer = opts
        .peer
        .clone()
        .context("发送模式需要 --peer <IP>")?;
    let addr: std::net::SocketAddr = format!("{peer}:{}", opts.port)
        .parse()
        .with_context(|| format!("对端地址不合法：{peer}:{}", opts.port))?;
    let rt = build_runtime()?;
    rt.block_on(async move {
        let stream = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::net::TcpStream::connect(addr),
        )
        .await
        .context("连接超时")??;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let em = Emitter::new(tx, 0);
        let cfg = SendCfg {
            name: util::host_name(),
            chunk: opts.chunk,
            window: opts.window,
            report_dir: std::env::current_dir()?,
        };
        let ctl = Ctl::auto_send(opts.send.clone());
        let printer = tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                print_ev(&ev);
            }
        });
        let res = sender::run(stream, addr.to_string(), cfg, ctl, em).await;
        drop(printer);
        res
    })
}
