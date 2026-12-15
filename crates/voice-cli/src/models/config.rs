use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    /// 服务器配置
    #[serde(default)]
    pub server: ServerConfig,
    /// Whisper 模型配置
    #[serde(default)]
    pub whisper: WhisperConfig,
    /// 日志配置
    pub logging: LoggingConfig,
    /// 守护进程配置
    pub daemon: DaemonConfig,
    /// 任务管理配置
    #[serde(default)]
    pub task_management: TaskManagementConfig,
    /// TTS配置
    #[serde(default)]
    pub tts: TtsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// 服务器监听主机
    pub host: String,
    /// 服务器监听端口
    pub port: u16,
    /// 最大文件大小（字节）
    pub max_file_size: usize,
    /// 是否启用 CORS
    pub cors_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhisperConfig {
    /// 默认 Whisper 模型
    pub default_model: String,
    /// 模型文件存储目录
    pub models_dir: String,
    /// 是否自动下载模型
    pub auto_download: bool,
    /// 支持的模型列表
    pub supported_models: Vec<String>,
    /// 音频处理配置
    pub audio_processing: AudioProcessingConfig,
    /// Worker 配置
    pub workers: WorkersConfig,
    /// STT 引擎配置（P1：transcribe-rs 引擎池 / GPU 加速）
    #[serde(default)]
    pub engine: SttEngineConfig,
    /// 流式配置（P2 LocalAgreement 2 用，P1 仅占位）
    #[serde(default)]
    pub streaming: StreamingConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioProcessingConfig {
    /// 支持的音频格式列表
    pub supported_formats: Vec<String>,
    /// 是否自动转换音频格式
    pub auto_convert: bool,
    /// 音频转换超时时间（秒）
    pub conversion_timeout: u32,
    /// 是否清理临时文件
    pub temp_file_cleanup: bool,
    /// 临时文件保留时间（秒）
    pub temp_file_retention: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkersConfig {
    /// 转录工作线程数
    pub transcription_workers: usize,
    /// 通道缓冲区大小
    pub channel_buffer_size: usize,
    /// Worker 超时时间（秒）
    pub worker_timeout: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoggingConfig {
    /// 日志级别
    pub level: String,
    /// 日志目录
    pub log_dir: String,
    /// 最大日志文件大小
    pub max_file_size: String,
    /// 最大日志文件数量
    pub max_files: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonConfig {
    /// PID 文件路径
    pub pid_file: String,
    /// 日志文件路径
    pub log_file: String,
    /// 工作目录
    pub work_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskManagementConfig {
    /// 最大并发任务数
    pub max_concurrent_tasks: usize,
    /// SQLite 数据库文件路径
    pub sqlite_db_path: String,
    /// 任务重试次数
    pub retry_attempts: usize,
    /// 任务超时时间（秒）
    pub task_timeout_seconds: u64,
    /// 任务保留分钟数
    pub task_retention_minutes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsConfig {
    /// 是否启用 TTS（默认 false；模型未放置时启用也会在请求时返回明确错误）
    #[serde(default)]
    pub enabled: bool,
    /// 最大文本长度
    #[serde(default = "default_tts_max_text_length")]
    pub max_text_length: usize,
    /// 支持的音频格式（仅文档/校验用；实际由 sherpa-onnx 合成 + audio_encode 编码）
    #[serde(default = "default_tts_supported_formats")]
    pub supported_formats: Vec<String>,
    /// TTS 引擎配置（sherpa-onnx 引擎池）
    #[serde(default)]
    pub engine: TtsEngineConfig,
    /// TTS 流式配置（P5 WS 用；P3/P4 仅占位）
    #[serde(default)]
    pub streaming: TtsStreamingConfig,
    /// TTS 异步任务 SQLite DB 路径（独立于 STT 的 tasks.db，隔离 apalis storage）
    #[serde(default = "default_tts_tasks_db_path")]
    pub tasks_db_path: String,
}

/// TTS 引擎类型。
///
/// **默认值随平台切换**（`cfg(tensa_available)`）：GPU 构建默认 `VoxCpm`（tensa，48 kHz），
/// CPU 构建默认 `Kokoro`。请求 `model` 字段可按请求覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TtsBackend {
    #[cfg_attr(not(tensa_available), default)]
    Kokoro,
    /// 零样本克隆引擎（sherpa-onnx ZipVoice；中英双语；每次合成需 reference 音频+文本决定音色）。
    ZipVoice,
    /// tensa GPU 引擎：VoxCPM2（48 kHz，零样本克隆只需参考音频；`instruct` 风格控制；50+ 语种）。
    /// GPU 构建默认。需 `cfg(tensa_available)`，否则 `Config::validate()` 报错。
    #[cfg_attr(tensa_available, default)]
    VoxCpm,
    /// tensa GPU 引擎：IndexTTS-2.5（22.05 kHz / 可选 48k；8 类情感控制；中英日西阿）。
    IndexTts,
}

impl TtsBackend {
    /// 是否为 tensa GPU 引擎（VoxCpm / IndexTts）
    #[must_use]
    pub const fn is_tensa(self) -> bool {
        matches!(self, TtsBackend::VoxCpm | TtsBackend::IndexTts)
    }
}

/// tensa VoxCPM2 引擎配置（仅 [`TtsBackend::VoxCpm`] 生效）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TensaVoxCpmConfig {
    /// 模型目录（HF snapshot 原样：config.json / tokenizer.json / model.safetensors(.index.json)）。
    /// `None` = `{tts.engine.models_dir}/tensa/{DEFAULT_TENSA_VOXCPM_DIR}`
    #[serde(default)]
    pub model_dir: Option<String>,
    /// CFM Euler 去噪步数（默认 10；蒸馏模型 1–4）
    #[serde(default = "default_tensa_voxcpm_timesteps")]
    pub inference_timesteps: u32,
    /// Classifier-Free Guidance scale（默认 2.0；蒸馏模型 1.0）
    #[serde(default = "default_tensa_voxcpm_cfg")]
    pub cfg_value: f32,
}

impl Default for TensaVoxCpmConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            inference_timesteps: default_tensa_voxcpm_timesteps(),
            cfg_value: default_tensa_voxcpm_cfg(),
        }
    }
}

/// tensa IndexTTS-2.5 引擎配置（仅 [`TtsBackend::IndexTts`] 生效）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TensaIndexTtsConfig {
    /// 模型目录（HF snapshot 原样）。`None` = `{tts.engine.models_dir}/tensa/{DEFAULT_TENSA_INDEXTTS_DIR}`
    #[serde(default)]
    pub model_dir: Option<String>,
    /// 输出采样率：`22050`（原生 BigVGAN）/ `48000`（带宽扩展 hi-fi，更慢）
    #[serde(default = "default_tensa_indextts_sample_rate")]
    pub sample_rate: u32,
}

impl Default for TensaIndexTtsConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            sample_rate: default_tensa_indextts_sample_rate(),
        }
    }
}

/// tensa TTS 配置（仅 [`TtsBackend::is_tensa`] 后端生效）。见 spec/TENSA_BACKEND_PLAN.md §3.3。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TensaTtsConfig {
    /// VoxCPM2 配置（仅 `backend: voxcpm`）
    #[serde(default)]
    pub voxcpm: TensaVoxCpmConfig,
    /// IndexTTS-2.5 配置（仅 `backend: indextts`）
    #[serde(default)]
    pub indextts: TensaIndexTtsConfig,
    /// 引擎池大小：1 = 单实例串行；>1 = N 实例 N× 显存（VoxCPM ~3.5 GiB / IndexTTS ~3.6 GiB）
    #[serde(default = "default_tts_pool_size")]
    pub pool_size: usize,
    /// 启动即加载（false = 首请求懒加载；`tts.engine.warmup=true` 时也会预热默认引擎）
    #[serde(default)]
    pub preload: bool,
}

impl Default for TensaTtsConfig {
    fn default() -> Self {
        Self {
            voxcpm: TensaVoxCpmConfig::default(),
            indextts: TensaIndexTtsConfig::default(),
            pool_size: default_tts_pool_size(),
            preload: false,
        }
    }
}

/// tensa VoxCPM2 默认模型目录名（位于 `{tts.engine.models_dir}/tensa/` 下）。
pub const DEFAULT_TENSA_VOXCPM_DIR: &str = "VoxCPM2-8bit";
/// tensa IndexTTS-2.5 默认模型目录名（位于 `{tts.engine.models_dir}/tensa/` 下）。
pub const DEFAULT_TENSA_INDEXTTS_DIR: &str = "IndexTTS-2.5-mlx";

fn default_tensa_voxcpm_timesteps() -> u32 {
    10
}
fn default_tensa_voxcpm_cfg() -> f32 {
    2.0
}
fn default_tensa_indextts_sample_rate() -> u32 {
    22050
}

impl TensaTtsConfig {
    /// 解析 tensa TTS 模型目录：显式 `model_dir` 优先，否则 `{models_dir}/tensa/<默认目录名>`。
    /// 非 tensa 后端返回 `None`。
    #[must_use]
    pub fn resolve_model_dir(
        &self,
        backend: TtsBackend,
        models_dir: &str,
    ) -> Option<std::path::PathBuf> {
        let (explicit, default_dir) = match backend {
            TtsBackend::VoxCpm => (&self.voxcpm.model_dir, DEFAULT_TENSA_VOXCPM_DIR),
            TtsBackend::IndexTts => (&self.indextts.model_dir, DEFAULT_TENSA_INDEXTTS_DIR),
            TtsBackend::Kokoro | TtsBackend::ZipVoice => return None,
        };
        Some(match explicit {
            Some(d) if !d.trim().is_empty() => std::path::PathBuf::from(d.trim()),
            _ => std::path::Path::new(models_dir)
                .join("tensa")
                .join(default_dir),
        })
    }
}

/// ZipVoice 预置音色 profile（启动期加载 `reference_wav` 缓存；请求 `voice:"{name}"` 引用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZipVoiceProfile {
    /// 音色名（请求 `voice` 字段引用）。
    pub name: String,
    /// 参考音频路径（WAV；启动期解码成 f32 PCM 缓存）。
    pub reference_wav: String,
    /// 参考音频的**精确转写文本**（须与音频内容严格一致，否则克隆质量下降）。
    pub reference_text: String,
}

/// ZipVoice 引擎配置（仅 [`TtsBackend::ZipVoice`] 生效）。
///
/// 模型布局（sherpa-onnx `tts-models` release）：
/// `{model_dir}/{encoder.int8.onnx, decoder.int8.onnx, tokens.txt, espeak-ng-data/, lexicon.txt}`。
/// vocoder（`vocos_24khz.onnx`）独立下载，`vocoder=None` 时探测 `{model_dir}/vocos_24khz.onnx`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZipVoiceConfig {
    /// 模型目录（绝对或相对 CWD）。`None` = `{models_dir}/{default_model}/`（与 Kokoro 同机制）。
    #[serde(default)]
    pub model_dir: Option<String>,
    /// vocoder 路径（`vocos_24khz.onnx`）。`None` = 探测 `{model_dir}/vocos_24khz.onnx`。
    #[serde(default)]
    pub vocoder: Option<String>,
    /// 预置音色组（启动期预加载缓存）。空时仍可请求期动态上传 `reference_audio`（克隆完全体）。
    #[serde(default)]
    pub voices: Vec<ZipVoiceProfile>,
    /// flow-matching 解码步数（质量/速度权衡；默认 4，调大更稳但更慢）。
    #[serde(default = "default_zipvoice_num_steps")]
    pub num_steps: i32,
    /// feat_scale（Rust `Default`=0.0 会被 C++ Validate 拒绝，必须 >0）。
    #[serde(default = "default_zipvoice_feat_scale")]
    pub feat_scale: f32,
    /// t_shift。
    #[serde(default = "default_zipvoice_t_shift")]
    pub t_shift: f32,
    /// target_rms。
    #[serde(default = "default_zipvoice_target_rms")]
    pub target_rms: f32,
    /// guidance_scale。
    #[serde(default = "default_zipvoice_guidance_scale")]
    pub guidance_scale: f32,
}

impl Default for ZipVoiceConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            vocoder: None,
            voices: Vec::new(),
            num_steps: default_zipvoice_num_steps(),
            feat_scale: default_zipvoice_feat_scale(),
            t_shift: default_zipvoice_t_shift(),
            target_rms: default_zipvoice_target_rms(),
            guidance_scale: default_zipvoice_guidance_scale(),
        }
    }
}

/// TTS 引擎配置（sherpa-onnx；Kokoro / ZipVoice）。
///
/// CPU 走 `provider=None`；GPU 设 `provider="coreml"`（Mac）/ `"cuda"`（Linux NVIDIA，需 sherpa CUDA 预编译包）。
/// **不支持 vulkan/ROCm**（sherpa-onnx 上游 EP 仅 cpu/cuda/coreml）—— AMD/Intel GPU 只能跑 STT 的
/// whisper 引擎（`whisper.engine.device` + `--features vulkan`，见 DEPLOYMENT.md §3.3），TTS 仍 CPU。
/// Kokoro 用 `default_sid` 选音色；ZipVoice 用 reference 音频+文本克隆（见 [`ZipVoiceConfig`]）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsEngineConfig {
    /// TTS 引擎（默认 Kokoro）
    #[serde(default)]
    pub backend: TtsBackend,
    /// 引擎池大小：1=单实例串行（CPU 通常最优），>1=N 实例并发（N× 内存）
    #[serde(default = "default_tts_pool_size")]
    pub pool_size: usize,
    /// 默认模型 id（对应 `{models_dir}/{model_id}/`）
    #[serde(default = "default_tts_model")]
    pub default_model: String,
    /// 默认音色 id（Kokoro voices.bin 多 speaker 索引）
    #[serde(default)]
    pub default_sid: i32,
    /// 默认语速（1.0 = 原速）
    #[serde(default = "default_tts_speed")]
    pub default_speed: f32,
    /// 默认时长缩放（model-level；1.0 = 原速）
    #[serde(default = "default_tts_length_scale")]
    pub default_length_scale: f32,
    /// 默认语种（多语 Kokoro v1.0 必需，如 `"mixed"`/`"zh"`/`"en"`；None 时若模型要求 lang 会 C 端 std::exit）
    #[serde(default = "default_tts_lang")]
    pub default_language: Option<String>,
    /// ONNX runtime 线程数（0 = sherpa-onnx 默认）
    #[serde(default = "default_tts_num_threads")]
    pub num_threads: i32,
    /// ONNX EP provider（`None`=CPU；`"coreml"`=Mac GPU/ANE；`"cuda"`=Linux NVIDIA。**不含 vulkan**）
    #[serde(default)]
    pub provider: Option<String>,
    /// 模型根目录（`{models_dir}/{model_id}/`）
    #[serde(default = "default_tts_models_dir")]
    pub models_dir: String,
    /// 启动期预热默认引擎（避免首个用户承受 ~10-20s 加载延迟；默认 true）
    #[serde(default = "default_tts_warmup")]
    pub warmup: bool,
    /// sherpa-onnx C 端 verbose 日志
    #[serde(default)]
    pub debug: bool,
    /// ZipVoice 引擎配置（仅 [`TtsBackend::ZipVoice`] 生效）
    #[serde(default)]
    pub zipvoice: ZipVoiceConfig,
    /// tensa 引擎配置（仅 [`TtsBackend::VoxCpm`] / [`TtsBackend::IndexTts`] 生效）
    #[serde(default)]
    pub tensa: TensaTtsConfig,
}

/// TTS 流式配置（P5 WS 流式合成用；P3/P4 仅占位）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TtsStreamingConfig {
    /// WS 空闲超时（秒）
    #[serde(default = "default_tts_idle_timeout")]
    pub idle_timeout_sec: u64,
    /// 单次合成超时（秒，兜底防止 C 调用挂死）
    #[serde(default = "default_tts_synth_timeout")]
    pub synth_timeout_sec: u64,
    /// 默认输出格式（`wav` / `pcm_s16le`）
    #[serde(default = "default_tts_format")]
    pub default_format: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: "0.0.0.0".to_string(),
            port: 8077,
            max_file_size: 200 * 1024 * 1024, // 200MB
            cors_enabled: true,
        }
    }
}

impl Default for WhisperConfig {
    fn default() -> Self {
        Self {
            default_model: "base".to_string(),
            models_dir: "./models".to_string(),
            auto_download: true,
            supported_models: vec![
                "tiny".to_string(),
                "tiny.en".to_string(),
                "base".to_string(),
                "base.en".to_string(),
                "small".to_string(),
                "small.en".to_string(),
                "medium".to_string(),
                "medium.en".to_string(),
                "large-v1".to_string(),
                "large-v2".to_string(),
                "large-v3".to_string(),
            ],
            audio_processing: AudioProcessingConfig::default(),
            workers: WorkersConfig::default(),
            engine: SttEngineConfig::default(),
            streaming: StreamingConfig::default(),
        }
    }
}

/// STT 输出文字脚本策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OutputScript {
    /// 原样输出（Whisper 默认，中文常为繁体）
    Original,
    /// 繁→简转换（默认；英文/非中文透传，只作用于中文字符）
    #[default]
    Simplified,
}

/// STT 后端引擎选择
///
/// **transcribe-rs 引擎**（`Box<dyn SpeechModel>` dyn 池）：
/// - `Whisper`（默认）：whisper.cpp（GGML）；支持流式 + 批量；中文默认输出繁体
///
/// **sherpa-onnx 引擎**（独立 `Pool<OfflineRecognizer>`，镜像 TTS engine_pool）：
/// - `SenseVoice`：SenseVoice-Small（中英日韩粤，int8 228M）；**仅批量**，中文 CER 优于 Whisper、
///   原生输出简体、CPU 推理 ~90ms/5.6s 音频；Mac 可 CoreML GPU/ANE
/// - `FireRedAsr2`：FireRedASR2-AED（zh/en/20+ 方言，1.1B int8）；Mac 可 CoreML GPU
/// - `FunAsrNano`：Fun-ASR-Nano-2512（800M，audio-encoder + Qwen3-0.6B LLM decoder，31 语 + 热词）
/// - `Qwen3Asr`：Qwen3-ASR-0.6B（52 语 + 22 方言 + 热词）
///
/// 四个 sherpa-onnx 引擎均为**批量离线**。sherpa-onnx C 库本就为 TTS 无条件链接，故它们无需
/// Cargo feature 门控——默认 `cargo build -p voice-cli` 即可用（SenseVoice 早期走
/// transcribe-rs `ort` 通道需 `--features sensevoice`，已废弃迁移至此）。
///
/// **backend 只管批量**：`/transcribe`、`/api/v1/tasks/transcribe` 用 backend。
/// **流式端点** `/api/v1/stream/transcribe`（WS）由 `whisper.streaming.engine` 独立决定
/// （默认 whisper；LA2 真流式。sherpa 是离线模型无流式能力），与 backend 解耦 ——
/// 故 `backend: sensevoice` 时批量=sensevoice、流式=whisper，一个进程两不耽误。
///
/// **默认值随平台切换**（`cfg(tensa_available)`：`--features tensa` + macOS 或 `--features tensa-cuda`）：
/// GPU 构建默认 [`SttBackend::Tensa`]（Cohere Transcribe 2 via tensa），CPU 构建默认 `Whisper`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SttBackend {
    #[cfg_attr(not(tensa_available), default)]
    Whisper,
    SenseVoice,
    FireRedAsr2,
    FunAsrNano,
    Qwen3Asr,
    /// tensa GPU 后端：Cohere Transcribe 2（Metal / CUDA）。需 `cfg(tensa_available)` 构建，
    /// 否则 `Config::validate()` 报错；配置见 [`TensaSttConfig`]
    #[cfg_attr(tensa_available, default)]
    Tensa,
}

/// tensa STT（Cohere Transcribe 2）权重精度（model-level；加载时决定，不可运行时切换）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TensaPrecision {
    /// BF16（nano 推荐，~1.1–1.6 GiB）
    #[default]
    Bf16,
    /// INT8 量化
    Q8,
    /// INT4 量化
    Q4,
}

/// tensa STT 转写模式：Cohere Transcribe 2 单次编码、双轨输出。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TensaTranscriptMode {
    /// 去口水词 / 重复开头的干净文本（默认；面向下游 LLM / 摘要）
    #[default]
    Clean,
    /// 逐字转写（保留 "嗯"、"那个"、重复）
    Verbatim,
}

/// tensa STT 配置（仅 [`SttBackend::Tensa`] 生效）。见 spec/TENSA_BACKEND_PLAN.md §3.3。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TensaSttConfig {
    /// Cohere Transcribe 2 模型目录（HF snapshot 原样：config.json / tokenizer.json /
    /// model.safetensors(.index.json) / alignment_tokenizer/）。
    /// `None` = `{whisper.models_dir}/tensa/{DEFAULT_TENSA_ASR_DIR}`
    #[serde(default)]
    pub model_dir: Option<String>,
    /// 权重精度（默认 bf16）
    #[serde(default)]
    pub precision: TensaPrecision,
    /// 引擎池大小：1 = 单实例串行（GPU 通常够用，Cohere ~100× RT）；>1 = N 实例 N× 显存
    #[serde(default = "default_tensa_pool_size")]
    pub pool_size: usize,
    /// 启动即加载（false = 首请求懒加载，与 sherpa 池一致）
    #[serde(default)]
    pub preload: bool,
    /// 默认转写模式（请求 `mode=` 字段可覆盖）
    #[serde(default)]
    pub mode: TensaTranscriptMode,
}

impl Default for TensaSttConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            precision: TensaPrecision::default(),
            pool_size: default_tensa_pool_size(),
            preload: false,
            mode: TensaTranscriptMode::default(),
        }
    }
}

impl TensaSttConfig {
    /// 解析 Cohere Transcribe 2 模型目录：显式 `model_dir` 优先，否则
    /// `{models_dir}/tensa/{DEFAULT_TENSA_ASR_DIR}`（与 sherpa 引擎 `{models_dir}/{engine}/` 布局同构）。
    pub fn resolve_model_dir(&self, models_dir: &str) -> PathBuf {
        match &self.model_dir {
            Some(d) if !d.trim().is_empty() => PathBuf::from(d.trim()),
            _ => std::path::Path::new(models_dir)
                .join("tensa")
                .join(DEFAULT_TENSA_ASR_DIR),
        }
    }
}

/// tensa STT 默认模型目录名（位于 `{whisper.models_dir}/tensa/` 下）。
pub const DEFAULT_TENSA_ASR_DIR: &str = "cohere-transcribe-2.0-nano";

fn default_tensa_pool_size() -> usize {
    1
}

/// FireRedASR2 引擎配置（仅 [`SttBackend::FireRedAsr2`] 生效）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FireRedAsr2Config {
    /// 模型目录（绝对路径，或相对 CWD）。`None` = `{whisper.models_dir}/fireredasr2/
    ///   sherpa-onnx-fire-red-asr2-zh_en-int8-2026-02-26`（规范名）。
    /// 目录须含 `encoder.int8.onnx` + `decoder.int8.onnx` + `tokens.txt`。
    #[serde(default)]
    pub model_dir: Option<String>,
}

/// Fun-ASR-Nano 引擎配置（仅 [`SttBackend::FunAsrNano`] 生效）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FunAsrNanoConfig {
    /// 模型目录。`None` = `{whisper.models_dir}/funasrnano/sherpa-onnx-funasr-nano-int8-2025-12-30`。
    /// 目录须含 `encoder_adaptor.int8.onnx` + `llm.int8.onnx` + `embedding.int8.onnx` + `Qwen3-0.6B/`。
    #[serde(default)]
    pub model_dir: Option<String>,
    /// 热词（逗号分隔）。LLM-decoder 支持热词增强专有词识别。
    #[serde(default)]
    pub hotwords: Option<String>,
}

/// Qwen3-ASR 引擎配置（仅 [`SttBackend::Qwen3Asr`] 生效）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Qwen3AsrConfig {
    /// 模型目录。`None` = `{whisper.models_dir}/qwen3asr/sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25`。
    /// 目录须含 `conv_frontend.onnx` + `encoder.int8.onnx` + `decoder.int8.onnx` + `tokenizer/`。
    #[serde(default)]
    pub model_dir: Option<String>,
    /// 热词（逗号分隔）。
    #[serde(default)]
    pub hotwords: Option<String>,
    /// 生成 token 上限（默认 1024，长音频调高；sherpa Rust `Default` 是 128 偏小故覆盖）。
    #[serde(default = "default_qwen3_max_new_tokens")]
    pub max_new_tokens: i32,
}

impl Default for Qwen3AsrConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            hotwords: None,
            max_new_tokens: default_qwen3_max_new_tokens(),
        }
    }
}

fn default_qwen3_max_new_tokens() -> i32 {
    1024
}

/// sherpa-onnx ASR 引擎配置（FireRedAsr2 / FunAsrNano / Qwen3Asr 共用，镜像 TTS `provider` 语义）。
///
/// 与 transcribe-rs 的全局 `device` + `init_global_accel` **独立**：sherpa-onnx 走 per-instance
/// `provider` 字段（填入 `OfflineModelConfig.provider`），故 GPU 选择在引擎加载时按 provider 字符串生效。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SherpaAsrEngineConfig {
    /// ONNX EP provider：`None`=CPU；`"coreml"`=Mac GPU/ANE；`"cuda"`=Linux NVIDIA。
    /// Mac 上 sherpa-onnx 预编译 lib 含 CoreMLExecutionProvider（与 transcribe-rs 的 ort 不同）。
    #[serde(default)]
    pub provider: Option<String>,
    /// 引擎池大小（1=单实例串行；>1=N 实例并发，N× 内存）
    #[serde(default = "default_stt_pool_size")]
    pub pool_size: usize,
    /// ONNX runtime 线程数（0 = sherpa-onnx 默认）
    #[serde(default)]
    pub num_threads: i32,
    /// sherpa-onnx C 端 verbose 日志
    #[serde(default)]
    pub debug: bool,
    /// FireRedASR2 配置（仅 `backend: fireredasr2` 生效）
    #[serde(default)]
    pub fireredasr2: FireRedAsr2Config,
    /// Fun-ASR-Nano 配置（仅 `backend: funasrnano` 生效）
    #[serde(default)]
    pub funasrnano: FunAsrNanoConfig,
    /// Qwen3-ASR 配置（仅 `backend: qwen3asr` 生效）
    #[serde(default)]
    pub qwen3asr: Qwen3AsrConfig,
    /// 是否给 FireRedASR2 输出加标点（sherpa-onnx CT-Transformer；默认 true）。
    /// Fun-ASR-Nano / Qwen3-ASR 自带 LLM 标点，**不受此开关影响**（不会双标点）。
    #[serde(default = "default_bool_true")]
    pub punct: bool,
    /// 标点模型目录（含 `model.onnx`）。`None` = `{whisper.models_dir}/punct/
    ///   sherpa-onnx-punct-ct-transformer-zh-en-vocab272727-2024-04-12`（规范名）。
    #[serde(default)]
    pub punct_model_dir: Option<String>,
}

impl Default for SherpaAsrEngineConfig {
    fn default() -> Self {
        Self {
            provider: None,
            pool_size: default_stt_pool_size(),
            num_threads: 0,
            debug: false,
            fireredasr2: FireRedAsr2Config::default(),
            funasrnano: FunAsrNanoConfig::default(),
            qwen3asr: Qwen3AsrConfig::default(),
            punct: default_bool_true(),
            punct_model_dir: None,
        }
    }
}

/// SenseVoice 引擎配置（仅 [`SttEngineConfig::backend`] = `SenseVoice` 时生效）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SenseVoiceConfig {
    /// 模型目录（绝对路径，或相对 CWD）。`None` = `{whisper.models_dir}/sensevoice/
    ///   sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17`（规范名）。
    /// 目录须含 `model.{quantization}.onnx`（int8 档缺失时回退 `model.onnx`）+ `tokens.txt`。
    #[serde(default)]
    pub model_dir: Option<String>,
    /// 量化等级：`int8`（默认）/ `fp32` / `fp16` / `int4`。决定读取 `model.{quant}.onnx` 文件。
    /// sherpa 发布目录同时含 `model.onnx`(fp32 894M) 与 `model.int8.onnx`(int8 228M)——
    /// int8 实测同文本输出、CPU 推理快 2.6×、内存少 4×，故默认 int8。
    #[serde(default = "default_sv_quantization")]
    pub quantization: String,
    /// 语种提示：`auto` / `zh` / `en` / `ja` / `ko` / `yue`（不配 = sherpa 默认，等同 `auto`）。
    /// 影响 ITN 路径（实测 `lang=yue` 转普通话时数字不做阿拉伯化，`lang=zh` 会）。
    #[serde(default)]
    pub language: Option<String>,
    /// 逆文本归一化（口语数字/日期 → 书面，默认 true）。关掉后输出"二零二六年十一月三日"，
    /// 开启后输出"2026年11月3日"（并带标点）。
    #[serde(default = "default_bool_true")]
    pub use_itn: bool,
}

impl Default for SenseVoiceConfig {
    fn default() -> Self {
        Self {
            model_dir: None,
            quantization: default_sv_quantization(),
            language: None,
            use_itn: default_bool_true(),
        }
    }
}

fn default_sv_quantization() -> String {
    "int8".to_string()
}

/// STT 引擎配置（transcribe-rs 引擎池 + GPU 加速）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SttEngineConfig {
    /// 引擎池大小：1=单实例串行（CPU 通常最优，避免线程超订阅），>1=N 实例并发（N× 内存）
    #[serde(default = "default_stt_pool_size")]
    pub pool_size: usize,
    /// 加速设备：`auto`(默认,平台 GPU) / `cpu` / `gpu` / `metal` / `cuda` / `vulkan`
    /// （GPU 需对应编译 feature：mac `whisper-metal` 默认开；Linux `cuda`/`vulkan` 需 `--features`，
    ///   缺则 whisper.cpp 静默回退 CPU。AMD/Intel GPU 见 DEPLOYMENT.md §3.3。
    ///   此字段仅驱动 transcribe-rs whisper；sherpa-onnx ASR/TTS 用 [`TtsEngineConfig::provider`]）
    #[serde(default = "default_stt_device")]
    pub device: String,
    /// flash attention（默认 true，GPU 下加速；CPU 忽略）
    #[serde(default = "default_bool_true")]
    pub flash_attn: bool,
    /// 解码线程数（0 = whisper.cpp 默认 `min(4, num_cores)`）
    #[serde(default)]
    pub n_threads: i32,
    /// 默认目标语种（BCP-47，如 `"en"`/`"zh"`；`None` = 自动检测）
    #[serde(default)]
    pub default_language: Option<String>,
    /// 默认初始提示（领域上下文，提升专有词 / 风格准确率）
    #[serde(default)]
    pub default_initial_prompt: Option<String>,
    /// 输出文字脚本：`simplified`(默认,繁→简) / `original`(原样)。Whisper 中文默认输出繁体，
    /// `simplified` 用 OpenCC 转简（英文/非中文透传不受影响）
    #[serde(default)]
    pub output_script: OutputScript,
    /// 后端引擎：`whisper` / `sensevoice` / `fireredasr2` / `funasrnano` / `qwen3asr` / `tensa`。
    /// 中间四者走 sherpa-onnx（仅批量）；`tensa` 走 GPU（Metal/CUDA，需 `cfg(tensa_available)` 构建）。
    /// **默认随平台**：GPU 构建 `tensa`，CPU 构建 `whisper`（见 [`SttBackend::default`]）。
    #[serde(default)]
    pub backend: SttBackend,
    /// SenseVoice 配置（仅 `backend: sensevoice` 生效）
    #[serde(default)]
    pub sensevoice: SenseVoiceConfig,
    /// sherpa-onnx ASR 配置（仅 `backend: fireredasr2|funasrnano|qwen3asr` 生效）
    #[serde(default)]
    pub sherpa: SherpaAsrEngineConfig,
    /// tensa 配置（仅 `backend: tensa` 生效）
    #[serde(default)]
    pub tensa: TensaSttConfig,
}

impl Default for SttEngineConfig {
    fn default() -> Self {
        Self {
            pool_size: default_stt_pool_size(),
            device: default_stt_device(),
            flash_attn: default_bool_true(),
            n_threads: 0,
            default_language: None,
            default_initial_prompt: None,
            output_script: OutputScript::default(),
            backend: SttBackend::default(),
            sensevoice: SenseVoiceConfig::default(),
            sherpa: SherpaAsrEngineConfig::default(),
            tensa: TensaSttConfig::default(),
        }
    }
}

/// 流式引擎（与批量 [`SttBackend`] 解耦）。
///
/// **默认值随平台切换**：GPU 构建默认 [`StreamingEngine::Tensa`]（Cohere Transcribe 2，
/// ~40–100× RT，"全量 buffer 周期重解码 + Local Agreement 2" 模拟流式），CPU 构建默认 `Whisper`
/// （LA2 真流式）。sherpa/sensevoice 是离线模型（OfflineRecognizer），无流式能力。
/// 加新流式引擎：此处加变体 + impl `Decoder` + `build_streaming_decoder` 加分支。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StreamingEngine {
    #[cfg_attr(not(tensa_available), default)]
    Whisper,
    /// tensa：Cohere Transcribe 2 离线模型 + 周期重解码（需 `cfg(tensa_available)` 构建）
    #[cfg_attr(tensa_available, default)]
    Tensa,
}

/// STT 流式配置（LA2 真流式）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamingConfig {
    /// 解码触发间隔（秒）：audio buffer 每新增此时长触发一次 A/B 双解码
    #[serde(default = "default_decode_interval")]
    pub decode_interval_sec: f32,
    /// 尾部裁剪（秒）：B 解码 = 去掉 buffer 尾部此时长，与 A 取最长公共前缀
    #[serde(default = "default_tail_trim")]
    pub tail_trim_sec: f32,
    /// 前缀连续不回退多少次才 commit（标准 LocalAgreement 2 = 2）
    #[serde(default = "default_min_agree")]
    pub min_agree_count: u32,
    /// WS 空闲超时（秒）：无新数据多久后关闭会话
    #[serde(default = "default_idle_timeout")]
    pub idle_timeout_sec: u64,
    /// 单次解码超时（秒）：兜底防止同步 C 调用挂死
    #[serde(default = "default_decode_timeout")]
    pub decode_timeout_sec: u64,
    /// 比较粒度：`auto`(按 language 推断：CJK→char，其余→word) / `char` / `word`
    #[serde(default = "default_granularity")]
    pub compare_granularity: String,
    /// 音频缓冲上限（秒）：超时强制 utterance 切分（flush committed + reset LA + 清 buffer），
    /// 避免长会话 buffer 单调增长导致 O(n²) 全量重解码。0 = 禁用。
    #[serde(default = "default_buffer_max_sec")]
    pub buffer_max_sec: f32,
    /// 流式引擎（与批量 backend 解耦；默认 whisper——唯一支持 LA2 真流式的引擎）。
    /// sherpa/sensevoice 离线模型无流式能力。加新流式引擎见 `build_streaming_decoder`。
    #[serde(default)]
    pub engine: StreamingEngine,
    /// 流式用的模型 id（whisper ggml 模型名，如 `large-v3`/`base`；**tensa 流式忽略此字段**，
    /// 模型目录由 `whisper.engine.tensa.model_dir` 决定）。
    /// `None` = 回退 `whisper.default_model`（与批量 whisper 默认解耦：可单独指定流式模型）。
    #[serde(default)]
    pub model: Option<String>,
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            decode_interval_sec: default_decode_interval(),
            tail_trim_sec: default_tail_trim(),
            min_agree_count: default_min_agree(),
            idle_timeout_sec: default_idle_timeout(),
            decode_timeout_sec: default_decode_timeout(),
            compare_granularity: default_granularity(),
            buffer_max_sec: default_buffer_max_sec(),
            engine: StreamingEngine::default(),
            model: None,
        }
    }
}

fn default_stt_pool_size() -> usize {
    1
}
fn default_stt_device() -> String {
    "auto".to_string()
}
fn default_bool_true() -> bool {
    true
}
fn default_decode_interval() -> f32 {
    0.5
}
fn default_tail_trim() -> f32 {
    0.3
}
fn default_min_agree() -> u32 {
    2
}
fn default_idle_timeout() -> u64 {
    30
}
fn default_decode_timeout() -> u64 {
    30
}
fn default_granularity() -> String {
    "auto".to_string()
}

fn default_buffer_max_sec() -> f32 {
    30.0
}

impl Default for AudioProcessingConfig {
    fn default() -> Self {
        Self {
            supported_formats: vec![
                "mp3".to_string(),
                "wav".to_string(),
                "flac".to_string(),
                "m4a".to_string(),
                "ogg".to_string(),
            ],
            auto_convert: true,
            conversion_timeout: 60,
            temp_file_cleanup: true,
            temp_file_retention: 300,
        }
    }
}

impl Default for WorkersConfig {
    fn default() -> Self {
        Self {
            transcription_workers: 3,
            channel_buffer_size: 100,
            worker_timeout: 3600,
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
            log_dir: "./logs".to_string(),
            max_file_size: "10MB".to_string(),
            max_files: 20,
        }
    }
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            pid_file: "./voice-cli.pid".to_string(),
            log_file: "./logs/daemon.log".to_string(),
            work_dir: "./".to_string(),
        }
    }
}

impl Default for TaskManagementConfig {
    fn default() -> Self {
        Self {
            max_concurrent_tasks: 4,
            sqlite_db_path: "./data/tasks.db".to_string(),
            retry_attempts: 2,
            task_timeout_seconds: 3600,
            task_retention_minutes: 1440, // 24 hours in minutes
        }
    }
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_text_length: default_tts_max_text_length(),
            supported_formats: default_tts_supported_formats(),
            engine: TtsEngineConfig::default(),
            streaming: TtsStreamingConfig::default(),
            tasks_db_path: default_tts_tasks_db_path(),
        }
    }
}

impl Default for TtsEngineConfig {
    fn default() -> Self {
        Self {
            backend: TtsBackend::default(),
            pool_size: default_tts_pool_size(),
            default_model: default_tts_model(),
            default_sid: 0,
            default_speed: default_tts_speed(),
            default_length_scale: default_tts_length_scale(),
            default_language: default_tts_lang(),
            num_threads: default_tts_num_threads(),
            provider: None,
            models_dir: default_tts_models_dir(),
            warmup: default_tts_warmup(),
            debug: false,
            zipvoice: ZipVoiceConfig::default(),
            tensa: TensaTtsConfig::default(),
        }
    }
}

impl Default for TtsStreamingConfig {
    fn default() -> Self {
        Self {
            idle_timeout_sec: default_tts_idle_timeout(),
            synth_timeout_sec: default_tts_synth_timeout(),
            default_format: default_tts_format(),
        }
    }
}

fn default_tts_max_text_length() -> usize {
    5000
}
fn default_tts_supported_formats() -> Vec<String> {
    vec!["wav".to_string(), "pcm".to_string()]
}
fn default_tts_pool_size() -> usize {
    1
}
fn default_tts_model() -> String {
    "kokoro-multi-lang-v1_1".to_string()
}
fn default_tts_speed() -> f32 {
    1.0
}
fn default_tts_length_scale() -> f32 {
    1.0
}
fn default_tts_num_threads() -> i32 {
    4
}
fn default_tts_warmup() -> bool {
    true
}
fn default_tts_lang() -> Option<String> {
    // None：对齐官方 run-kokoro-zh-en.sh（不传 --kokoro-lang；lexicon 提供后 lang 非必需）。
    // 多语 Kokoro v1.0 由 lexicon + 文本自动判定语种。
    None
}
fn default_tts_models_dir() -> String {
    "./models/tts".to_string()
}
fn default_tts_idle_timeout() -> u64 {
    30
}
fn default_tts_synth_timeout() -> u64 {
    120
}
fn default_tts_format() -> String {
    "wav".to_string()
}
fn default_tts_tasks_db_path() -> String {
    "./data/tts_tasks.db".to_string()
}
fn default_zipvoice_num_steps() -> i32 {
    4
}
fn default_zipvoice_feat_scale() -> f32 {
    0.1
}
fn default_zipvoice_t_shift() -> f32 {
    0.5
}
fn default_zipvoice_target_rms() -> f32 {
    0.1
}
fn default_zipvoice_guidance_scale() -> f32 {
    1.0
}

/// 环境变量提供者抽象（依赖注入，避免直接读写全局 std::env）。
/// 生产用 [`StdEnv`]；测试用 [`MapEnv`] 注入，无全局副作用、可并行。
pub trait EnvProvider {
    fn get(&self, key: &str) -> Option<String>;
}

/// 生产实现：直接读 `std::env::var`
pub struct StdEnv;
impl EnvProvider for StdEnv {
    fn get(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

/// 测试实现：基于 HashMap，零全局态
#[cfg(test)]
#[derive(Default)]
pub struct MapEnv(pub std::collections::HashMap<String, String>);
#[cfg(test)]
impl EnvProvider for MapEnv {
    fn get(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

impl Config {
    pub fn load(config_path: &PathBuf) -> crate::Result<Self> {
        let config_content = std::fs::read_to_string(config_path).map_err(|e| {
            crate::VoiceCliError::Config(format!(
                "Failed to read configuration file {:?}: {}",
                config_path, e
            ))
        })?;

        serde_yaml::from_str(&config_content).map_err(|e| {
            crate::VoiceCliError::Config(format!(
                "Failed to parse configuration file {:?}: {}",
                config_path, e
            ))
        })
    }

    /// Apply environment variable overrides to the configuration
    pub fn apply_env_overrides(&mut self, env: &dyn EnvProvider) -> crate::Result<()> {
        // Server configuration overrides
        if let Some(host) = env.get("VOICE_CLI_HOST") {
            if host.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_HOST environment variable cannot be empty".to_string(),
                ));
            }
            self.server.host = host.clone();
            tracing::info!("Applied environment override: VOICE_CLI_HOST = {}", host);
        }

        if let Some(port_str) = env.get("VOICE_CLI_PORT") {
            let port = port_str.parse::<u16>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_PORT value '{}': must be a valid port number (1-65535)",
                    port_str
                ))
            })?;
            self.server.port = port;
            tracing::info!("Applied environment override: VOICE_CLI_PORT = {}", port);
        }

        // Max file size override
        if let Some(size_str) = env.get("VOICE_CLI_MAX_FILE_SIZE") {
            let size = size_str.parse::<usize>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_MAX_FILE_SIZE value '{}': must be a valid number in bytes",
                    size_str
                ))
            })?;
            if size == 0 {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_MAX_FILE_SIZE must be greater than 0".to_string(),
                ));
            }
            self.server.max_file_size = size;
            tracing::info!(
                "Applied environment override: VOICE_CLI_MAX_FILE_SIZE = {}",
                size
            );
        }

        // CORS enabled override
        if let Some(cors_str) = env.get("VOICE_CLI_CORS_ENABLED") {
            let cors_enabled = cors_str.parse::<bool>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_CORS_ENABLED value '{}': must be 'true' or 'false'",
                    cors_str
                ))
            })?;
            self.server.cors_enabled = cors_enabled;
            tracing::info!(
                "Applied environment override: VOICE_CLI_CORS_ENABLED = {}",
                cors_enabled
            );
        }

        // Logging configuration overrides
        if let Some(level) = env.get("VOICE_CLI_LOG_LEVEL") {
            let level = level.to_lowercase();
            let valid_levels = ["trace", "debug", "info", "warn", "error"];
            if !valid_levels.contains(&level.as_str()) {
                return Err(crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_LOG_LEVEL value '{}': must be one of {:?}",
                    level, valid_levels
                )));
            }
            self.logging.level = level.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_LOG_LEVEL = {}",
                level
            );
        }

        if let Some(log_dir) = env.get("VOICE_CLI_LOG_DIR") {
            if log_dir.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_LOG_DIR environment variable cannot be empty".to_string(),
                ));
            }
            self.logging.log_dir = log_dir.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_LOG_DIR = {}",
                log_dir
            );
        }

        if let Some(max_files_str) = env.get("VOICE_CLI_LOG_MAX_FILES") {
            let max_files = max_files_str.parse::<u32>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_LOG_MAX_FILES value '{}': must be a valid number",
                    max_files_str
                ))
            })?;
            if max_files == 0 {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_LOG_MAX_FILES must be greater than 0".to_string(),
                ));
            }
            self.logging.max_files = max_files;
            tracing::info!(
                "Applied environment override: VOICE_CLI_LOG_MAX_FILES = {}",
                max_files
            );
        }

        // Whisper configuration overrides
        if let Some(model) = env.get("VOICE_CLI_DEFAULT_MODEL") {
            if model.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_DEFAULT_MODEL environment variable cannot be empty".to_string(),
                ));
            }
            self.whisper.default_model = model.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_DEFAULT_MODEL = {}",
                model
            );
        }

        if let Some(models_dir) = env.get("VOICE_CLI_MODELS_DIR") {
            if models_dir.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_MODELS_DIR environment variable cannot be empty".to_string(),
                ));
            }
            self.whisper.models_dir = models_dir.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_MODELS_DIR = {}",
                models_dir
            );
        }

        if let Some(auto_download_str) = env.get("VOICE_CLI_AUTO_DOWNLOAD") {
            let auto_download = auto_download_str.parse::<bool>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_AUTO_DOWNLOAD value '{}': must be 'true' or 'false'",
                    auto_download_str
                ))
            })?;
            self.whisper.auto_download = auto_download;
            tracing::info!(
                "Applied environment override: VOICE_CLI_AUTO_DOWNLOAD = {}",
                auto_download
            );
        }

        if let Some(workers_str) = env.get("VOICE_CLI_TRANSCRIPTION_WORKERS") {
            let workers = workers_str.parse::<usize>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_TRANSCRIPTION_WORKERS value '{}': must be a valid number",
                    workers_str
                ))
            })?;
            if workers == 0 {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_TRANSCRIPTION_WORKERS must be greater than 0".to_string(),
                ));
            }
            self.whisper.workers.transcription_workers = workers;
            tracing::info!(
                "Applied environment override: VOICE_CLI_TRANSCRIPTION_WORKERS = {}",
                workers
            );
        }

        // Daemon configuration overrides
        if let Some(work_dir) = env.get("VOICE_CLI_WORK_DIR") {
            if work_dir.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_WORK_DIR environment variable cannot be empty".to_string(),
                ));
            }
            self.daemon.work_dir = work_dir.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_WORK_DIR = {}",
                work_dir
            );
        }

        if let Some(pid_file) = env.get("VOICE_CLI_PID_FILE") {
            if pid_file.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_PID_FILE environment variable cannot be empty".to_string(),
                ));
            }
            self.daemon.pid_file = pid_file.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_PID_FILE = {}",
                pid_file
            );
        }

        if let Some(max_tasks_str) = env.get("VOICE_CLI_MAX_CONCURRENT_TASKS") {
            let max_tasks = max_tasks_str.parse::<usize>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_MAX_CONCURRENT_TASKS value '{}': must be a valid number",
                    max_tasks_str
                ))
            })?;
            if max_tasks == 0 {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_MAX_CONCURRENT_TASKS must be greater than 0".to_string(),
                ));
            }
            self.task_management.max_concurrent_tasks = max_tasks;
            tracing::info!(
                "Applied environment override: VOICE_CLI_MAX_CONCURRENT_TASKS = {}",
                max_tasks
            );
        }

        if let Some(db_path) = env.get("VOICE_CLI_SQLITE_DB_PATH") {
            if db_path.trim().is_empty() {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_SQLITE_DB_PATH environment variable cannot be empty".to_string(),
                ));
            }
            self.task_management.sqlite_db_path = db_path.clone();
            tracing::info!(
                "Applied environment override: VOICE_CLI_SQLITE_DB_PATH = {}",
                db_path
            );
        }

        if let Some(retention_minutes_str) = env.get("VOICE_CLI_TASK_RETENTION_MINUTES") {
            let retention_minutes = retention_minutes_str.parse::<u32>().map_err(|_| {
                crate::VoiceCliError::Config(format!(
                    "Invalid VOICE_CLI_TASK_RETENTION_MINUTES value '{}': must be a valid number",
                    retention_minutes_str
                ))
            })?;
            if retention_minutes == 0 {
                return Err(crate::VoiceCliError::Config(
                    "VOICE_CLI_TASK_RETENTION_MINUTES must be greater than 0".to_string(),
                ));
            }
            self.task_management.task_retention_minutes = retention_minutes;
            tracing::info!(
                "Applied environment override: VOICE_CLI_TASK_RETENTION_MINUTES = {}",
                retention_minutes
            );
        }

        Ok(())
    }

    pub fn save(&self, config_path: &PathBuf) -> crate::Result<()> {
        if let Some(parent) = config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let config_yaml = serde_yaml::to_string(self)?;
        std::fs::write(config_path, config_yaml)?;
        Ok(())
    }

    pub fn models_dir_path(&self) -> PathBuf {
        PathBuf::from(&self.whisper.models_dir)
    }

    pub fn log_dir_path(&self) -> PathBuf {
        PathBuf::from(&self.logging.log_dir)
    }

    pub fn validate(&self) -> crate::Result<()> {
        // Validate server configuration
        if self.server.host.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "Server host cannot be empty".to_string(),
            ));
        }

        if self.server.port == 0 {
            return Err(crate::VoiceCliError::Config(
                "Server port must be between 1 and 65535".to_string(),
            ));
        }

        if self.server.max_file_size == 0 {
            return Err(crate::VoiceCliError::Config(
                "Max file size must be greater than 0".to_string(),
            ));
        }

        // Validate TTS（ZipVoice 超参 Fail Fast：feat_scale/target_rms/guidance_scale 必须 >0，
        // t_shift >=0，num_steps >0；否则 sherpa C++ Validate 拒绝且错误不可读）
        if self.tts.enabled && matches!(self.tts.engine.backend, TtsBackend::ZipVoice) {
            let zv = &self.tts.engine.zipvoice;
            if zv.feat_scale <= 0.0
                || zv.target_rms <= 0.0
                || zv.guidance_scale <= 0.0
                || zv.t_shift < 0.0
            {
                return Err(crate::VoiceCliError::Config(format!(
                    "tts.engine.zipvoice 超参非法：feat_scale/target_rms/guidance_scale 必须 >0，\
                     t_shift>=0；收到 feat_scale={}, t_shift={}, target_rms={}, guidance_scale={}",
                    zv.feat_scale, zv.t_shift, zv.target_rms, zv.guidance_scale
                )));
            }
            if zv.num_steps <= 0 {
                return Err(crate::VoiceCliError::Config(format!(
                    "tts.engine.zipvoice.num_steps 必须 > 0，收到 {}",
                    zv.num_steps
                )));
            }
        }

        // Validate tensa TTS（Fail Fast：backend 为 tensa 引擎必须 running 在启用 tensa 的构建上。
        // 模型目录存在性不在此校验——加载期自动回退 / 请求期引擎池报错，同 STT tensa）
        if self.tts.enabled && self.tts.engine.backend.is_tensa() {
            if !crate::tensa::is_available() {
                return Err(crate::VoiceCliError::Config(
                    "tts.engine.backend 为 tensa 引擎（voxcpm/indextts），但当前构建未启用 tensa GPU 后端：\
                     macOS 请用 `--features tensa`，Linux/NVIDIA 请用 `--features tensa-cuda` 重新编译，\
                     或将 backend 改为 kokoro/zipvoice（见 spec/TENSA_BACKEND_PLAN.md）"
                        .to_string(),
                ));
            }
            let t = &self.tts.engine.tensa;
            if t.pool_size == 0 {
                return Err(crate::VoiceCliError::Config(
                    "tts.engine.tensa.pool_size must be >= 1".to_string(),
                ));
            }
            match self.tts.engine.backend {
                TtsBackend::VoxCpm => {
                    if t.voxcpm.inference_timesteps == 0 {
                        return Err(crate::VoiceCliError::Config(
                            "tts.engine.tensa.voxcpm.inference_timesteps 必须 >= 1".to_string(),
                        ));
                    }
                    if !t.voxcpm.cfg_value.is_finite() || t.voxcpm.cfg_value <= 0.0 {
                        return Err(crate::VoiceCliError::Config(format!(
                            "tts.engine.tensa.voxcpm.cfg_value 必须 > 0，收到 {}",
                            t.voxcpm.cfg_value
                        )));
                    }
                }
                TtsBackend::IndexTts => {
                    if !matches!(t.indextts.sample_rate, 22050 | 48000) {
                        return Err(crate::VoiceCliError::Config(format!(
                            "tts.engine.tensa.indextts.sample_rate 只支持 22050 / 48000，收到 {}",
                            t.indextts.sample_rate
                        )));
                    }
                }
                TtsBackend::Kokoro | TtsBackend::ZipVoice => {}
            }
        }

        // Validate whisper configuration
        if self.whisper.default_model.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "Default model cannot be empty".to_string(),
            ));
        }

        if !self
            .whisper
            .supported_models
            .contains(&self.whisper.default_model)
        {
            return Err(crate::VoiceCliError::Config(format!(
                "Default model '{}' is not in supported models list",
                self.whisper.default_model
            )));
        }

        if self.whisper.models_dir.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "Models directory cannot be empty".to_string(),
            ));
        }

        if self.whisper.workers.transcription_workers == 0 {
            return Err(crate::VoiceCliError::Config(
                "Transcription workers must be greater than 0".to_string(),
            ));
        }

        // Validate streaming configuration（Fail Fast：decode_interval=0 会永不解码）
        let s = &self.whisper.streaming;
        if s.decode_interval_sec <= 0.0 {
            return Err(crate::VoiceCliError::Config(
                "streaming.decode_interval_sec must be > 0".to_string(),
            ));
        }
        if s.tail_trim_sec < 0.0 {
            return Err(crate::VoiceCliError::Config(
                "streaming.tail_trim_sec must be >= 0".to_string(),
            ));
        }
        if s.min_agree_count == 0 {
            return Err(crate::VoiceCliError::Config(
                "streaming.min_agree_count must be >= 1".to_string(),
            ));
        }
        if s.buffer_max_sec < 0.0 {
            return Err(crate::VoiceCliError::Config(
                "streaming.buffer_max_sec must be >= 0".to_string(),
            ));
        }
        if matches!(s.engine, StreamingEngine::Tensa) && !crate::tensa::is_available() {
            return Err(crate::VoiceCliError::Config(
                "whisper.streaming.engine=tensa，但当前构建未启用 tensa GPU 后端：macOS 请用 \
                 `--features tensa`，Linux/NVIDIA 请用 `--features tensa-cuda` 重新编译，\
                 或将 streaming.engine 改为 whisper（见 spec/TENSA_BACKEND_PLAN.md）"
                    .to_string(),
            ));
        }

        // Validate tensa STT（Fail Fast：backend=tensa 必须 running 在启用 tensa 的构建上）。
        // 模型目录存在性**不在此校验**（`Config::default()` 在 GPU 构建下默认即 tensa，
        // 测试 / `server init` 模板不应因模型未下载而失败）：加载期由
        // `config_rs_integration::tensa_auto_fallback` 处理，请求期由引擎池初始化报明确错误。
        if matches!(self.whisper.engine.backend, SttBackend::Tensa) {
            if !crate::tensa::is_available() {
                return Err(crate::VoiceCliError::Config(
                    "whisper.engine.backend=tensa，但当前构建未启用 tensa GPU 后端：macOS 请用 \
                     `--features tensa`，Linux/NVIDIA 请用 `--features tensa-cuda` 重新编译，\
                     或将 backend 改为 whisper/sensevoice 等 CPU 引擎（见 spec/TENSA_BACKEND_PLAN.md）"
                        .to_string(),
                ));
            }
            let t = &self.whisper.engine.tensa;
            if t.pool_size == 0 {
                return Err(crate::VoiceCliError::Config(
                    "whisper.engine.tensa.pool_size must be >= 1".to_string(),
                ));
            }
            if t.model_dir.as_deref().is_some_and(|d| d.trim().is_empty()) {
                return Err(crate::VoiceCliError::Config(
                    "whisper.engine.tensa.model_dir 不能为空白字符串（留空或不写 = 默认目录）"
                        .to_string(),
                ));
            }
        }

        // Validate logging configuration
        if self.logging.log_dir.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "Log directory cannot be empty".to_string(),
            ));
        }

        if self.logging.max_files == 0 {
            return Err(crate::VoiceCliError::Config(
                "Max log files must be greater than 0".to_string(),
            ));
        }

        let valid_log_levels = ["trace", "debug", "info", "warn", "error"];
        if !valid_log_levels.contains(&self.logging.level.to_lowercase().as_str()) {
            return Err(crate::VoiceCliError::Config(format!(
                "Invalid log level '{}'. Valid levels: {:?}",
                self.logging.level, valid_log_levels
            )));
        }

        // Validate daemon configuration
        if self.daemon.work_dir.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "Work directory cannot be empty".to_string(),
            ));
        }

        if self.daemon.pid_file.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "PID file path cannot be empty".to_string(),
            ));
        }

        // Validate task management configuration
        if self.task_management.max_concurrent_tasks == 0 {
            return Err(crate::VoiceCliError::Config(
                "Max concurrent tasks must be greater than 0".to_string(),
            ));
        }

        if self.task_management.sqlite_db_path.is_empty() {
            return Err(crate::VoiceCliError::Config(
                "SQLite database path cannot be empty".to_string(),
            ));
        }

        Ok(())
    }
}
