//! [`super`] 的 GPU 侧实现（仅 `cfg(tensa_available)` 编译）。
//!
//! 镜像 tensa-server `crates/server/src/asr.rs` 的 `LoadedCohereAsr`：每个引擎实例一个专用
//! OS 线程（`tensa-asr-gpu`）持有 `TranscribeEngine`，加载在线程内完成，ready oneshot 回传
//! `(model_id, precision, residency_bytes)`；线程退出时在 `with_autoreleasepool` 内 drop 引擎，
//! 把显存还给系统。

use std::path::Path;
use std::str::FromStr as _;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use cohere_transcribe::{
    EngineConfig, Language, Precision, TranscribeEngine, TranscribeOptions, TranscribeResult,
    TranscriptMode,
};
use dashmap::DashMap;
use tensa::Backend as _;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info};

use super::{TensaAsrLoadParams, TensaRequestOptions, primary_language_subtag};
use crate::models::config::{OutputScript, TensaPrecision, TensaTranscriptMode};
use crate::models::request::{TranscriptionResponse, WordTimestamp};
use crate::pool::Pool;
use crate::stt::engine_pool::EngineKey;
use crate::stt::error::SttError;
use crate::stt::{
    attach_spacing, convert_if_needed, group_words_into_segments, infer_language_from_text,
};

/// tensa ASR 引擎池（N 个专用线程实例，round-robin 分配）。复用 [`Pool`]。
pub type TensaAsrPool = Pool<TensaAsrActor>;

/// 全局 tensa ASR 引擎缓存：按 model_id（= 模型目录）索引，每项是 N 实例池。
static TENSA_ASR_CACHE: LazyLock<DashMap<EngineKey, Arc<TensaAsrPool>>> =
    LazyLock::new(DashMap::new);

/// 初始化串行锁（double-checked locking 用）。
static INIT_LOCK: Mutex<()> = Mutex::new(());

/// 清空 tensa ASR 引擎缓存（drop 池 → actor → 线程退出 → 显存释放）。仅供测试/基准隔离。
pub fn clear_cache() {
    TENSA_ASR_CACHE.clear();
}

/// 已驻留的 tensa ASR 模型 id 列表（供 /health、/models）。
pub fn loaded_model_ids() -> Vec<String> {
    TENSA_ASR_CACHE
        .iter()
        .map(|kv| kv.key().model_id.clone())
        .collect()
}

/// 线程 drop 守卫：持有 JoinHandle。最后一个 `Arc` drop 时 join——线程在所有发送端
/// （`TensaAsrActor.tx`）drop 后 `blocking_recv` 返回 `None` 自然退出，并在 autorelease pool
/// 内释放引擎；本类型保证 join 等待其完成，而不是 detach 后显存延迟释放。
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

enum AsrCmd {
    Transcribe {
        samples: Vec<f32>,
        opts: TranscribeOptions,
        reply: oneshot::Sender<Result<TranscribeResult, String>>,
    },
}

/// 可 Clone 的引擎句柄（mpsc 发送端）；真正的 `TranscribeEngine` 在专用线程上。
#[derive(Clone, Debug)]
pub struct TensaAsrActor {
    tx: mpsc::Sender<AsrCmd>,
    model_id: String,
    precision: String,
    /// 仅供 Drop 守卫（join 专用线程），不读取
    #[allow(dead_code)]
    lifecycle: Arc<Lifecycle>,
}

impl TensaAsrActor {
    /// 启动专用线程并在其上加载模型（阻塞至 ready；调用方在 `spawn_blocking` 内）。
    fn spawn(model_dir: &Path, precision: Precision) -> Result<Self, SttError> {
        let backend = crate::tensa::gpu::backend().map_err(SttError::InitFailed)?;
        let (tx, mut rx) = mpsc::channel::<AsrCmd>(16);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(String, String), String>>();
        let model_dir = model_dir.to_path_buf();
        let model_dir_for_error = model_dir.clone();

        let join = thread::Builder::new()
            .name("tensa-asr-gpu".to_owned())
            .spawn(move || {
                let cfg = EngineConfig::default()
                    .with_model(model_dir.display().to_string())
                    .with_precision(precision)
                    .with_progress(false);
                let mut engine =
                    match TranscribeEngine::from_local_on(Arc::clone(&backend), &model_dir, cfg) {
                        Ok(engine) => {
                            let ready = (
                                engine.model_id().to_owned(),
                                engine.precision().as_str().to_owned(),
                            );
                            if ready_tx.send(Ok(ready)).is_err() {
                                backend.with_autoreleasepool(|| drop(engine));
                                return;
                            }
                            engine
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(err.to_string()));
                            return;
                        }
                    };

                info!(
                    model = engine.model_id(),
                    precision = engine.precision().as_str(),
                    residency_mib = engine.residency_bytes() / (1024 * 1024),
                    "tensa ASR engine ready on dedicated thread"
                );

                // 所有发送端 drop（池被清空）后 blocking_recv 返回 None → 退出并释放引擎
                while let Some(AsrCmd::Transcribe {
                    samples,
                    opts,
                    reply,
                }) = rx.blocking_recv()
                {
                    let res = engine
                        .transcribe_samples_16k(&samples, &opts)
                        .map_err(|e| e.to_string());
                    let _ = reply.send(res);
                }

                backend.with_autoreleasepool(|| drop(engine));
                debug!("tensa-asr-gpu thread exited cleanly; GPU memory reclaimed");
            })
            .map_err(|e| {
                SttError::InitFailed(format!("failed to spawn tensa-asr-gpu thread: {e}"))
            })?;

        let (model_id, precision) = ready_rx
            .blocking_recv()
            .map_err(|_| {
                SttError::InitFailed(
                    "tensa-asr-gpu thread exited before readiness (GPU backend init failed?)"
                        .into(),
                )
            })?
            .map_err(|reason| {
                SttError::InitFailed(format!(
                    "load Cohere Transcribe 2 from {} failed: {reason}",
                    model_dir_for_error.display()
                ))
            })?;

        Ok(Self {
            tx,
            model_id,
            precision,
            lifecycle: Arc::new(Lifecycle {
                join: Mutex::new(Some(join)),
            }),
        })
    }

    /// 引擎报告的模型 id。
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    /// 引擎实际加载的权重精度。
    #[must_use]
    pub fn precision(&self) -> &str {
        &self.precision
    }

    /// 异步转写（tokio 上下文用，如 WS 流式）。
    #[allow(dead_code)] // P3 流式 WS（TensaDecoder）接入时使用
    pub async fn transcribe(
        &self,
        samples: Vec<f32>,
        opts: TranscribeOptions,
    ) -> Result<TranscribeResult, SttError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(AsrCmd::Transcribe {
                samples,
                opts,
                reply: reply_tx,
            })
            .await
            .map_err(|_| SttError::InferFailed("tensa ASR worker thread stopped".into()))?;
        reply_rx
            .await
            .map_err(|_| SttError::InferFailed("tensa ASR worker dropped reply".into()))?
            .map_err(SttError::InferFailed)
    }

    /// 同步转写（`spawn_blocking` 内用；批量路径）。
    pub fn transcribe_blocking(
        &self,
        samples: &[f32],
        opts: TranscribeOptions,
    ) -> Result<TranscribeResult, SttError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .blocking_send(AsrCmd::Transcribe {
                samples: samples.to_vec(),
                opts,
                reply: reply_tx,
            })
            .map_err(|_| SttError::InferFailed("tensa ASR worker thread stopped".into()))?;
        reply_rx
            .blocking_recv()
            .map_err(|_| SttError::InferFailed("tensa ASR worker dropped reply".into()))?
            .map_err(SttError::InferFailed)
    }
}

/// 获取或初始化 tensa ASR 引擎池（幂等；同 key 首次调用加载模型，后续命中缓存）。
///
/// 模型加载是阻塞 IO（秒级），调用方应在 `spawn_blocking` 中调用。
pub fn get_or_init_engine(
    key: EngineKey,
    params: &TensaAsrLoadParams,
) -> Result<Arc<TensaAsrPool>, SttError> {
    // 快路径：命中缓存
    if let Some(p) = TENSA_ASR_CACHE.get(&key) {
        return Ok(p.clone());
    }

    // 慢路径：double-checked locking（不用 DashMap entry api，见模块文档）
    let _g = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(p) = TENSA_ASR_CACHE.get(&key) {
        return Ok(p.clone());
    }

    // Fail Fast：加载前校验必备文件（避免在线程里才报不可读错误）
    validate_model_dir(&params.model_dir)?;

    let precision = to_precision(params.precision);
    let pool_size = params.pool_size.max(1);
    let mut instances = Vec::with_capacity(pool_size);
    for i in 0..pool_size {
        let actor = TensaAsrActor::spawn(&params.model_dir, precision)?;
        debug!(
            "tensa ASR engine pool {}/{} ready (model={model_id}, precision={precision})",
            i + 1,
            pool_size,
            model_id = actor.model_id(),
            precision = actor.precision(),
        );
        instances.push(Arc::new(Mutex::new(actor)));
    }
    let pool = Arc::new(TensaAsrPool::new(instances));
    TENSA_ASR_CACHE.insert(key, pool.clone());
    Ok(pool)
}

/// Fail Fast：按 Cohere Transcribe 2 HF snapshot 布局校验必备文件。
///
/// `processor_config.json` 可选（引擎有内置默认回退）；`alignment_tokenizer/tokenizer.json`
/// 在公开 nano 仓库中**不存在**，fork 侧已回退到主 `tokenizer.json`，故也不作要求。
fn validate_model_dir(dir: &Path) -> Result<(), SttError> {
    let missing = ["config.json", "tokenizer.json"]
        .into_iter()
        .find(|f| !dir.join(f).is_file());
    if let Some(required) = missing {
        return Err(model_not_found(dir, required));
    }
    let has_weights = dir.join("model.safetensors").is_file()
        || dir.join("model.safetensors.index.json").is_file();
    if !has_weights {
        return Err(model_not_found(dir, "model.safetensors"));
    }
    Ok(())
}

fn model_not_found(dir: &Path, required: &str) -> SttError {
    SttError::ModelNotFound {
        model: format!(
            "tensa Cohere Transcribe 2 模型目录 {} 缺少 `{required}`。\
             请下载 CohereLabs/cohere-transcribe-2.0-nano 的 HF snapshot 放到该目录\
            （国内可设 HF_ENDPOINT=https://hf-mirror.com），或调整 whisper.engine.tensa.model_dir",
            dir.display()
        ),
    }
}

fn to_precision(p: TensaPrecision) -> Precision {
    match p {
        TensaPrecision::Bf16 => Precision::Bf16,
        TensaPrecision::Q8 => Precision::Q8,
        TensaPrecision::Q4 => Precision::Q4,
    }
}

/// voice-cli 语种标签 → Cohere `Language`（取主子标签；不支持的语种 Fail Fast 并列出支持列表）。
fn map_language(raw: Option<&str>) -> Result<Language, SttError> {
    let Some(raw) = raw else {
        return Ok(Language::Auto);
    };
    let code = primary_language_subtag(raw);
    if code.is_empty() || code == "auto" {
        return Ok(Language::Auto);
    }
    Language::from_str(&code).map_err(|_| {
        let supported: Vec<&str> = Language::ALL_EXPLICIT.iter().map(|l| l.as_str()).collect();
        SttError::InvalidInput(format!(
            "tensa (Cohere Transcribe 2) 不支持语种 `{raw}`；支持：{}",
            supported.join("/")
        ))
    })
}

/// per-request 参数 → Cohere `TranscribeOptions`（词级时间戳恒开：segments 由 words 聚合而来）。
pub(super) fn to_transcribe_options(
    opts: &TensaRequestOptions,
) -> Result<TranscribeOptions, SttError> {
    let mut o = TranscribeOptions::default();
    o.language = map_language(opts.language.as_deref())?;
    o.mode = match opts.mode.unwrap_or_default() {
        TensaTranscriptMode::Clean => TranscriptMode::Clean,
        TensaTranscriptMode::Verbatim => TranscriptMode::Verbatim,
    };
    o.timestamps = true;
    Ok(o)
}

/// 引擎词级时间戳 → HTTP `WordTimestamp`
fn to_word_timestamps(res: &TranscribeResult) -> Vec<WordTimestamp> {
    res.words
        .iter()
        .map(|w| WordTimestamp {
            start: w.start as f32,
            end: w.end as f32,
            text: w.text.clone(),
        })
        .collect()
}

/// `TranscribeResult` → HTTP `TranscriptionResponse`（含繁→简；词级时间戳原样透出）。
pub(super) fn map_result(res: TranscribeResult, script: OutputScript) -> TranscriptionResponse {
    let words = to_word_timestamps(&res);
    // 空白真值取自引擎完整文本（拉丁 subword / 数字 token 之间不误加空格）
    let tokens = attach_spacing(&res.text, &words);
    let mut segments = group_words_into_segments(
        &tokens,
        crate::stt::WORD_GAP_SEGMENT_S,
        crate::stt::MAX_SEGMENT_DURATION_S,
    );
    // 词级对齐不可用（如 snapshot 缺 alignment_tokenizer，见 fork 侧守卫）时退化为单段，
    // 保证 segments 语义（非空文本至少一段）与其它引擎一致
    if segments.is_empty() && !res.text.trim().is_empty() {
        let end = res.metrics.audio_duration_s as f32;
        segments.push(crate::models::request::Segment {
            start: 0.0,
            end,
            text: convert_if_needed(&res.text, script),
            confidence: 0.0,
        });
    }
    for seg in &mut segments {
        seg.text = convert_if_needed(&seg.text, script);
    }
    if let Some(w) = &res.alignment_warning {
        tracing::warn!(warning = %w, "tensa ASR word alignment incomplete");
    }
    TranscriptionResponse {
        text: convert_if_needed(&res.text, script),
        segments,
        // 引擎返回 Auto（未显式指定语种）时按文本脚本推断 zh/ja，其余留空
        language: match res.language {
            Language::Auto => infer_language_from_text(&res.text).map(str::to_owned),
            lang => Some(lang.as_str().to_owned()),
        },
        duration: Some(res.metrics.audio_duration_s as f32),
        processing_time: 0.0,
        metadata: None,
        words: Some(words),
        mode: Some(res.mode.to_string()),
    }
}

/// 执行一次 tensa 转写：取池实例 → 同步解码 → 映射。调用方在 `spawn_blocking` 内。
pub(super) fn run_invocation(
    load_params: &TensaAsrLoadParams,
    model_id: &str,
    samples: &[f32],
    opts: &TensaRequestOptions,
    script: OutputScript,
) -> Result<TranscriptionResponse, SttError> {
    let key = EngineKey::new(model_id);
    let pool = get_or_init_engine(key, load_params)?;
    let engine_opts = to_transcribe_options(opts)?;
    let inst = pool.pick();
    let actor = inst.lock().unwrap_or_else(|p| p.into_inner());
    let started = Instant::now();
    let res = actor.transcribe_blocking(samples, engine_opts)?;
    let mut response = map_result(res, script);
    response.processing_time = started.elapsed().as_secs_f32();
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_mapping_accepts_primary_subtag_and_auto() {
        assert_eq!(map_language(None).unwrap(), Language::Auto);
        assert_eq!(map_language(Some("")).unwrap(), Language::Auto);
        assert_eq!(map_language(Some("zh-CN")).unwrap(), Language::Zh);
        assert_eq!(map_language(Some("EN_us")).unwrap(), Language::En);
        assert_eq!(map_language(Some("ja")).unwrap(), Language::Ja);
    }

    #[test]
    fn language_mapping_rejects_unsupported_language_with_list() {
        let err = map_language(Some("th")).unwrap_err();
        match err {
            SttError::InvalidInput(msg) => {
                assert!(msg.contains("`th`"), "{msg}");
                assert!(msg.contains("zh") && msg.contains("en"), "{msg}");
            }
            other => panic!("expected InvalidInput, got {other:?}"),
        }
    }

    #[test]
    fn request_options_default_to_clean_with_timestamps() {
        let opts = to_transcribe_options(&TensaRequestOptions::default()).unwrap();
        assert_eq!(opts.mode, TranscriptMode::Clean);
        assert!(opts.timestamps);
    }

    #[test]
    fn model_dir_validation_reports_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let err = validate_model_dir(dir.path()).unwrap_err();
        match err {
            SttError::ModelNotFound { model } => {
                assert!(model.contains("config.json"), "{model}");
                assert!(model.contains("cohere-transcribe-2.0-nano"), "{model}");
            }
            other => panic!("expected ModelNotFound, got {other:?}"),
        }
    }

    #[test]
    fn get_or_init_fails_fast_on_missing_model_dir() {
        let dir = tempfile::tempdir().unwrap();
        let params = TensaAsrLoadParams {
            model_dir: dir.path().to_path_buf(),
            precision: TensaPrecision::Bf16,
            pool_size: 1,
        };
        let key = EngineKey::new(format!("missing-{}", dir.path().display()));
        let err = match get_or_init_engine(key, &params) {
            Err(e) => e,
            Ok(_) => panic!("expected missing model dir to fail"),
        };
        assert!(matches!(err, SttError::ModelNotFound { .. }), "{err:?}");
    }
}

// ===========================================================================
// 流式解码器（P3）：全量 buffer 单次解码 + 词→段聚合，与 `WhisperDecoder` 同策略
// ===========================================================================

/// 流式 `Decoder` 实现（真实）。Cohere 离线模型无真流式：`StreamingSession` 按
/// `streaming.decode_interval_sec` 周期性把当前全量 buffer 交给本解码器，Local Agreement 2 负责
/// 稳定前缀提交——模型 ~40–100× RT，重解码开销可忽略。
#[derive(Debug, Clone)]
pub struct TensaDecoder {
    pub load_params: TensaAsrLoadParams,
    pub opts: TensaRequestOptions,
}

impl crate::stt::Decoder for TensaDecoder {
    /// 握手期预热：加载模型到 GPU（阻塞；调用方在 spawn_blocking 内）
    fn prepare(&self) -> Result<(), SttError> {
        get_or_init_engine(
            crate::stt::EngineKey::new(self.load_params.model_dir.display().to_string()),
            &self.load_params,
        )
        .map(|_| ())
    }

    fn decode(
        &self,
        samples: &[f32],
    ) -> Result<Vec<crate::stt::local_agreement::SttSegment>, SttError> {
        let key = crate::stt::EngineKey::new(self.load_params.model_dir.display().to_string());
        let pool = get_or_init_engine(key, &self.load_params)?;
        let inst = pool.pick();
        // try_lock：解码不可中断，超时会话的孤儿任务会持锁跑完；快速失败让客户端重试（同 whisper）
        let actor = match inst.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(SttError::EngineBusy(
                    "解码引擎忙（其它会话占用），请稍后重试".to_string(),
                ));
            }
        };
        let engine_opts = to_transcribe_options(&self.opts)?;
        let res = actor.transcribe_blocking(samples, engine_opts)?;
        let words = to_word_timestamps(&res);
        let tokens = attach_spacing(&res.text, &words);
        Ok(group_words_into_segments(
            &tokens,
            crate::stt::WORD_GAP_SEGMENT_S,
            crate::stt::MAX_SEGMENT_DURATION_S,
        )
        .into_iter()
        .map(|s| crate::stt::local_agreement::SttSegment {
            start: s.start,
            end: s.end,
            text: s.text,
        })
        .collect())
    }
}
