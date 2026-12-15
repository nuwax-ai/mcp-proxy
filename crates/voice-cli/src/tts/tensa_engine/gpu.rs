//! [`super`] 的 GPU 侧实现（仅 `cfg(tensa_available)` 编译）。
//!
//! - **VoxCPM2**：专用 OS 线程 `tensa-tts-voxcpm-gpu` 持有 `VoxCpm2Model`（镜像 tensa-server
//!   `crates/server/src/tts.rs` 的 actor：线程内加载、`with_autoreleasepool` 内释放）。
//!   整段合成走 `Synth`，流式走 `SynthStream`（actor 线程推 chunk 到 std mpsc，调用方在
//!   自己的 `spawn_blocking` 线程上驱动 `Synthesizer` callback）。
//! - **IndexTTS-2.5**：`IndexTtsEngine` 自带 actor 线程，直接持有；`synthesize_blocking` /
//!   `synthesize_stream`（同步 Iterator）可在调用方线程使用。

use std::path::Path;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use dashmap::DashMap;
use index_tts_rs_core::config::{EmotionVector, SampleRate, SpeakerSource, VoiceId};
use index_tts_rs_core::{
    EngineConfig as IdxEngineConfig, IndexTtsEngine, SynthesisRequest as IdxSynthesisRequest,
    SynthesisText,
};
use tensa::Backend as _;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};
use voxcpm_rs_core::{
    BUILTIN_PRESETS, SynthesisRequest, VoiceName, VoicePrompt, VoiceStore, VoxCpm2Model,
};

use super::{TensaTtsLoadParams, TensaTtsPool, VoiceInfo};
use crate::models::config::TtsBackend;
use crate::tts::error::TtsError;
use crate::tts::options::{INDEXTTS_EMOTIONS, TtsOptions};
use crate::tts::synthesizer::{SynthesizedAudio, Synthesizer, sanitize_text};

/// 全局 tensa TTS 引擎缓存：按 `backend:model_dir` 索引。
static CACHE: LazyLock<DashMap<crate::tts::EngineKey, Arc<TensaTtsPool>>> =
    LazyLock::new(DashMap::new);
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// 已驻留的 tensa TTS 模型 id 列表（`backend:model_dir`）。
pub fn loaded_model_ids() -> Vec<String> {
    CACHE.iter().map(|kv| kv.key().model_id.clone()).collect()
}

/// 清空缓存（drop 池 → 线程退出 → 显存释放）。仅供测试 / 基准隔离。
pub fn clear_cache() {
    CACHE.clear();
}

/// 线程 drop 守卫（同 `stt::tensa_engine::gpu::Lifecycle`）：最后一份 Arc drop 时 join。
#[derive(Debug)]
struct Lifecycle {
    join: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        if let Some(join) = self.join.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = join.join();
        }
    }
}

// ===========================================================================
// VoxCPM2：专用线程 actor
// ===========================================================================

enum VoxCmd {
    /// 整段合成
    Synth {
        req: SynthesisRequest,
        reply: oneshot::Sender<Result<(Vec<f32>, u32), String>>,
    },
    /// 流式合成：chunk 经 std mpsc 推给调用方（有界，背压）；调用方停止接收 → 回调返回 false 中断
    SynthStream {
        req: SynthesisRequest,
        chunks: SyncSender<(Vec<f32>, bool)>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
}

/// 可 Clone 的 VoxCPM 引擎句柄；真正的 `VoxCpm2Model` 在专用线程上。
#[derive(Clone, Debug)]
struct VoxCpmHandle {
    tx: mpsc::Sender<VoxCmd>,
    sample_rate: u32,
    /// 仅供 Drop 守卫，不读取
    #[allow(dead_code)]
    lifecycle: Arc<Lifecycle>,
}

impl VoxCpmHandle {
    fn spawn(model_dir: &Path) -> Result<Self, TtsError> {
        let backend = crate::tensa::gpu::backend().map_err(TtsError::InitFailed)?;
        let (tx, mut rx) = mpsc::channel::<VoxCmd>(16);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<u32, String>>();
        let model_dir = model_dir.to_path_buf();
        let model_dir_err = model_dir.clone();

        let join = thread::Builder::new()
            .name("tensa-tts-voxcpm-gpu".to_owned())
            .spawn(move || {
                let model = match VoxCpm2Model::from_pretrained_on(
                    Arc::clone(&backend),
                    &model_dir.display().to_string(),
                ) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e.to_string()));
                        return;
                    }
                };
                let sample_rate = model.sample_rate();
                if ready_tx.send(Ok(sample_rate)).is_err() {
                    backend.with_autoreleasepool(|| drop(model));
                    return;
                }
                info!(
                    model_dir = %model_dir.display(),
                    sample_rate,
                    "tensa VoxCPM2 engine ready on dedicated thread"
                );

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        VoxCmd::Synth { req, reply } => {
                            let r = model
                                .synthesize(&req)
                                .map(|(samples, stats)| (samples, stats.sample_rate))
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                        VoxCmd::SynthStream { req, chunks, reply } => {
                            let r = model
                                .synthesize_streaming(&req, |chunk| {
                                    chunks.send((chunk.samples, chunk.is_final)).is_ok()
                                })
                                .map(|stats| stats.total_samples)
                                .map_err(|e| e.to_string());
                            let _ = reply.send(r);
                        }
                    }
                }

                backend.with_autoreleasepool(|| drop(model));
                debug!("tensa-tts-voxcpm-gpu thread exited cleanly; GPU memory reclaimed");
            })
            .map_err(|e| TtsError::InitFailed(format!("spawn tensa-tts-voxcpm-gpu: {e}")))?;

        let sample_rate = ready_rx
            .blocking_recv()
            .map_err(|_| {
                TtsError::InitFailed("tensa-tts-voxcpm-gpu exited before readiness".into())
            })?
            .map_err(|reason| {
                TtsError::InitFailed(format!(
                    "load VoxCPM2 from {} failed: {reason}",
                    model_dir_err.display()
                ))
            })?;

        Ok(Self {
            tx,
            sample_rate,
            lifecycle: Arc::new(Lifecycle {
                join: Mutex::new(Some(join)),
            }),
        })
    }

    fn synth(&self, req: SynthesisRequest) -> Result<(Vec<f32>, u32), TtsError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .blocking_send(VoxCmd::Synth {
                req,
                reply: reply_tx,
            })
            .map_err(|_| TtsError::SynthFailed("tensa VoxCPM worker thread stopped".into()))?;
        reply_rx
            .blocking_recv()
            .map_err(|_| TtsError::SynthFailed("tensa VoxCPM worker dropped reply".into()))?
            .map_err(TtsError::SynthFailed)
    }

    /// 流式：actor 推 chunk，本线程驱动 callback（callback 返回 false → 停止接收 → actor 中断）。
    fn synth_stream<F>(&self, req: SynthesisRequest, mut callback: F) -> Result<usize, TtsError>
    where
        F: FnMut(&[f32], f32) -> bool,
    {
        let (chunk_tx, chunk_rx) = std::sync::mpsc::sync_channel::<(Vec<f32>, bool)>(4);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .blocking_send(VoxCmd::SynthStream {
                req,
                chunks: chunk_tx,
                reply: reply_tx,
            })
            .map_err(|_| TtsError::SynthFailed("tensa VoxCPM worker thread stopped".into()))?;
        let mut total = 0usize;
        let mut aborted = false;
        for (idx, (samples, is_final)) in chunk_rx.into_iter().enumerate() {
            total += samples.len();
            // 进度：总长未知，按 chunk 序号粗估，末 chunk 置 1.0（仅用于事件，不影响音频）
            let progress = if is_final {
                1.0
            } else {
                ((idx + 1) as f32 * 0.08).min(0.95)
            };
            if !callback(&samples, progress) {
                aborted = true;
                break;
            }
        }
        if aborted {
            warn!("tensa VoxCPM streaming aborted by callback (cancel / client gone)");
            return Ok(total);
        }
        reply_rx
            .blocking_recv()
            .map_err(|_| TtsError::SynthFailed("tensa VoxCPM worker dropped reply".into()))?
            .map_err(TtsError::SynthFailed)
    }
}

// ===========================================================================
// 统一引擎封装
// ===========================================================================

enum Inner {
    VoxCpm(VoxCpmHandle),
    IndexTts {
        engine: Box<IndexTtsEngine>,
        sample_rate: u32,
    },
}

/// tensa TTS 引擎实例（池化；`Arc<Mutex<_>>` 串行）。实现 [`Synthesizer`] 供三条路径复用。
pub struct TensaTtsEngine {
    inner: Inner,
    /// model-level 默认（VoxCPM）：去噪步数 / CFG scale（请求可覆盖）
    inference_timesteps: u32,
    cfg_value: f32,
    /// VoxCPM 已保存音色库（`~/.voxcpm`，懒打开）
    voice_store: OnceLock<Result<VoiceStore, String>>,
}

impl std::fmt::Debug for TensaTtsEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Inner::VoxCpm(h) => f
                .debug_struct("TensaTtsEngine::VoxCpm")
                .field("sample_rate", &h.sample_rate)
                .finish(),
            Inner::IndexTts { sample_rate, .. } => f
                .debug_struct("TensaTtsEngine::IndexTts")
                .field("sample_rate", sample_rate)
                .finish(),
        }
    }
}

impl TensaTtsEngine {
    fn load(params: &TensaTtsLoadParams) -> Result<Self, TtsError> {
        let started = Instant::now();
        let inner = match params.backend {
            TtsBackend::VoxCpm => Inner::VoxCpm(VoxCpmHandle::spawn(&params.model_dir)?),
            TtsBackend::IndexTts => {
                let sr = SampleRate::try_from(params.sample_rate)
                    .map_err(|e| TtsError::InvalidInput(format!("indextts sample_rate: {e}")))?;
                let cfg = IdxEngineConfig::builder()
                    .model_dir(Some(params.model_dir.clone()))
                    .sample_rate(sr)
                    .build();
                let engine = IndexTtsEngine::start(cfg).map_err(|e| {
                    TtsError::InitFailed(format!(
                        "start IndexTTS-2.5 from {} failed: {e}",
                        params.model_dir.display()
                    ))
                })?;
                Inner::IndexTts {
                    engine: Box::new(engine),
                    sample_rate: params.sample_rate,
                }
            }
            TtsBackend::Kokoro | TtsBackend::ZipVoice => unreachable!("is_tensa 已保证"),
        };
        info!(
            backend = super::backend_as_str(params.backend),
            model_dir = %params.model_dir.display(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "tensa TTS engine loaded"
        );
        Ok(Self {
            inner,
            inference_timesteps: params.inference_timesteps,
            cfg_value: params.cfg_value,
            voice_store: OnceLock::new(),
        })
    }

    fn voxcpm_store(&self) -> Result<&VoiceStore, TtsError> {
        self.voice_store
            .get_or_init(|| VoiceStore::open(VoiceStore::default_dir()).map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| TtsError::InitFailed(format!("open VoxCPM VoiceStore: {e}")))
    }

    /// voice-cli 参数 → VoxCPM `SynthesisRequest`
    fn build_voxcpm_request(
        &self,
        text: &str,
        opts: &TtsOptions,
    ) -> Result<SynthesisRequest, TtsError> {
        let t = &opts.tensa;
        // TypedBuilder 是 typestate：setter 改变 builder 类型，可选字段 build 后直接赋值
        let mut req = SynthesisRequest::builder()
            .text(sanitize_text(text))
            .inference_timesteps(t.inference_timesteps.unwrap_or(self.inference_timesteps) as usize)
            .cfg_value(t.cfg_value.unwrap_or(self.cfg_value))
            .speed(opts.speed)
            .build();
        if let Some(instruct) = &t.instruct {
            req.instruct = Some(instruct.clone());
        }
        if let Some(r) = &opts.reference {
            let audio = (r.samples.clone(), r.sample_rate.max(0) as u32);
            // reference_text 有值 → continuation（prompt_audio + prompt_text）；否则零样本克隆（ref_audio）
            req.voice_prompt = Some(if r.text.trim().is_empty() {
                VoicePrompt {
                    ref_audio: Some(audio),
                    prompt_audio: None,
                    prompt_text: None,
                    trim_silence_vad: true,
                }
            } else {
                VoicePrompt {
                    ref_audio: None,
                    prompt_audio: Some(audio),
                    prompt_text: Some(r.text.clone()),
                    trim_silence_vad: true,
                }
            });
        } else if let Some(voice) = &t.voice {
            let preset_req = req.clone();
            req = match preset_req.with_preset(voice) {
                Ok(r) => r,
                Err(preset_err) => {
                    let store = self.voxcpm_store()?;
                    let name = VoiceName::parse(voice)
                        .map_err(|e| TtsError::InvalidInput(format!("voice `{voice}`: {e}")))?;
                    req.with_saved_voice(store, &name).map_err(|e| {
                        let presets: Vec<&str> = BUILTIN_PRESETS.iter().map(|p| p.id).collect();
                        TtsError::InvalidInput(format!(
                            "voice `{voice}` 既不是 VoxCPM 内置 preset（{preset_err}）也不是已保存音色\
                             （{e}；目录 {}）；内置：{}",
                            VoiceStore::default_dir().display(),
                            presets.join(" / ")
                        ))
                    })?
                }
            };
        }
        req.validate()
            .map_err(|e| TtsError::InvalidInput(format!("VoxCPM 请求参数非法: {e}")))?;
        Ok(req)
    }

    /// voice-cli 参数 → IndexTTS `SynthesisRequest` + 保活的临时参考 WAV
    fn build_indextts_request(
        &self,
        text: &str,
        opts: &TtsOptions,
        sample_rate: u32,
    ) -> Result<(IdxSynthesisRequest, Option<tempfile::NamedTempFile>), TtsError> {
        let t = &opts.tensa;
        let text_syn = SynthesisText::new(sanitize_text(text))
            .map_err(|e| TtsError::InvalidInput(format!("IndexTTS 文本校验失败: {e}")))?;
        let (speaker, tmp_wav) = if let Some(r) = &opts.reference {
            // IndexTTS 参考音频走文件路径：写临时 WAV（16-bit PCM），请求期间保活
            let bytes = crate::tts::audio_encode::to_wav_bytes(&r.samples, r.sample_rate)?;
            let tmp = tempfile::Builder::new()
                .suffix(".wav")
                .tempfile()
                .map_err(|e| TtsError::InvalidInput(format!("创建临时 WAV 失败: {e}")))?;
            std::fs::write(tmp.path(), &bytes)
                .map_err(|e| TtsError::InvalidInput(format!("写临时 WAV 失败: {e}")))?;
            (
                SpeakerSource::ReferenceAudio(tmp.path().to_path_buf()),
                Some(tmp),
            )
        } else if let Some(v) = &t.voice {
            let id =
                VoiceId::new(v).map_err(|e| TtsError::InvalidInput(format!("voice `{v}`: {e}")))?;
            (SpeakerSource::VoiceId(id), None)
        } else {
            return Err(TtsError::InvalidInput(
                "IndexTTS 需要 voice（.itts_voice 档案名）或 reference_audio（base64 WAV）".into(),
            ));
        };
        let emo = match &t.emotion {
            Some(name) => {
                let idx = INDEXTTS_EMOTIONS
                    .iter()
                    .position(|e| e.eq_ignore_ascii_case(name.trim()))
                    .ok_or_else(|| {
                        TtsError::InvalidInput(format!(
                            "emotion 不支持 `{name}`；支持：{}",
                            INDEXTTS_EMOTIONS.join(" / ")
                        ))
                    })?;
                let mut w = [0.0f32; 8];
                w[idx] = 1.0;
                Some(
                    EmotionVector::new(w)
                        .map_err(|e| TtsError::InvalidInput(format!("emo_vector: {e}")))?,
                )
            }
            None => None,
        };
        let sr = SampleRate::try_from(sample_rate)
            .map_err(|e| TtsError::InvalidInput(format!("indextts sample_rate: {e}")))?;
        let req = IdxSynthesisRequest::builder()
            .text(text_syn)
            .speaker(speaker)
            .emo_vector(emo)
            .sample_rate(sr)
            .build();
        Ok((req, tmp_wav))
    }

    fn pcm16_to_f32(pcm: &[i16]) -> Vec<f32> {
        pcm.iter().map(|s| f32::from(*s) / 32768.0).collect()
    }
}

impl Synthesizer for TensaTtsEngine {
    fn sample_rate(&self) -> i32 {
        match &self.inner {
            Inner::VoxCpm(h) => h.sample_rate as i32,
            Inner::IndexTts { sample_rate, .. } => *sample_rate as i32,
        }
    }

    fn generate<F>(&self, text: &str, opts: &TtsOptions, callback: Option<F>) -> Option<usize>
    where
        F: FnMut(&[f32], f32) -> bool + 'static,
    {
        match callback {
            Some(cb) => self
                .generate_stream_inner(text, opts, cb)
                .map_err(|e| warn!("tensa TTS streaming failed: {e}"))
                .ok(),
            None => self
                .generate_audio(text, opts)
                .map(|a| a.samples.len())
                .map_err(|e| warn!("tensa TTS synthesis failed: {e}"))
                .ok(),
        }
    }

    fn generate_audio(&self, text: &str, opts: &TtsOptions) -> Result<SynthesizedAudio, TtsError> {
        opts.validate()?;
        opts.validate_tensa_speed()?;
        match &self.inner {
            Inner::VoxCpm(h) => {
                let req = self.build_voxcpm_request(text, opts)?;
                let (samples, sample_rate) = h.synth(req)?;
                Ok(SynthesizedAudio {
                    samples,
                    sample_rate: sample_rate as i32,
                })
            }
            Inner::IndexTts { engine, .. } => {
                let (req, _tmp_wav) =
                    self.build_indextts_request(text, opts, self.sample_rate() as u32)?;
                let out = engine
                    .synthesize_blocking(req)
                    .map_err(|e| TtsError::SynthFailed(format!("IndexTTS synthesis: {e}")))?;
                Ok(SynthesizedAudio {
                    samples: Self::pcm16_to_f32(&out.pcm_i16),
                    sample_rate: out.sample_rate as i32,
                })
            }
        }
    }
}

impl TensaTtsEngine {
    fn generate_stream_inner<F>(
        &self,
        text: &str,
        opts: &TtsOptions,
        mut cb: F,
    ) -> Result<usize, TtsError>
    where
        F: FnMut(&[f32], f32) -> bool,
    {
        opts.validate()?;
        opts.validate_tensa_speed()?;
        match &self.inner {
            Inner::VoxCpm(h) => {
                let req = self.build_voxcpm_request(text, opts)?;
                h.synth_stream(req, cb)
            }
            Inner::IndexTts { engine, .. } => {
                let (req, _tmp_wav) =
                    self.build_indextts_request(text, opts, self.sample_rate() as u32)?;
                let stream = engine
                    .synthesize_stream(req)
                    .map_err(|e| TtsError::SynthFailed(format!("IndexTTS stream: {e}")))?;
                let mut total = 0usize;
                for chunk in stream {
                    let chunk =
                        chunk.map_err(|e| TtsError::SynthFailed(format!("IndexTTS chunk: {e}")))?;
                    let progress = if chunk.total_segments == 0 {
                        1.0
                    } else {
                        (chunk.segment_index as f32 + 1.0) / chunk.total_segments as f32
                    };
                    let samples = Self::pcm16_to_f32(&chunk.pcm_i16);
                    total += samples.len();
                    if !cb(&samples, progress.min(1.0)) {
                        warn!("tensa IndexTTS streaming aborted by callback");
                        break;
                    }
                }
                Ok(total)
            }
        }
    }
}

/// 获取或初始化 tensa TTS 引擎池（幂等；阻塞，调用方在 `spawn_blocking` 内）。
pub fn get_or_init_engine(params: &TensaTtsLoadParams) -> Result<Arc<TensaTtsPool>, TtsError> {
    let key = params.key();
    if let Some(p) = CACHE.get(&key) {
        return Ok(p.clone());
    }
    let _g = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(p) = CACHE.get(&key) {
        return Ok(p.clone());
    }
    let pool_size = params.pool_size.max(1);
    let mut instances = Vec::with_capacity(pool_size);
    for i in 0..pool_size {
        let engine = TensaTtsEngine::load(params)?;
        debug!(
            "tensa TTS engine pool {}/{} ready ({})",
            i + 1,
            pool_size,
            key.model_id
        );
        instances.push(Arc::new(Mutex::new(engine)));
    }
    let pool = Arc::new(TensaTtsPool::new(instances));
    CACHE.insert(key, pool.clone());
    Ok(pool)
}

/// 音色目录（不加载模型权重）：
/// - VoxCPM：内置 presets + `~/.voxcpm` 已保存音色（目录不存在则只列 presets）
/// - IndexTTS：默认 voices 目录下的 `.itts_voice` 档案
pub fn voice_catalog(params: &TensaTtsLoadParams) -> Result<Vec<VoiceInfo>, TtsError> {
    match params.backend {
        TtsBackend::VoxCpm => {
            let mut out: Vec<VoiceInfo> = BUILTIN_PRESETS
                .iter()
                .map(|p| VoiceInfo {
                    id: p.id.to_owned(),
                    name: p.label_zh.to_owned(),
                    kind: "preset",
                })
                .collect();
            if VoiceStore::default_dir().is_dir() {
                let store = VoiceStore::open(VoiceStore::default_dir())
                    .map_err(|e| TtsError::InitFailed(format!("open VoxCPM VoiceStore: {e}")))?;
                for v in store
                    .list()
                    .map_err(|e| TtsError::InitFailed(format!("list VoxCPM voices: {e}")))?
                {
                    out.push(VoiceInfo {
                        id: v.name.as_str().to_owned(),
                        name: v.description.unwrap_or_else(|| v.name.as_str().to_owned()),
                        kind: "stored",
                    });
                }
            }
            Ok(out)
        }
        TtsBackend::IndexTts => {
            let store = index_tts_rs_core::VoiceStore::with_default_dir()
                .map_err(|e| TtsError::InitFailed(format!("open IndexTTS VoiceStore: {e}")))?;
            let entries = store
                .list()
                .map_err(|e| TtsError::InitFailed(format!("list IndexTTS voices: {e}")))?;
            Ok(entries
                .into_iter()
                .map(|e| VoiceInfo {
                    name: e.voice_id.clone(),
                    id: e.voice_id,
                    kind: "itts",
                })
                .collect())
        }
        TtsBackend::Kokoro | TtsBackend::ZipVoice => Err(TtsError::InvalidInput(format!(
            "voice_catalog 收到非 tensa 后端 {:?}",
            params.backend
        ))),
    }
}

// 编译期保证 stub 与 gpu API 同形（函数签名变更时两边一起改）
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm16_conversion_covers_full_scale() {
        let f = TensaTtsEngine::pcm16_to_f32(&[0, i16::MAX, i16::MIN]);
        assert_eq!(f[0], 0.0);
        assert!((f[1] - 0.99997).abs() < 1e-4);
        assert!((f[2] + 1.0).abs() < 1e-4);
    }

    #[test]
    fn emotion_index_lookup_matches_emotion_vector_order() {
        // INDEXTTS_EMOTIONS 顺序须与 index-tts-rs-core EmotionVector 字段顺序一致
        let v = EmotionVector::new([1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]).unwrap();
        assert!(format!("{v:?}").contains("happy: 1.0"));
        assert_eq!(INDEXTTS_EMOTIONS[0], "happy");
    }
}
