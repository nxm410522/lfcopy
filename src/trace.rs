//! 极轻量的诊断输出：设置环境变量 `LFCOPY_TRACE=1` 时把关键事件打到 stderr。
//!
//! 传输是双向异步状态机，出问题时最需要的就是"最后一步走到了哪"。

pub fn enabled() -> bool {
    std::env::var_os("LFCOPY_TRACE").is_some()
}

#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {
        if $crate::trace::enabled() {
            eprintln!("[trace] {}", format_args!($($arg)*));
        }
    };
}
