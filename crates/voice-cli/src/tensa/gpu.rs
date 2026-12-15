//! 进程级共享 GPU 设备上下文：ASR（Cohere Transcribe 2）与 TTS（VoxCPM2 / IndexTTS-2.5）
//! 引擎共用一份 `tensa::DefaultBackend`，与 tensa-server 的做法一致（省显存、共享 kernel 库）。
//!
//! 上下文本身线程安全（`MTLDevice`/`MTLLibrary` 线程安全，pipeline 有锁），但各引擎实例
//! 仍各自跑在专用 OS 线程上（见 `stt::tensa_engine` / `tts::tensa_engine`）。

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use tensa::Backend as _;
use tracing::{info, warn};

/// 共享 GPU 上下文句柄（clone 廉价）。
pub type SharedBackend = Arc<tensa::DefaultBackend>;

/// 进程级单例：首次访问时打开设备；失败原因缓存在静态量里，后续调用同样失败（不反复重试）。
static TENSA_BACKEND: LazyLock<Result<SharedBackend, String>> = LazyLock::new(|| {
    let started = Instant::now();
    match tensa::DefaultBackend::open() {
        Ok(ctx) => {
            info!(
                device = ctx.device_name(),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "tensa GPU backend ready"
            );
            Ok(Arc::new(ctx))
        }
        Err(e) => {
            let msg = format!("tensa GPU backend open failed: {e}");
            warn!("{msg}");
            Err(msg)
        }
    }
});

/// 获取共享 GPU 上下文（幂等；首次调用打开设备）。
///
/// 返回 `Err(原因)` 表示 GPU 不可用（无驱动 / 工具链不匹配等），调用方应转为明确的
/// 后端错误而不是 panic。
pub fn backend() -> Result<SharedBackend, String> {
    TENSA_BACKEND.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tensa_backend_is_a_process_wide_singleton() {
        // 同一进程两次获取必须是同一份上下文（Arc::ptr_eq），且设备名非空。
        // 无 GPU/驱动的 tensa-cuda 构建（只编译不跑的 CI 机）没有设备：跳过而非失败（集成测试覆盖真实设备）。
        let a = match backend() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("skip: tensa GPU unavailable on this host ({e})");
                return;
            }
        };
        let b = backend().expect("second call must succeed identically");
        assert!(Arc::ptr_eq(&a, &b));
        assert!(!a.device_name().is_empty());
    }
}
