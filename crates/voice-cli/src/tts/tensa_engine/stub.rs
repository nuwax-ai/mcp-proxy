//! 非 `cfg(tensa_available)` 构建的占位实现：与 [`super::gpu`] 同名 API，调用一律返回
//! [`super::NOT_COMPILED_MSG`]（`Config::validate()` 已在前一步 fail-fast，这里是编译期兜底）。

use std::sync::Arc;

use crate::tts::error::TtsError;
use crate::tts::options::TtsOptions;
use crate::tts::synthesizer::{SynthesizedAudio, Synthesizer};

use super::{NOT_COMPILED_MSG, TensaTtsLoadParams, TensaTtsPool, VoiceInfo};

/// 占位引擎（永远不可用；仅为让 `TtsEngine` 枚举在两种构建下形状一致）。
#[derive(Debug)]
pub struct TensaTtsEngine;

impl Synthesizer for TensaTtsEngine {
    fn sample_rate(&self) -> i32 {
        0
    }
    fn generate<F>(&self, _text: &str, _opts: &TtsOptions, _callback: Option<F>) -> Option<usize>
    where
        F: FnMut(&[f32], f32) -> bool + 'static,
    {
        None
    }
    fn generate_audio(
        &self,
        _text: &str,
        _opts: &TtsOptions,
    ) -> Result<SynthesizedAudio, TtsError> {
        Err(TtsError::InitFailed(NOT_COMPILED_MSG.to_owned()))
    }
}

/// 恒返回“未编译”错误。
pub fn get_or_init_engine(_params: &TensaTtsLoadParams) -> Result<Arc<TensaTtsPool>, TtsError> {
    Err(TtsError::InitFailed(NOT_COMPILED_MSG.to_owned()))
}

/// 恒空。
#[must_use]
pub fn loaded_model_ids() -> Vec<String> {
    Vec::new()
}

/// 恒返回“未编译”错误。
pub fn voice_catalog(_params: &TensaTtsLoadParams) -> Result<Vec<VoiceInfo>, TtsError> {
    Err(TtsError::InitFailed(NOT_COMPILED_MSG.to_owned()))
}

/// no-op。
pub fn clear_cache() {}
