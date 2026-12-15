//! tensa GPU 后端（Apple Metal / NVIDIA CUDA）接入层。
//!
//! 整个子系统的编译由 `cfg(tensa_available)` 门控——由 `build.rs` 产出：
//! `--features tensa` 且 macOS，或 `--features tensa-cuda`。默认 CPU 构建本模块为空，
//! 不拉入任何 tensa 代码（CPU / x86_64 Docker / Windows 产物完全不变）。
//!
//! 设计见 `spec/TENSA_BACKEND_PLAN.md`。

#[cfg(tensa_available)]
pub mod gpu;

/// 加载期 tensa 回退 / 就绪提示的缓冲：配置加载发生在 logging 初始化**之前**，直接 `warn!`
/// 会丢失；`handle_server_run` 初始化日志后调用 [`drain_startup_notes`] 统一输出。
static STARTUP_NOTES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// 记录一条启动期提示（幂等缓冲；非 GPU 构建也编译以便调用点无需 cfg）
pub fn push_startup_note(note: String) {
    if let Ok(mut v) = STARTUP_NOTES.lock() {
        v.push(note);
    }
}

/// 取出并清空启动期提示（server 启动、logging 就绪后调用一次）
#[must_use]
pub fn drain_startup_notes() -> Vec<String> {
    STARTUP_NOTES
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// 当前构建是否带 tensa GPU 后端（`--features tensa` + macOS，或 `--features tensa-cuda`）。
///
/// 非 GPU 构建返回 `false`：config 选 `backend: tensa` 时 `Config::validate()` 据此 fail-fast。
#[must_use]
pub const fn is_available() -> bool {
    cfg!(tensa_available)
}
