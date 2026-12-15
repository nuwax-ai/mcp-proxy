//! tensa GPU 后端（Apple Metal / NVIDIA CUDA）接入层。
//!
//! 整个子系统的编译由 `cfg(tensa_available)` 门控——由 `build.rs` 产出：
//! `--features tensa` 且 macOS，或 `--features tensa-cuda`。默认 CPU 构建本模块为空，
//! 不拉入任何 tensa 代码（CPU / x86_64 Docker / Windows 产物完全不变）。
//!
//! 设计见 `spec/TENSA_BACKEND_PLAN.md`。

#[cfg(tensa_available)]
pub mod gpu;

/// 当前构建是否带 tensa GPU 后端（`--features tensa` + macOS，或 `--features tensa-cuda`）。
///
/// 非 GPU 构建返回 `false`：config 选 `backend: tensa` 时 `Config::validate()` 据此 fail-fast。
#[must_use]
pub const fn is_available() -> bool {
    cfg!(tensa_available)
}
