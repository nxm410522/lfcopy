//! Windows 控制台处理。
//!
//! release 构建使用 **GUI 子系统**：双击 exe 不会弹出黑色命令框。
//! 代价是进程默认没有可用的 stdout/stderr，所以这里分两种情况处理：
//!
//! - **GUI 模式**：把 stdout/stderr 指向 `NUL`，让任何 `println!`/`eprintln!`
//!   都安全地丢弃（否则 Rust 的 `print!` 在无效句柄上会 panic）；
//! - **CLI 模式**（`--selftest` / `--serve` / `--send` / `--help`）：先尝试附到
//!   父进程的控制台，成功则正常输出；失败（例如计划任务里无控制台）则同样指向 `NUL`。
//!
//! 非 Windows 平台不做任何事。

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;

    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const MB_ICONERROR: u32 = 0x10;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn SetStdHandle(std_handle: u32, handle: *mut c_void) -> i32;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn MessageBoxW(hwnd: *mut c_void, text: *const u16, caption: *const u16, ty: u32) -> i32;
    }

    /// 把标准输出/错误重定向到 NUL，保证后续打印不会 panic。
    pub fn silence_std() {
        if let Ok(f) = std::fs::OpenOptions::new().write(true).open("NUL") {
            let h = f.as_raw_handle();
            unsafe {
                SetStdHandle(STD_OUTPUT_HANDLE, h);
                SetStdHandle(STD_ERROR_HANDLE, h);
            }
            // 句柄必须一直有效，故意泄漏这一个 File。
            std::mem::forget(f);
        }
    }

    /// 附到父进程的控制台（需要从 cmd/PowerShell/Windows Terminal 启动）。
    pub fn attach_parent() -> bool {
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 }
    }

    pub fn message_box(title: &str, text: &str) {
        let t: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let c: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_ICONERROR);
        }
    }
}

/// 在 `main` 的最开头调用：`cli_mode` 表示本次是命令行用途（需要控制台输出）。
pub fn init(cli_mode: bool) {
    #[cfg(windows)]
    {
        if cli_mode {
            if !imp::attach_parent() {
                imp::silence_std();
            }
        } else {
            // GUI 模式：没有控制台，静默 stdout/stderr，避免任何打印导致崩溃。
            imp::silence_std();
        }
    }
    #[cfg(not(windows))]
    {
        let _ = cli_mode;
    }
}

/// 致命错误：写 stderr；GUI 模式下额外弹一个消息框（否则双击启动时用户什么都看不到）。
pub fn fatal(title: &str, text: &str, show_dialog: bool) {
    eprintln!("{title}: {text}");
    #[cfg(windows)]
    if show_dialog {
        imp::message_box(title, text);
    }
    #[cfg(not(windows))]
    let _ = show_dialog;
}
