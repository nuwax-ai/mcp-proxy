//! tensa TTS 引擎接入：VoxCPM2 / IndexTTS-2.5（Apple Metal / NVIDIA CUDA）。
//!
//! # 结构（与 [`crate::stt::tensa_engine`] 对称）
//! - 进程级 `DashMap<EngineKey, Arc<TensaTtsPool>>` 缓存 + double-checked `INIT_LOCK`
//! - VoxCPM：每个实例一个专用 OS 线程持有 `VoxCpm2Model`（与 tensa-server 做法一致，autorelease
//!   pool 内加载 / 释放）；IndexTTS：`IndexTtsEngine` 自带 actor 线程，直接持有句柄
//! - 对外统一实现 [`Synthesizer`]（入参 [`TtsOptions`]），同步 / 异步 / 流式三条路径零改动复用
//!
//! # 平台门控
//! 本模块两种构建都编译（加载参数 / 目录解析 / 音色目录类型不需要 GPU）；`gpu` 子模块仅
//! `cfg(tensa_available)` 编译，否则用 `stub`（同名 API，调用返回 [`NOT_COMPILED_MSG`]）。
//!
//! 设计见 `spec/TENSA_BACKEND_PLAN.md` §3.5。

use std::path::PathBuf;

use crate::models::config::{TtsBackend, TtsEngineConfig};
use crate::tts::error::TtsError;

/// 当前构建未启用 tensa GPU 后端时的统一错误文案。
pub const NOT_COMPILED_MSG: &str = "tensa TTS 后端未编译进当前构建：macOS 请用 `--features tensa`，\
     Linux/NVIDIA 请用 `--features tensa-cuda` 重新编译（见 spec/TENSA_BACKEND_PLAN.md）";

/// tensa TTS 引擎加载参数（model-level；纯数据，非 GPU 构建也可构造）。
#[derive(Debug, Clone)]
pub struct TensaTtsLoadParams {
    /// VoxCpm / IndexTts
    pub backend: TtsBackend,
    /// 模型目录（HF snapshot 原样）
    pub model_dir: PathBuf,
    /// VoxCPM：CFM 去噪步数
    pub inference_timesteps: u32,
    /// VoxCPM：CFG scale
    pub cfg_value: f32,
    /// IndexTTS：输出采样率（22050 / 48000）
    pub sample_rate: u32,
    /// 引擎池大小（clamp 到 >= 1）
    pub pool_size: usize,
}

impl TensaTtsLoadParams {
    /// 从 config 解析（显式 `model_dir` 优先，否则 `{tts.engine.models_dir}/tensa/<默认目录>`）。
    pub fn from_config(engine: &TtsEngineConfig, backend: TtsBackend) -> Result<Self, TtsError> {
        if !backend.is_tensa() {
            return Err(TtsError::InvalidInput(format!(
                "TensaTtsLoadParams::from_config 收到非 tensa 后端 {backend:?}"
            )));
        }
        if !crate::tensa::is_available() {
            return Err(TtsError::InitFailed(NOT_COMPILED_MSG.to_owned()));
        }
        let model_dir = engine
            .tensa
            .resolve_model_dir(backend, &engine.models_dir)
            .ok_or_else(|| TtsError::InvalidInput(format!("非 tensa 后端 {backend:?}")))?;
        // Fail Fast：目录 + 必备文件（与 STT tensa 同策略：config 校验不查模型，这里查）
        let required = match backend {
            TtsBackend::VoxCpm => "config.json",
            TtsBackend::IndexTts => "gpt_int8.safetensors",
            TtsBackend::Kokoro | TtsBackend::ZipVoice => unreachable!("is_tensa 已保证"),
        };
        if !model_dir.join(required).is_file() {
            return Err(TtsError::ModelNotFound {
                model: format!(
                    "tensa {} 模型目录 {} 缺少 `{required}`。请下载对应 HF snapshot 放到该目录\
                    （国内可设 HF_ENDPOINT=https://hf-mirror.com），或调整 tts.engine.tensa.*.model_dir",
                    backend_as_str(backend),
                    model_dir.display()
                ),
            });
        }
        Ok(Self {
            backend,
            model_dir,
            inference_timesteps: engine.tensa.voxcpm.inference_timesteps,
            cfg_value: engine.tensa.voxcpm.cfg_value,
            sample_rate: engine.tensa.indextts.sample_rate,
            pool_size: engine.tensa.pool_size,
        })
    }

    /// 引擎池缓存键：按后端 + 模型目录
    #[must_use]
    pub fn key(&self) -> crate::tts::EngineKey {
        crate::tts::EngineKey::new(format!(
            "{}:{}",
            backend_as_str(self.backend),
            self.model_dir.display()
        ))
    }
}

/// 后端短名（HTTP `model` 字段值）
#[must_use]
pub fn backend_as_str(backend: TtsBackend) -> &'static str {
    match backend {
        TtsBackend::VoxCpm => "voxcpm",
        TtsBackend::IndexTts => "indextts",
        TtsBackend::Kokoro => "kokoro",
        TtsBackend::ZipVoice => "zipvoice",
    }
}

/// 音色目录项（`GET /api/v1/tts/voices` 的 `voices[]`）
#[derive(Debug, Clone, serde::Serialize)]
pub struct VoiceInfo {
    /// 请求 `voice` 字段使用的 id
    pub id: String,
    /// 展示名
    pub name: String,
    /// `preset`（VoxCPM 内置）/ `stored`（VoxCPM 已保存音色）/ `itts`（IndexTTS `.itts_voice`）
    pub kind: &'static str,
}

/// tensa TTS 引擎池（N 个实例 round-robin）。复用 [`crate::pool::Pool`]。
pub type TensaTtsPool = crate::pool::Pool<TensaTtsEngine>;

#[cfg(tensa_available)]
mod gpu;
#[cfg(tensa_available)]
pub use gpu::{TensaTtsEngine, clear_cache, get_or_init_engine, loaded_model_ids, voice_catalog};

#[cfg(not(tensa_available))]
mod stub;
#[cfg(not(tensa_available))]
pub use stub::{TensaTtsEngine, clear_cache, get_or_init_engine, loaded_model_ids, voice_catalog};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_config_rejects_non_tensa_backend() {
        let engine = TtsEngineConfig::default();
        assert!(TensaTtsLoadParams::from_config(&engine, TtsBackend::Kokoro).is_err());
    }

    #[test]
    fn backend_names_match_http_model_field() {
        assert_eq!(backend_as_str(TtsBackend::VoxCpm), "voxcpm");
        assert_eq!(backend_as_str(TtsBackend::IndexTts), "indextts");
    }

    #[test]
    fn key_distinguishes_backend_and_dir() {
        let a = TensaTtsLoadParams {
            backend: TtsBackend::VoxCpm,
            model_dir: PathBuf::from("/m"),
            inference_timesteps: 10,
            cfg_value: 2.0,
            sample_rate: 22050,
            pool_size: 1,
        };
        let mut b = a.clone();
        b.backend = TtsBackend::IndexTts;
        assert_ne!(a.key(), b.key());
        assert_eq!(a.key().model_id, "voxcpm:/m");
    }
}
