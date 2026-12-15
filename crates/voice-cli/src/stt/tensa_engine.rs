//! tensa STT 引擎接入：Cohere Transcribe 2（Apple Metal / NVIDIA CUDA）。
//!
//! # 结构（与 [`crate::stt::sherpa_engine_pool`] 同构，便于对照）
//! - 进程级 `DashMap<EngineKey, Arc<TensaAsrPool>>` 缓存 + double-checked `INIT_LOCK`
//!   （**不用** DashMap entry api：避免 shard 锁内再拿 `INIT_LOCK` 的嵌套死锁）
//! - 每个引擎实例 = **一个专用 OS 线程**（`tensa-asr-gpu`）持有 `TranscribeEngine`，
//!   对外是可 Clone 的 mpsc 句柄 [`TensaAsrActor`]。GPU 上下文线程安全，但 autorelease pool /
//!   不阻塞 tokio 的考量与 tensa-server 一致（见其 `crates/server/src/asr.rs`）
//! - `pool_size > 1` → N 个实例（N× 显存），`crate::pool::Pool` round-robin
//!
//! # 平台门控
//! 本模块**两种构建都编译**（配置解析 / 参数映射 / 分派产物构造不需要 GPU），只有
//! `#[cfg(tensa_available)] mod gpu` 内部触碰 tensa crate；非 GPU 构建调用执行入口返回
//! [`NOT_COMPILED_MSG`]（`Config::validate()` 已在前一步 fail-fast，这里是兜底）。
//!
//! 设计见 `spec/TENSA_BACKEND_PLAN.md` §3.4。

use std::path::PathBuf;

use crate::models::config::{
    Config, OutputScript, SttBackend, TensaPrecision, TensaTranscriptMode,
};
use crate::models::request::TranscriptionResponse;
use crate::stt::engine_pool::SttInvocation;
use crate::stt::error::SttError;

/// 当前构建未启用 tensa GPU 后端时的统一错误文案。
pub const NOT_COMPILED_MSG: &str = "tensa STT 后端未编译进当前构建：macOS 请用 `--features tensa`，\
     Linux/NVIDIA 请用 `--features tensa-cuda` 重新编译（见 spec/TENSA_BACKEND_PLAN.md）";

/// tensa STT 引擎加载参数（model-level）。纯数据，非 GPU 构建也可构造（config 校验 / 测试用）。
#[derive(Debug, Clone)]
pub struct TensaAsrLoadParams {
    /// Cohere Transcribe 2 模型目录（HF snapshot 原样）
    pub model_dir: PathBuf,
    /// 权重精度（加载时决定）
    pub precision: TensaPrecision,
    /// 引擎池大小（clamp 到 >= 1）
    pub pool_size: usize,
}

/// per-request tensa 参数（`None` = 引擎默认：自动语种；模式由调用方按 config 默认填好）。
#[derive(Debug, Clone, Default)]
pub struct TensaRequestOptions {
    /// 目标语种（BCP-47；取主子标签映射到 Cohere 的 14 种语言）
    pub language: Option<String>,
    /// 转写模式（请求 `mode=` 覆盖 config 默认）
    pub mode: Option<TensaTranscriptMode>,
}

/// 从 config 构造批量分派产物（`/transcribe` 与异步 pipeline 共用，消除两处重复）。
pub fn invocation_from_config(config: &Config) -> Result<SttInvocation, SttError> {
    let t = &config.whisper.engine.tensa;
    let model_dir = t.resolve_model_dir(&config.whisper.models_dir);
    let model_id = model_dir.display().to_string();
    Ok(SttInvocation::Tensa {
        model_id,
        load_params: TensaAsrLoadParams {
            model_dir,
            precision: t.precision,
            pool_size: t.pool_size,
        },
    })
}

/// 合并 per-request 参数：请求字段优先，回退 config 默认（模式）；语种由调用方合并
/// （请求 → `whisper.engine.default_language`，与 whisper 路径一致）。
pub fn request_options(
    config: &Config,
    language: Option<String>,
    mode: Option<TensaTranscriptMode>,
) -> TensaRequestOptions {
    TensaRequestOptions {
        language,
        mode: Some(mode.unwrap_or(config.whisper.engine.tensa.mode)),
    }
}

/// 执行一次 tensa 转写（**同步阻塞**；调用方在 `spawn_blocking` 内调用，与 sherpa 路径同构）。
///
/// `samples` 须为 16 kHz / mono / f32（复用 `crate::stt::audio::to_whisper_samples`，引擎无关）。
#[allow(clippy::too_many_arguments)]
pub fn run_invocation(
    load_params: &TensaAsrLoadParams,
    model_id: &str,
    samples: &[f32],
    opts: &TensaRequestOptions,
    script: OutputScript,
) -> Result<TranscriptionResponse, SttError> {
    #[cfg(tensa_available)]
    {
        gpu::run_invocation(load_params, model_id, samples, opts, script)
    }
    #[cfg(not(tensa_available))]
    {
        let _ = (load_params, model_id, samples, opts, script);
        Err(SttError::InitFailed(NOT_COMPILED_MSG.to_owned()))
    }
}

/// 预热引擎池（启动期 `tensa.preload: true`；阻塞，调用方在 `spawn_blocking` 内）。
pub fn preload(config: &Config) -> Result<(), SttError> {
    if !matches!(config.whisper.engine.backend, SttBackend::Tensa) {
        return Ok(());
    }
    let load_params = match invocation_from_config(config)? {
        SttInvocation::Tensa { load_params, .. } => load_params,
        // invocation_from_config 只产出 Tensa 变体；防御未来改动
        _ => return Ok(()),
    };
    #[cfg(tensa_available)]
    let result = {
        let key = crate::stt::EngineKey::new(load_params.model_dir.display().to_string());
        gpu::get_or_init_engine(key, &load_params).map(|_| ())
    };
    #[cfg(not(tensa_available))]
    let result = {
        let _ = load_params;
        Err::<(), _>(SttError::InitFailed(NOT_COMPILED_MSG.to_owned()))
    };
    result
}

/// 取 BCP-47 语种标签的主子标签（`"zh-CN"` / `"zh_CN"` / `"ZH"` → `"zh"`）。
pub fn primary_language_subtag(raw: &str) -> String {
    raw.trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

#[cfg(tensa_available)]
pub(crate) mod gpu;
#[cfg(tensa_available)]
pub use gpu::TensaDecoder;

/// 流式解码器构造参数（P3）：批量同款 load_params + 流式 per-request 参数。
#[derive(Debug, Clone)]
pub struct TensaStreamParams {
    pub load_params: TensaAsrLoadParams,
    pub opts: TensaRequestOptions,
}

/// 从 config 构造流式参数：模型目录同批量；语种取 `whisper.engine.default_language`；
/// 模式取 config 默认（流式协议无 mode 字段）。
pub fn stream_params_from_config(config: &Config) -> Result<TensaStreamParams, SttError> {
    let load_params = match invocation_from_config(config)? {
        SttInvocation::Tensa { load_params, .. } => load_params,
        // invocation_from_config 只产出 Tensa 变体；防御未来改动
        _ => return Err(SttError::InitFailed("expected Tensa invocation".into())),
    };
    let opts = request_options(config, config.whisper.engine.default_language.clone(), None);
    Ok(TensaStreamParams { load_params, opts })
}

/// 已驻留的 tensa ASR 模型 id 列表（供 /health、/models；非 GPU 构建恒空）。
#[must_use]
pub fn loaded_model_ids() -> Vec<String> {
    #[cfg(tensa_available)]
    {
        gpu::loaded_model_ids()
    }
    #[cfg(not(tensa_available))]
    {
        Vec::new()
    }
}

/// 清空 tensa ASR 引擎缓存（测试 / 基准隔离用；非 GPU 构建为 no-op）。
pub fn clear_cache() {
    #[cfg(tensa_available)]
    {
        gpu::clear_cache();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primary_subtag_strips_region_and_script() {
        assert_eq!(primary_language_subtag("zh-CN"), "zh");
        assert_eq!(primary_language_subtag("zh_Hant_TW"), "zh");
        assert_eq!(primary_language_subtag("  EN  "), "en");
        assert_eq!(primary_language_subtag(""), "");
    }

    #[test]
    fn invocation_from_config_uses_default_model_dir_under_models_dir() {
        let cfg = Config::default();
        let inv = invocation_from_config(&cfg).expect("invocation");
        let SttInvocation::Tensa {
            model_id,
            load_params,
        } = inv
        else {
            panic!("expected Tensa invocation");
        };
        let expected = std::path::Path::new(&cfg.whisper.models_dir)
            .join("tensa")
            .join(crate::models::config::DEFAULT_TENSA_ASR_DIR);
        assert_eq!(load_params.model_dir, expected);
        assert_eq!(model_id, expected.display().to_string());
        assert_eq!(load_params.precision, TensaPrecision::default());
    }

    #[test]
    fn request_options_fall_back_to_config_mode() {
        let cfg = Config::default();
        let opts = request_options(&cfg, Some("zh-CN".into()), None);
        assert_eq!(opts.language.as_deref(), Some("zh-CN"));
        assert_eq!(opts.mode, Some(TensaTranscriptMode::Clean));
        let opts = request_options(&cfg, None, Some(TensaTranscriptMode::Verbatim));
        assert_eq!(opts.mode, Some(TensaTranscriptMode::Verbatim));
    }

    #[test]
    fn stream_params_share_model_dir_and_config_defaults() {
        let cfg = Config::default();
        let p = stream_params_from_config(&cfg).expect("stream params");
        assert_eq!(
            p.load_params.model_dir,
            cfg.whisper
                .engine
                .tensa
                .resolve_model_dir(&cfg.whisper.models_dir)
        );
        assert_eq!(p.opts.mode, Some(TensaTranscriptMode::Clean));
        assert!(p.opts.language.is_none());
    }
}
