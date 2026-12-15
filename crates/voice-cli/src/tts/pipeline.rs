//! TTS 合成管线辅助：统一三处调用点（sync handler / async worker / streaming）
//! 共有的「resolve load_params + init pool + pick」流程，并屏蔽后端差异。
//!
//! 设计：
//! - [`TtsEngine`]：按 `tts.engine.backend` 分派——sherpa（Kokoro / ZipVoice）走
//!   `OfflineTts` 池（[`acquire_instance`]），tensa（VoxCpm / IndexTTS）走 tensa 池。
//! - [`TtsEngineGuard`]：锁定后的引擎守卫，实现 [`Synthesizer`]，供
//!   [`synthesize`] / [`synthesize_streaming`] 以 `&S: Synthesizer` 统一调用。
//! - [`synth_to_bytes`]：整段同步合成 → bytes（acquire + lock + synthesize + encode）。
//!
//! streaming 路径用 [`TtsEngine::try_lock_synth`]（快速失败而非排队）取守卫后自行调
//! `synthesize_streaming(&guard, ...)`，因为 callback 增量推送不能走整段封装。

use std::sync::{Arc, Mutex, MutexGuard};

use sherpa_onnx::OfflineTts;

use crate::models::config::{TtsBackend, TtsEngineConfig};
use crate::tts::error::TtsError;
use crate::tts::options::TtsOptions;
use crate::tts::synthesizer::{SynthesizedAudio, Synthesizer};
use crate::tts::tensa_engine::{TensaTtsEngine, TensaTtsLoadParams};
use crate::tts::{
    AudioFormat, EngineInstance, EngineKey, EngineLoadParams, TtsModelService,
    ZipVoiceEngineParams, encode, get_or_init_engine, synthesize,
};

/// 后端无关的池化引擎实例（round-robin `pick()` 的产物）。
#[derive(Clone)]
pub enum TtsEngine {
    /// sherpa-onnx `OfflineTts`（Kokoro / ZipVoice）
    Sherpa(EngineInstance),
    /// tensa（VoxCpm / IndexTTS）
    Tensa(Arc<Mutex<TensaTtsEngine>>),
}

/// 锁定后的引擎守卫：实现 [`Synthesizer`]，三条合成路径统一以 `&guard` 调用。
pub enum TtsEngineGuard<'a> {
    Sherpa(MutexGuard<'a, OfflineTts>),
    Tensa(MutexGuard<'a, TensaTtsEngine>),
}

impl TtsEngine {
    /// 阻塞锁定（同步 / 异步整段合成路径）
    pub fn lock_synth(&self) -> TtsEngineGuard<'_> {
        match self {
            TtsEngine::Sherpa(i) => {
                TtsEngineGuard::Sherpa(i.lock().unwrap_or_else(|p| p.into_inner()))
            }
            TtsEngine::Tensa(e) => {
                TtsEngineGuard::Tensa(e.lock().unwrap_or_else(|p| p.into_inner()))
            }
        }
    }

    /// 快速失败锁定（流式 WS 路径：引擎被其它会话占用时立即返回 `Err(EngineBusy)`，不排队挂死）。
    /// 锁中毒（前任持有者 panic）视为可用：`into_inner` 继续。
    pub fn try_lock_synth(&self) -> Result<TtsEngineGuard<'_>, EngineBusy> {
        match self {
            TtsEngine::Sherpa(i) => match i.try_lock() {
                Ok(g) => Ok(TtsEngineGuard::Sherpa(g)),
                Err(std::sync::TryLockError::Poisoned(p)) => {
                    Ok(TtsEngineGuard::Sherpa(p.into_inner()))
                }
                Err(std::sync::TryLockError::WouldBlock) => Err(EngineBusy),
            },
            TtsEngine::Tensa(e) => match e.try_lock() {
                Ok(g) => Ok(TtsEngineGuard::Tensa(g)),
                Err(std::sync::TryLockError::Poisoned(p)) => {
                    Ok(TtsEngineGuard::Tensa(p.into_inner()))
                }
                Err(std::sync::TryLockError::WouldBlock) => Err(EngineBusy),
            },
        }
    }
}

/// 引擎被其它会话占用（`try_lock_synth` 快速失败）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineBusy;

impl std::fmt::Display for EngineBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TTS 引擎忙（其它会话占用），请稍后重试")
    }
}

/// 请求 `model` 字段 → 有效引擎配置 + sherpa 模型 id。
///
/// `voxcpm` / `indextts` / `kokoro` / `zipvoice` 视为**后端选择**（覆盖 `tts.engine.backend`，
/// 模型目录按该后端的 config 解析）；其它值保持原有语义（sherpa `{models_dir}/{model_id}/`）；
/// `None` 用 config 默认后端 + `default_model`。
#[must_use]
pub fn resolve_request_backend(
    engine: &TtsEngineConfig,
    model: Option<&str>,
) -> (TtsEngineConfig, String) {
    let mut eff = engine.clone();
    let model_id = match model.map(str::trim) {
        Some("voxcpm") => {
            eff.backend = TtsBackend::VoxCpm;
            eff.default_model.clone()
        }
        Some("indextts") => {
            eff.backend = TtsBackend::IndexTts;
            eff.default_model.clone()
        }
        Some("kokoro") => {
            eff.backend = TtsBackend::Kokoro;
            eff.default_model.clone()
        }
        Some("zipvoice") => {
            eff.backend = TtsBackend::ZipVoice;
            eff.default_model.clone()
        }
        Some(other) => other.to_owned(),
        None => eff.default_model.clone(),
    };
    (eff, model_id)
}

impl Synthesizer for TtsEngineGuard<'_> {
    fn sample_rate(&self) -> i32 {
        match self {
            TtsEngineGuard::Sherpa(g) => g.sample_rate(),
            TtsEngineGuard::Tensa(g) => g.sample_rate(),
        }
    }
    fn generate<F>(&self, text: &str, opts: &TtsOptions, callback: Option<F>) -> Option<usize>
    where
        F: FnMut(&[f32], f32) -> bool + 'static,
    {
        match self {
            TtsEngineGuard::Sherpa(g) => g.generate(text, opts, callback),
            TtsEngineGuard::Tensa(g) => g.generate(text, opts, callback),
        }
    }
    fn generate_audio(&self, text: &str, opts: &TtsOptions) -> Result<SynthesizedAudio, TtsError> {
        match self {
            TtsEngineGuard::Sherpa(g) => g.generate_audio(text, opts),
            TtsEngineGuard::Tensa(g) => g.generate_audio(text, opts),
        }
    }
}

/// 解析模型路径 + 构造 load_params + 初始化/取池化实例 + round-robin pick（**后端无关**）。
///
/// `length_scale` 为 Kokoro model-level 参数（仅引擎首次加载生效，池化后共享；其它引擎忽略）。
/// 调用方拿到 [`TtsEngine`] 后 `lock_synth()` / `try_lock_synth()` 使用。
pub fn acquire_engine(
    model_svc: &TtsModelService,
    model_id: &str,
    engine: &TtsEngineConfig,
    length_scale: f32,
) -> Result<TtsEngine, TtsError> {
    match engine.backend {
        TtsBackend::Kokoro | TtsBackend::ZipVoice => Ok(TtsEngine::Sherpa(acquire_instance(
            model_svc,
            model_id,
            engine,
            length_scale,
        )?)),
        TtsBackend::VoxCpm | TtsBackend::IndexTts => {
            let params = TensaTtsLoadParams::from_config(engine, engine.backend)?;
            let pool = crate::tts::tensa_get_or_init_engine(&params)?;
            let inst = pool.pick();
            Ok(TtsEngine::Tensa(inst))
        }
    }
}

/// 解析模型路径 + 构造 load_params + 初始化/取池化实例 + round-robin pick（**仅 sherpa 引擎**）。
///
/// `length_scale` 为 Kokoro model-level 参数（仅引擎首次加载生效，池化后共享；ZipVoice 忽略）。
/// 调用方拿到 `EngineInstance` 后自行 `lock()` 使用。tensa 后端请用 [`acquire_engine`]。
pub fn acquire_instance(
    model_svc: &TtsModelService,
    model_id: &str,
    engine: &TtsEngineConfig,
    length_scale: f32,
) -> Result<EngineInstance, TtsError> {
    let paths = model_svc.resolve_paths(model_id, engine)?;
    let load_params = EngineLoadParams {
        paths,
        num_threads: engine.num_threads,
        length_scale,
        provider: engine.provider.clone(),
        pool_size: engine.pool_size,
        debug: engine.debug,
        lang: engine.default_language.clone(),
        zipvoice: ZipVoiceEngineParams {
            feat_scale: engine.zipvoice.feat_scale,
            t_shift: engine.zipvoice.t_shift,
            target_rms: engine.zipvoice.target_rms,
            guidance_scale: engine.zipvoice.guidance_scale,
        },
    };
    let pool = get_or_init_engine(EngineKey::new(model_id), load_params)?;
    Ok(pool.pick())
}

/// 同步合成整段 → 音频 bytes（统一 sync handler + async worker 路径；后端无关）。
///
/// 返回 `(bytes, sample_rate, n_samples)`。在 `spawn_blocking` 中调用。
pub fn synth_to_bytes(
    model_svc: &TtsModelService,
    model_id: &str,
    engine: &TtsEngineConfig,
    text: &str,
    opts: &TtsOptions,
    length_scale: f32,
    fmt: AudioFormat,
) -> Result<(Vec<u8>, i32, usize), TtsError> {
    let inst = acquire_engine(model_svc, model_id, engine, length_scale)?;
    let guard = inst.lock_synth();
    let audio = synthesize(&guard, text, opts)?;
    let n_samples = audio.samples.len();
    let sample_rate = audio.sample_rate;
    let bytes = encode(&audio.samples, sample_rate, fmt)?;
    Ok((bytes, sample_rate, n_samples))
}
