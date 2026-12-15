//! TTS 合成参数 DTO，映射到 sherpa-onnx 的 `GenerationConfig`（per-request）。
//!
//! model-level 参数（`length_scale` / `noise_scale`）走 `OfflineTtsKokoroModelConfig`，
//! 在 `EngineLoadParams` + `engine_pool::build_engine` 中设置，不在本 DTO 内（避免
//! "接受 per-request 输入但只能 model-level 生效"的静默忽略——Fail Fast）。

use std::sync::Arc;

use sherpa_onnx::GenerationConfig;

use crate::models::config::TtsBackend;
use crate::tts::reference_profiles::ZipVoiceRef;

/// voice-cli 侧的 TTS 合成参数（per-request）。
///
/// 所有字段都真正 per-request，经 [`TtsOptions::to_generation_config`] 进入
/// sherpa-onnx `GenerationConfig`（注意 sherpa-onnx 用 `sid` 不是 `speaker_id`）。
///
/// `length_scale` 等 model-level 参数**故意不在本结构**：它们只在引擎首次加载时
/// 生效（池化实例共享），放在 per-request DTO 会让客户端误以为可逐请求调整。
/// 走 `EngineLoadParams.length_scale`（来自 `config.tts.engine.default_length_scale`）。
///
/// `noise_scale` / `noise_scale_w` 是 VITS 专属，Kokoro 不用；首版只支持 Kokoro。
#[derive(Debug, Clone)]
pub struct TtsOptions {
    /// 音色 id（Kokoro voices.bin 的多 speaker 索引，从 0 开始）
    pub sid: i32,
    /// 语速（1.0 = 原速；>1 加速，<1 减速）
    pub speed: f32,
    /// 句间静音缩放（sherpa-onnx 默认 0.2）
    pub silence_scale: f32,
    /// ZipVoice 克隆参考（预置 profile 缓存或动态 base64 解码；Kokoro 不用，留 None）。
    /// backend=zipvoice 时必填（由 handler/worker 解析注入，见 reference_profiles）。
    pub reference: Option<Arc<ZipVoiceRef>>,
    /// ZipVoice flow-matching 解码步数（默认 4，调大更稳；Kokoro 忽略）。
    pub num_steps: i32,
    /// tensa 引擎（VoxCpm / IndexTTS）per-request 参数；sherpa 引擎忽略。
    /// 克隆参考音频复用 [`TtsOptions::reference`]（tensa 下 `reference.text` 可为空：
    /// 有值 → VoxCPM continuation 模式，无值 → 零样本克隆）
    pub tensa: TtsSynthParams,
}

/// tensa TTS per-request 参数（VoxCpm / IndexTTS）。全部可选，`None` = 引擎 / config 默认。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TtsSynthParams {
    /// 音色名：VoxCPM 内置 preset id（如 `female_calm`）/ VoiceStore 已保存音色；
    /// IndexTTS `.itts_voice` 档案名。`reference` 存在时克隆源优先
    pub voice: Option<String>,
    /// VoxCPM：自然语言风格 / 音色设计指令（最长 512 字符）
    pub instruct: Option<String>,
    /// IndexTTS：情感标签（8 类之一，见 [`INDEXTTS_EMOTIONS`]）
    pub emotion: Option<String>,
    /// VoxCPM：Classifier-Free Guidance scale（>0）
    pub cfg_value: Option<f32>,
    /// VoxCPM：CFM 去噪步数（>=1）
    pub inference_timesteps: Option<u32>,
}

/// IndexTTS-2.5 的 8 类情感标签（与 `index-tts-rs-core` `EmotionVector` 顺序一致）。
pub const INDEXTTS_EMOTIONS: [&str; 8] = [
    "happy",
    "angry",
    "sad",
    "afraid",
    "disgusted",
    "melancholic",
    "surprised",
    "calm",
];

/// tensa `instruct` 最大字符数（与 tensa-server `MAX_INSTRUCT_BYTES` 同量级，防滥用）。
pub const MAX_TENSA_INSTRUCT_CHARS: usize = 512;

/// tensa 引擎语速合法区间（VoxCPM2 `speed` 约束；IndexTTS 同样按此裁剪）。
pub const TENSA_SPEED_RANGE: (f32, f32) = (0.5, 2.0);

impl TtsSynthParams {
    /// 从请求字段组装（`TtsSyncRequest` / `TtsAsyncRequest` / `TtsTask` 共用）。
    #[allow(clippy::too_many_arguments)]
    pub fn from_request(
        voice: Option<String>,
        instruct: Option<String>,
        emotion: Option<String>,
        cfg_value: Option<f32>,
        inference_timesteps: Option<u32>,
    ) -> Self {
        Self {
            voice: voice.filter(|v| !v.trim().is_empty()),
            instruct: instruct.filter(|s| !s.trim().is_empty()),
            emotion: emotion.filter(|s| !s.trim().is_empty()),
            cfg_value,
            inference_timesteps,
        }
    }

    /// 是否有任何显式参数（用于日志 / 判断是否走 tensa 专属路径）
    #[must_use]
    pub fn is_any_set(&self) -> bool {
        self != &Self::default()
    }

    /// 校验 tensa 专属参数范围（Fail Fast）。
    pub fn validate(&self) -> Result<(), crate::tts::TtsError> {
        if let Some(i) = &self.instruct {
            let n = i.chars().count();
            if n > MAX_TENSA_INSTRUCT_CHARS {
                return Err(crate::tts::TtsError::InvalidInput(format!(
                    "instruct 超长（{n} > {MAX_TENSA_INSTRUCT_CHARS} 字符）"
                )));
            }
        }
        if let Some(e) = &self.emotion {
            let e = e.trim().to_ascii_lowercase();
            if !INDEXTTS_EMOTIONS.contains(&e.as_str()) {
                return Err(crate::tts::TtsError::InvalidInput(format!(
                    "emotion 不支持 `{e}`；支持：{}",
                    INDEXTTS_EMOTIONS.join(" / ")
                )));
            }
        }
        if let Some(c) = self.cfg_value
            && !(c.is_finite() && c > 0.0)
        {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "cfg_value 必须 > 0，收到 {c}"
            )));
        }
        if let Some(t) = self.inference_timesteps
            && (t == 0 || t > 200)
        {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "inference_timesteps 须在 1..=200，收到 {t}"
            )));
        }
        Ok(())
    }
}

impl Default for TtsOptions {
    fn default() -> Self {
        Self {
            sid: 0,
            speed: 1.0,
            silence_scale: 0.2,
            reference: None,
            num_steps: 4,
            tensa: TtsSynthParams::default(),
        }
    }
}

impl TtsOptions {
    /// 校验参数范围（Fail Fast：越界立即报错，避免传到 C 端产生不可预期的合成）。
    pub fn validate(&self) -> Result<(), crate::tts::TtsError> {
        if self.speed <= 0.0 || !self.speed.is_finite() {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "speed 必须为正数，收到 {}",
                self.speed
            )));
        }
        if self.silence_scale < 0.0 || !self.silence_scale.is_finite() {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "silence_scale 不能为负，收到 {}",
                self.silence_scale
            )));
        }
        if self.sid < 0 {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "sid 不能为负，收到 {}",
                self.sid
            )));
        }
        // num_steps（ZipVoice flow-matching 步数）必须 > 0；<=0 会 C++ 隐晦失败
        if self.num_steps <= 0 {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "num_steps 必须 > 0，收到 {}",
                self.num_steps
            )));
        }
        self.tensa.validate()?;
        Ok(())
    }

    /// tensa 引擎语速校验（仅 backend 为 tensa 时调用）。
    pub fn validate_tensa_speed(&self) -> Result<(), crate::tts::TtsError> {
        let (lo, hi) = TENSA_SPEED_RANGE;
        if !(self.speed.is_finite() && (lo..=hi).contains(&self.speed)) {
            return Err(crate::tts::TtsError::InvalidInput(format!(
                "tensa 引擎 speed 须在 {lo}..={hi}，收到 {}",
                self.speed
            )));
        }
        Ok(())
    }

    /// 映射到 sherpa-onnx `GenerationConfig`（per-request 部分）。
    pub fn to_generation_config(&self) -> GenerationConfig {
        let mut cfg = GenerationConfig {
            sid: self.sid,
            speed: self.speed,
            silence_scale: self.silence_scale,
            // ZipVoice 克隆：reference_audio + reference_text
            // （Kokoro 不用；reference=None 时这些为 None，Kokoro 仍用 sid）
            reference_audio: self.reference.as_ref().map(|r| r.samples.clone()),
            reference_sample_rate: self.reference.as_ref().map(|r| r.sample_rate).unwrap_or(0),
            reference_text: self.reference.as_ref().map(|r| r.text.clone()),
            ..Default::default() // num_steps=5（Kokoro 忽略；避免字段污染）
        };
        // num_steps 仅 ZipVoice（reference 非空）生效；Kokoro 留 sherpa 默认
        if self.reference.is_some() {
            cfg.num_steps = self.num_steps;
        }
        cfg
    }
}

/// 按后端解析克隆参考（三处调用点共用：sync handler / async worker / WS stream）。
///
/// - `Kokoro`：`None`（用 sid）
/// - `ZipVoice`：[`crate::tts::resolve_reference`]（reference_audio → voice 预置 → 首个预置）
/// - tensa（`VoxCpm` / `IndexTts`）：有 `reference_audio` 则解码为克隆源（`reference_text`
///   可选），否则 `None`；`voice` 不在此解析（作为 preset / 档案名透传给 tensa 引擎）
pub fn resolve_reference_for_backend(
    backend: TtsBackend,
    voice: Option<&str>,
    reference_audio: Option<&str>,
    reference_text: Option<&str>,
) -> Result<Option<Arc<ZipVoiceRef>>, crate::tts::TtsError> {
    match backend {
        TtsBackend::Kokoro => Ok(None),
        TtsBackend::ZipVoice => {
            crate::tts::resolve_reference(voice, reference_audio, reference_text)
        }
        TtsBackend::VoxCpm | TtsBackend::IndexTts => match reference_audio {
            Some(b64) => {
                let r = crate::tts::decode_reference_wav(b64, reference_text.unwrap_or_default())?;
                Ok(Some(Arc::new(r)))
            }
            None => Ok(None),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_default() {
        assert!(TtsOptions::default().validate().is_ok());
    }

    #[test]
    fn validate_accepts_positive_speed() {
        assert!(
            TtsOptions {
                speed: 2.0,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        assert!(
            TtsOptions {
                speed: 0.5,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn validate_rejects_non_positive_speed() {
        assert!(
            TtsOptions {
                speed: 0.0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TtsOptions {
                speed: -1.0,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_nan_and_infinity() {
        assert!(
            TtsOptions {
                speed: f32::NAN,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TtsOptions {
                speed: f32::INFINITY,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_negative_sid() {
        assert!(
            TtsOptions {
                sid: -1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_negative_silence_scale() {
        assert!(
            TtsOptions {
                silence_scale: -0.1,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        // 0 应合法（无静音）
        assert!(
            TtsOptions {
                silence_scale: 0.0,
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn to_generation_config_maps_fields() {
        let o = TtsOptions {
            sid: 7,
            speed: 1.5,
            silence_scale: 0.3,
            ..Default::default()
        };
        let g = o.to_generation_config();
        assert_eq!(g.sid, 7);
        assert!((g.speed - 1.5).abs() < f32::EPSILON);
        assert!((g.silence_scale - 0.3).abs() < f32::EPSILON);
        // Kokoro 场景：未设置 reference → 默认（None/0）
        assert!(g.reference_audio.is_none());
        assert_eq!(g.reference_sample_rate, 0);
        assert!(g.reference_text.is_none());
    }

    #[test]
    fn to_generation_config_injects_zipvoice_reference() {
        let r = ZipVoiceRef {
            samples: vec![0.1, 0.2, 0.3],
            sample_rate: 24000,
            text: "参考文本".into(),
        };
        let o = TtsOptions {
            reference: Some(Arc::new(r)),
            num_steps: 8,
            ..Default::default()
        };
        let g = o.to_generation_config();
        assert_eq!(g.reference_audio.as_deref(), Some(&[0.1, 0.2, 0.3][..]));
        assert_eq!(g.reference_sample_rate, 24000);
        assert_eq!(g.reference_text.as_deref(), Some("参考文本"));
        assert_eq!(g.num_steps, 8);
    }

    #[test]
    fn tensa_params_validate_ranges() {
        assert!(TtsSynthParams::default().validate().is_ok());
        assert!(
            TtsSynthParams {
                emotion: Some("Happy".into()),
                cfg_value: Some(1.5),
                inference_timesteps: Some(4),
                ..Default::default()
            }
            .validate()
            .is_ok()
        );
        let bad = TtsSynthParams {
            emotion: Some("angry-ish".into()),
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        assert!(
            TtsSynthParams {
                cfg_value: Some(0.0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TtsSynthParams {
                inference_timesteps: Some(0),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            TtsSynthParams {
                instruct: Some("x".repeat(MAX_TENSA_INSTRUCT_CHARS + 1)),
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn tensa_speed_range_enforced() {
        let mut o = TtsOptions::default();
        assert!(o.validate_tensa_speed().is_ok());
        o.speed = 0.5;
        assert!(o.validate_tensa_speed().is_ok());
        o.speed = 2.1;
        assert!(o.validate_tensa_speed().is_err());
        o.speed = 3.0; // sherpa 允许 >2，tensa 不允许
        assert!(o.validate().is_ok());
        assert!(o.validate_tensa_speed().is_err());
    }

    #[test]
    fn resolve_reference_for_backend_kokoro_ignores_all() {
        assert!(
            resolve_reference_for_backend(
                TtsBackend::Kokoro,
                Some("x"),
                Some("not-base64!!"),
                None
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn from_request_filters_blank_strings() {
        let p = TtsSynthParams::from_request(
            Some("  ".into()),
            Some("".into()),
            Some("happy".into()),
            None,
            None,
        );
        assert!(p.voice.is_none() && p.instruct.is_none());
        assert_eq!(p.emotion.as_deref(), Some("happy"));
        assert!(p.is_any_set());
        assert!(!TtsSynthParams::default().is_any_set());
    }
}
