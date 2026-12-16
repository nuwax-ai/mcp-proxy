//! tensa 模型下载：HF snapshot → `{whisper.models_dir}/tensa/<dir>`（TTS 模型用 `{tts.engine.models_dir}/tensa/`）。
//!
//! 为什么不用引擎 crate 自带的 `from_pretrained` / `tensa pull`：
//! - 实测 `tensa pull cohere-asr --hf-endpoint hf-mirror` **漏拉小文件**（mirror 对小文件 308 到被阻断的
//!   huggingface.co），导致引擎缺 `alignment_tokenizer/tokenizer.json` 无法加载。本下载器按**完整文件树**
//!   拉取并校验**必备清单**，缺一即报错而不是静默成功。
//! - 与 voice-cli 的 `models_dir` 布局对齐（`{models_dir}/tensa/<name>`），不依赖 `~/.cache/huggingface`。
//!
//! 网络：`HF_ENDPOINT`（默认 huggingface.co；国内 `https://hf-mirror.com`）；代理走 reqwest 默认的
//! `HTTPS_PROXY` / `https_proxy` 环境变量（mirror 对小文件直连 HF 时必须配代理）。
//! 支持 HTTP Range 续传（`.part` 文件）。

use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::info;

use crate::VoiceCliError;
use crate::models::Config;

/// 一个 tensa 模型的下载清单（静态描述）。
#[derive(Debug, Clone, Copy)]
pub struct TensaModelManifest {
    /// `voice-cli model download <id>` 使用的 id
    pub id: &'static str,
    /// Hugging Face 仓库
    pub repo: &'static str,
    /// 本地目录名（位于 `{models_dir}/tensa/` 下，与 config 默认 `model_dir` 一致）
    pub dir: &'static str,
    /// 用途（STT / TTS）
    pub kind: &'static str,
    /// 加载**必备**文件（任一缺失即判定下载不完整）
    pub required: &'static [&'static str],
    /// 体积提示（展示用）
    pub size_hint: &'static str,
}

/// Cohere Transcribe 2 nano（STT）
pub const TENSA_COHERE: TensaModelManifest = TensaModelManifest {
    id: "tensa-cohere",
    repo: "CohereLabs/cohere-transcribe-2.0-nano",
    dir: crate::models::config::DEFAULT_TENSA_ASR_DIR,
    kind: "STT",
    required: &[
        "config.json",
        "tokenizer.json",
        "processor_config.json",
        "alignment_tokenizer/tokenizer.json",
        "model.safetensors",
    ],
    size_hint: "~0.9 GB",
};

/// VoxCPM2 8bit（TTS，默认）
pub const TENSA_VOXCPM: TensaModelManifest = TensaModelManifest {
    id: "tensa-voxcpm",
    repo: "mlx-community/VoxCPM2-8bit",
    dir: crate::models::config::DEFAULT_TENSA_VOXCPM_DIR,
    kind: "TTS",
    required: &["config.json", "tokenizer.json", "model.safetensors"],
    size_hint: "~3.2 GB",
};

/// IndexTTS-2.5（TTS）
pub const TENSA_INDEXTTS: TensaModelManifest = TensaModelManifest {
    id: "tensa-indextts",
    repo: "yunfengwang/IndexTTS-2.5-mlx",
    dir: crate::models::config::DEFAULT_TENSA_INDEXTTS_DIR,
    kind: "TTS",
    required: &[
        "gpt_int8.safetensors",
        "cfm_estimator.safetensors",
        "spk_proj.npz",
        "raw/semantic_codec.safetensors",
        "raw/bigvgan.safetensors",
    ],
    size_hint: "~4.6 GB",
};

/// IndexTTS 48 kHz hi-fi 输出的 enhancer（tensa 0.1.0 钉死：独立仓库 + 固定 revision + BLAKE3）。
///
/// 引擎 `resolve_hifi_weights()` 只认 HF hub cache 的固定 layout（不看 voice-cli 的 models_dir），
/// 因此这里按同样的 root 优先级下载：`HF_HUB_CACHE` > `HF_HOME/hub` > `~/.cache/huggingface/hub`。
/// 仅 `sample_rate: 48000` 才需要；22.05 kHz 默认路径不依赖它。
pub const INDEXTTS_HIFI_REPO: &str = "AEmotionStudio/lavasr-models";
pub const INDEXTTS_HIFI_REVISION: &str = "291b7810dcd42e111b114fcc6cf07d0d021b9bea";
pub const INDEXTTS_HIFI_FILE: &str = "enhancer_v2/model.safetensors";
/// 与 index-tts-rs-core `HIFI_WEIGHTS_BLAKE3` 相同（下载后提前校验，坏文件不再等到引擎加载时才发现）。
pub const INDEXTTS_HIFI_BLAKE3: &str =
    "e104610625b3a16b05f88dad36a26b7c47e7554c15011da64331988bba1007e2";

/// 与 index-tts-rs-core `candidate_hf_hub_roots()` 完全相同的优先级与顺序
/// （`HF_HUB_CACHE` → `HF_HOME/hub` → `~/.cache/huggingface/hub`）；`resolve_hifi_weights()` 会
/// 依次查找第一个存在的 snapshot 文件，所以我们判断“已就绪”也必须查全部 roots，而下载落到第一个 root。
fn hifi_roots_from(
    hub_cache: Option<&str>,
    hf_home: Option<&str>,
    home: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(v) = hub_cache.filter(|v| !v.trim().is_empty()) {
        roots.push(PathBuf::from(v));
    }
    if let Some(v) = hf_home.filter(|v| !v.trim().is_empty()) {
        roots.push(PathBuf::from(v).join("hub"));
    }
    if let Some(h) = home.filter(|h| !h.trim().is_empty()) {
        roots.push(
            PathBuf::from(h)
                .join(".cache")
                .join("huggingface")
                .join("hub"),
        );
    }
    roots
}

fn hifi_hub_roots() -> Vec<PathBuf> {
    let hub_cache = std::env::var("HF_HUB_CACHE").ok();
    let hf_home = std::env::var("HF_HOME").ok();
    let home = std::env::var("HOME").ok();
    hifi_roots_from(hub_cache.as_deref(), hf_home.as_deref(), home.as_deref())
}

/// enhancer 文件的内容是否匹配引擎钉死的 BLAKE3（与 `resolve_hifi_weights()` 同一常量）。
fn hifi_digest_ok(path: &Path) -> bool {
    std::fs::read(path)
        .ok()
        .is_some_and(|bytes| blake3::hash(&bytes).to_hex().as_str() == INDEXTTS_HIFI_BLAKE3)
}

/// enhancer 在给定 hub root 下的固定 snapshot 路径（与引擎的 `resolve_hifi_weights` layout 一致）。
fn hifi_path_in_root(root: &Path) -> PathBuf {
    root.join(format!("models--{}", INDEXTTS_HIFI_REPO.replace('/', "--")))
        .join("snapshots")
        .join(INDEXTTS_HIFI_REVISION)
        .join(INDEXTTS_HIFI_FILE)
}

/// 当前环境下 48 kHz enhancer 是否已就绪（供 `model list` / 下载 early-exit 判定）。
/// 与引擎一致：任意候选 root 的固定 snapshot 路径有该文件即可。
#[must_use]
pub fn is_indextts_hifi_present() -> bool {
    hifi_hub_roots()
        .into_iter()
        .map(|root| hifi_path_in_root(&root))
        .any(|p| p.is_file() && p.metadata().is_ok_and(|md| md.len() > 0) && hifi_digest_ok(&p))
}

/// `model remove tensa-indextts` 时清理 enhancer（跨所有候选 root，返回删除的字节数）。
pub fn remove_indextts_hifi() -> Result<u64, VoiceCliError> {
    let mut removed = 0_u64;
    for root in hifi_hub_roots() {
        let path = hifi_path_in_root(&root);
        if !path.is_file() {
            continue;
        }
        let size = path.metadata().map(|md| md.len()).unwrap_or(0);
        std::fs::remove_file(&path)
            .map_err(|e| VoiceCliError::Model(format!("remove {}: {e}", path.display())))?;
        removed += size;
        // 仅清理空目录（snapshot 目录可能还有 config.yaml 等，失败忽略）
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
            if let Some(snapshot) = dir.parent() {
                let _ = std::fs::remove_dir(snapshot);
            }
        }
    }
    Ok(removed)
}

/// 下载 IndexTTS 48 kHz enhancer 到引擎能读到的 HF cache 位置（支持 `.part` 续传）。
async fn ensure_indextts_hifi(
    client: &reqwest::Client,
    endpoint: &str,
    report: &mut DownloadReport,
) -> Result<(), VoiceCliError> {
    let root = hifi_hub_roots().into_iter().next().ok_or_else(|| {
        VoiceCliError::Model(
            "IndexTTS 48 kHz enhancer 需要 HF hub cache 路径：请设置 HF_HUB_CACHE 或 HF_HOME（或确保 HOME 存在，默认用 ~/.cache/huggingface/hub）"
                .to_owned(),
        )
    })?;
    let dest = hifi_path_in_root(&root);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| VoiceCliError::Model(format!("create {}: {e}", parent.display())))?;
    }
    let tree_url = format!(
        "{}/api/models/{}/tree/{}?recursive=true",
        endpoint, INDEXTTS_HIFI_REPO, INDEXTTS_HIFI_REVISION
    );
    let entries: Vec<TreeEntry> = client
        .get(&tree_url)
        .send()
        .await
        .map_err(|e| {
            VoiceCliError::Model(format!(
                "list enhancer files failed: GET {tree_url}: {e}（HF 不可达？可设 HF_ENDPOINT/https_proxy）"
            ))
        })?
        .error_for_status()
        .map_err(|e| VoiceCliError::Model(format!("list enhancer files failed: GET {tree_url}: {e}")))?
        .json()
        .await
        .map_err(|e| VoiceCliError::Model(format!("parse enhancer tree from {tree_url}: {e}")))?;
    let entry = entries
        .iter()
        .find(|e| e.path == INDEXTTS_HIFI_FILE)
        .ok_or_else(|| {
            VoiceCliError::Model(format!(
                "{}@{} 的文件树里没有 {}（上游改版？）",
                INDEXTTS_HIFI_REPO, INDEXTTS_HIFI_REVISION, INDEXTTS_HIFI_FILE
            ))
        })?;
    let expected = entry.size;
    if dest.is_file()
        && expected.is_some_and(|n| dest.metadata().is_ok_and(|md| md.len() == n))
        && hifi_digest_ok(&dest)
    {
        report.skipped_files += 1;
        info!("IndexTTS 48 kHz enhancer already at {}", dest.display());
        return Ok(());
    }
    // 已有文件但 digest 不对（或大小不对）→ 先删掉再下载：download_file 的
    // “存在且大小匹配就跳过”逻辑会把坏文件当有效文件。
    if dest.is_file() && expected.is_some_and(|n| dest.metadata().is_ok_and(|md| md.len() == n)) {
        std::fs::remove_file(&dest)
            .map_err(|e| VoiceCliError::Model(format!("remove stale {}: {e}", dest.display())))?;
    }
    let url = format!(
        "{}/{}/resolve/{}/{}",
        endpoint, INDEXTTS_HIFI_REPO, INDEXTTS_HIFI_REVISION, INDEXTTS_HIFI_FILE
    );
    let bytes = download_file(client, &url, &dest, expected).await?;
    if !hifi_digest_ok(&dest) {
        return Err(VoiceCliError::Model(format!(
            "IndexTTS 48 kHz enhancer BLAKE3 mismatch at {}（可删除该文件后重跑 model download tensa-indextts）",
            dest.display()
        )));
    }
    report.downloaded_files += 1;
    report.downloaded_bytes += bytes;
    info!("IndexTTS 48 kHz enhancer ready at {}", dest.display());
    Ok(())
}

/// 全部可下载的 tensa 模型
pub const TENSA_MODELS: &[TensaModelManifest] = &[TENSA_COHERE, TENSA_VOXCPM, TENSA_INDEXTTS];

/// 按 id 查清单（`tensa-cohere` / `tensa-voxcpm` / `tensa-indextts`）
#[must_use]
pub fn find_manifest(id: &str) -> Option<&'static TensaModelManifest> {
    TENSA_MODELS.iter().find(|m| m.id == id)
}

/// 模型根目录：与引擎的 `resolve_model_dir` 一致 —— 显式 `model_dir` 优先，否则
/// `{models_dir}/tensa/{manifest.dir}`（STT 用 `whisper.models_dir`，TTS 用 `tts.engine.models_dir`）。
/// 这样 `model list` / `model download` 与运行时实际加载的目录一致。
#[must_use]
pub fn target_dir(config: &Config, m: &TensaModelManifest) -> PathBuf {
    use crate::models::config::TtsBackend;
    match m.id {
        "tensa-cohere" => config
            .whisper
            .engine
            .tensa
            .resolve_model_dir(&config.whisper.models_dir),
        "tensa-voxcpm" => config
            .tts
            .engine
            .tensa
            .resolve_model_dir(TtsBackend::VoxCpm, &config.tts.engine.models_dir)
            .unwrap_or_else(|| {
                Path::new(&config.tts.engine.models_dir)
                    .join("tensa")
                    .join(m.dir)
            }),
        "tensa-indextts" => config
            .tts
            .engine
            .tensa
            .resolve_model_dir(TtsBackend::IndexTts, &config.tts.engine.models_dir)
            .unwrap_or_else(|| {
                Path::new(&config.tts.engine.models_dir)
                    .join("tensa")
                    .join(m.dir)
            }),
        _ => {
            let models_dir = if m.kind == "TTS" {
                &config.tts.engine.models_dir
            } else {
                &config.whisper.models_dir
            };
            Path::new(models_dir).join("tensa").join(m.dir)
        }
    }
}

/// 必备文件是否齐全（展示 / 回退判定用；不校验权重内容）
#[must_use]
pub fn is_complete(dir: &Path, m: &TensaModelManifest) -> bool {
    m.required
        .iter()
        .all(|f| dir.join(f).is_file() && dir.join(f).metadata().is_ok_and(|md| md.len() > 0))
}

/// HF tree API 条目
#[derive(Debug, Deserialize)]
struct TreeEntry {
    path: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default = "default_type")]
    r#type: String,
}

fn default_type() -> String {
    "file".to_owned()
}

/// 不需要下载的路径前缀 / 文件（测试音频、图片、文档）
fn is_skipped(path: &str) -> bool {
    path.starts_with("tests/")
        || path.starts_with("assets/")
        || path.starts_with('.')
        || path == "README.md"
        || path.ends_with(".png")
        || path.ends_with(".jpg")
        || path.ends_with(".md")
}

/// 下载结果统计
#[derive(Debug, Default)]
pub struct DownloadReport {
    pub downloaded_files: usize,
    pub skipped_files: usize,
    pub downloaded_bytes: u64,
}

/// 下载一个 tensa 模型到本地目录（阻塞；CLI 在 tokio 内 await）。
///
/// 1. `GET {endpoint}/api/models/{repo}/tree/main?recursive=true` 取完整文件树
/// 2. 逐文件下载（已存在且大小一致 → 跳过；`.part` 续传；`206` 追加）
/// 3. 校验必备清单；任一缺失 → `Err`（附镜像 / 代理提示）
pub async fn download(
    config: &Config,
    m: &TensaModelManifest,
    endpoint_override: Option<&str>,
) -> Result<(PathBuf, DownloadReport), VoiceCliError> {
    let endpoint = endpoint_override
        .map(str::to_owned)
        .or_else(|| std::env::var("HF_ENDPOINT").ok())
        .unwrap_or_else(|| "https://huggingface.co".to_owned());
    let endpoint = endpoint.trim().trim_end_matches('/').to_owned();
    let target = target_dir(config, m);
    std::fs::create_dir_all(&target)
        .map_err(|e| VoiceCliError::Model(format!("create {}: {e}", target.display())))?;

    info!(
        "Downloading tensa model {} ({}) from {}/{} -> {}",
        m.id,
        m.size_hint,
        endpoint,
        m.repo,
        target.display()
    );

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .user_agent("voice-cli/tensa-model")
        .build()
        .map_err(|e| VoiceCliError::Model(format!("build http client: {e}")))?;

    // 1. 文件树
    let tree_url = format!(
        "{}/api/models/{}/tree/main?recursive=true",
        endpoint, m.repo
    );
    let entries: Vec<TreeEntry> = client
        .get(&tree_url)
        .send()
        .await
        .map_err(|e| {
            VoiceCliError::Model(format!(
                "list files failed: GET {tree_url}: {e}（HF 不可达？可设 HF_ENDPOINT=https://hf-mirror.com，\
                 或 HTTPS_PROXY 走代理）"
            ))
        })?
        .error_for_status()
        .map_err(|e| VoiceCliError::Model(format!("list files failed: GET {tree_url}: {e}")))?
        .json()
        .await
        .map_err(|e| VoiceCliError::Model(format!("parse file tree from {tree_url}: {e}")))?;

    let files: Vec<&TreeEntry> = entries
        .iter()
        .filter(|e| e.r#type != "directory" && !is_skipped(&e.path))
        .collect();
    info!("{} files to sync", files.len());

    // 2. 逐文件
    let mut report = DownloadReport::default();
    for entry in &files {
        let dest = target.join(&entry.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| VoiceCliError::Model(format!("create {}: {e}", parent.display())))?;
        }
        if let Some(size) = entry.size
            && dest.is_file()
            && dest.metadata().is_ok_and(|md| md.len() == size)
        {
            report.skipped_files += 1;
            continue;
        }
        let url = format!("{}/{}/resolve/main/{}", endpoint, m.repo, entry.path);
        let bytes = download_file(&client, &url, &dest, entry.size).await?;
        report.downloaded_files += 1;
        report.downloaded_bytes += bytes;
    }

    // 3. 必备清单（存在且非空）
    let missing: Vec<&str> = m
        .required
        .iter()
        .copied()
        .filter(|f| {
            let p = target.join(f);
            !(p.is_file() && p.metadata().is_ok_and(|md| md.len() > 0))
        })
        .collect();
    if !missing.is_empty() {
        return Err(VoiceCliError::Model(format!(
            "tensa model {} incomplete, missing: {}（若经 hf-mirror 下载：mirror 对小文件 308 到 huggingface.co，\
             请配置 HTTPS_PROXY 代理或直连后重试；已下载的文件会自动跳过）",
            m.id,
            missing.join(", ")
        )));
    }

    // IndexTTS：48 kHz hi-fi 的 enhancer 在独立仓库、引擎只认 HF hub cache 的固定 layout → 一并拉取
    if m.id == TENSA_INDEXTTS.id {
        ensure_indextts_hifi(&client, &endpoint, &mut report)
            .await
            .map_err(|e| {
                VoiceCliError::Model(format!(
                    "IndexTTS 48 kHz enhancer: {e}（22.05 kHz 主模型已就绪；重跑 \
                     `voice-cli model download tensa-indextts` 将续传）"
                ))
            })?;
    }

    info!(
        "tensa model {} ready at {} ({} files downloaded, {} skipped, {:.1} MB)",
        m.id,
        target.display(),
        report.downloaded_files,
        report.skipped_files,
        report.downloaded_bytes as f64 / 1e6
    );
    Ok((target, report))
}

/// 单文件下载（支持 `.part` 续传；`expected` 为 tree 给出的大小，用于校验）。
async fn download_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected: Option<u64>,
) -> Result<u64, VoiceCliError> {
    let part = dest.with_extension("part");
    if dest.is_file() && expected.is_none_or(|n| dest.metadata().is_ok_and(|md| md.len() == n)) {
        return Ok(0);
    }
    let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let mut req = client.get(url);
    if have > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
    }
    let resp = req.send().await.map_err(|e| {
        VoiceCliError::Model(format!(
            "GET {url} failed: {e}（经 hf-mirror 时小文件会 308 到 huggingface.co，需 HTTPS_PROXY）"
        ))
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(VoiceCliError::Model(format!(
            "GET {url} returned HTTP {status}"
        )));
    }
    let append = status == reqwest::StatusCode::PARTIAL_CONTENT;
    let content_len = resp.content_length().unwrap_or(0);
    let total = if append {
        have + content_len
    } else {
        content_len
    };

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .append(append)
        .truncate(!append)
        .create(true)
        .open(&part)
        .map_err(|e| VoiceCliError::Model(format!("open {}: {e}", part.display())))?;
    let mut written = if append { have } else { 0 };
    let mut next_report = (written / (64 * 1024 * 1024) + 1) * 64 * 1024 * 1024;
    let mut stream = resp.bytes_stream();
    use futures::StreamExt as _;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|e| VoiceCliError::Model(format!("stream {url}: {e}（重跑将断点续传）")))?;
        std::io::Write::write_all(&mut file, &chunk)
            .map_err(|e| VoiceCliError::Model(format!("write {}: {e}", part.display())))?;
        written += chunk.len() as u64;
        if written >= next_report {
            next_report += 64 * 1024 * 1024;
            info!(
                "  {} {:.0}/{:.0} MB",
                dest.file_name().and_then(|s| s.to_str()).unwrap_or("?"),
                written as f64 / 1e6,
                total as f64 / 1e6
            );
        }
    }
    drop(file);
    if let Some(n) = expected
        && n > 0
        && written != n
    {
        return Err(VoiceCliError::Model(format!(
            "size mismatch for {}: got {written}, expected {n}（删除 .part 后重试）",
            dest.display()
        )));
    }
    std::fs::rename(&part, dest).map_err(|e| {
        VoiceCliError::Model(format!(
            "rename {} -> {}: {e}",
            part.display(),
            dest.display()
        ))
    })?;
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifests_point_at_config_default_dirs() {
        // 下载目录名必须与 config 默认 model_dir 一致，否则下载后引擎找不到
        let cfg = Config::default();
        assert_eq!(
            target_dir(&cfg, &TENSA_COHERE),
            cfg.whisper
                .engine
                .tensa
                .resolve_model_dir(&cfg.whisper.models_dir)
        );
        assert_eq!(
            target_dir(&cfg, &TENSA_VOXCPM),
            cfg.tts
                .engine
                .tensa
                .resolve_model_dir(
                    crate::models::config::TtsBackend::VoxCpm,
                    &cfg.tts.engine.models_dir
                )
                .unwrap()
        );
        assert_eq!(
            target_dir(&cfg, &TENSA_INDEXTTS),
            cfg.tts
                .engine
                .tensa
                .resolve_model_dir(
                    crate::models::config::TtsBackend::IndexTts,
                    &cfg.tts.engine.models_dir
                )
                .unwrap()
        );
    }

    #[test]
    fn target_dir_honors_explicit_tensa_model_dir() {
        // 用户显式配置 model_dir 后，model list / download 必须按同一路径判定/落盘
        let mut cfg = Config::default();
        cfg.whisper.engine.tensa.model_dir = Some("/custom/cohere".to_owned());
        cfg.tts.engine.tensa.voxcpm.model_dir = Some("/custom/voxcpm".to_owned());
        cfg.tts.engine.tensa.indextts.model_dir = Some("/custom/indextts".to_owned());
        assert_eq!(
            target_dir(&cfg, &TENSA_COHERE),
            PathBuf::from("/custom/cohere")
        );
        assert_eq!(
            target_dir(&cfg, &TENSA_VOXCPM),
            PathBuf::from("/custom/voxcpm")
        );
        assert_eq!(
            target_dir(&cfg, &TENSA_INDEXTTS),
            PathBuf::from("/custom/indextts")
        );
    }

    #[test]
    fn hifi_path_matches_index_tts_hf_cache_layout() {
        // 引擎 resolve_hifi_weights() 拼的路径：<hub>/models--AEmotionStudio--lavasr-models/
        // snapshots/<rev>/enhancer_v2/model.safetensors。我们下载到同一路径，引擎才能读到。
        let p = hifi_path_in_root(Path::new("/hub"));
        assert_eq!(
            p,
            PathBuf::from(
                "/hub/models--AEmotionStudio--lavasr-models/snapshots/291b7810dcd42e111b114fcc6cf07d0d021b9bea/enhancer_v2/model.safetensors"
            )
        );
        assert_eq!(INDEXTTS_HIFI_REPO, "AEmotionStudio/lavasr-models");
        assert_eq!(INDEXTTS_HIFI_FILE, "enhancer_v2/model.safetensors");
    }

    #[test]
    fn hifi_roots_follow_engine_priority() {
        let roots = hifi_roots_from(Some("/hc"), Some("/home/hf"), Some("/home/u"));
        assert_eq!(
            roots,
            vec![
                PathBuf::from("/hc"),
                PathBuf::from("/home/hf/hub"),
                PathBuf::from("/home/u/.cache/huggingface/hub")
            ]
        );
        // 空/空白环境变量被忽略，顺序保持
        let roots = hifi_roots_from(Some("  "), None, Some("/u"));
        assert_eq!(roots, vec![PathBuf::from("/u/.cache/huggingface/hub")]);
    }

    #[test]
    fn lookup_and_skip_rules() {
        assert_eq!(
            find_manifest("tensa-voxcpm").map(|m| m.dir),
            Some("VoxCPM2-8bit")
        );
        assert!(find_manifest("voxcpm").is_none());
        assert!(is_skipped("tests/audio/a.wav"));
        assert!(is_skipped("assets/x.png"));
        assert!(is_skipped(".gitattributes"));
        assert!(!is_skipped("alignment_tokenizer/tokenizer.json"));
    }

    #[test]
    fn completeness_requires_all_required_files() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_complete(dir.path(), &TENSA_VOXCPM));
        std::fs::write(dir.path().join("config.json"), "{}").unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.path().join("model.safetensors"), "x").unwrap();
        assert!(is_complete(dir.path(), &TENSA_VOXCPM));
        // 空文件视为缺失
        std::fs::write(dir.path().join("model.safetensors"), "").unwrap();
        assert!(!is_complete(dir.path(), &TENSA_VOXCPM));
    }
}
