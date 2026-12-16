use std::path::{Path, PathBuf};

#[derive(Debug, serde::Deserialize)]
struct DeployManifest {
    /// OSS tarball version (e.g. `0.2.1`). Decoupled from npm package `version`.
    #[serde(default, rename = "assetVersion")]
    asset_version: Option<String>,
    #[serde(default, rename = "optionalAssets")]
    optional_assets: OptionalAssets,
}

#[derive(Debug, Default, serde::Deserialize)]
struct OptionalAssets {
    #[serde(default)]
    venv: std::collections::HashMap<String, String>,
    #[serde(default, rename = "whisperLargeV3")]
    whisper_large_v3: std::collections::HashMap<String, String>,
    #[serde(default, rename = "whisperAll")]
    whisper_all: std::collections::HashMap<String, String>,
    /// SenseVoice STT 模型包（平台无关纯文件，三平台键同 URL；URL 无 {version}——
    /// 模型版本独立于包版本，见 `mineruModels` 同款处理）
    #[serde(default, rename = "sensevoiceModels")]
    sensevoice_models: std::collections::HashMap<String, String>,
    #[serde(default, rename = "voiceCliCuda")]
    voice_cli_cuda: std::collections::HashMap<String, String>,
    #[serde(default, rename = "voiceCliVulkan")]
    voice_cli_vulkan: std::collections::HashMap<String, String>,
    /// MinerU pipeline 模型缓存包（平台无关——三平台同 URL，模型是纯文件）。
    /// URL 不含 {version} 占位符：模型版本独立于包版本（PDF-Extract-Kit-1.0）
    #[serde(default, rename = "mineruModels")]
    mineru_models: std::collections::HashMap<String, String>,
    /// 静态 ffmpeg 二进制（voice-cli STT 音频解码依赖；顶层平铺 ffmpeg(.exe)
    /// 的 tar.gz）。**平台强相关**——按平台精确取键，无跨平台 fallback
    ///（错架构二进制比缺失更糟）。URL 无 {version}：ffmpeg 版本独立于包版本
    #[serde(default)]
    ffmpeg: std::collections::HashMap<String, String>,
}

/// Which prebuilt Whisper ggml tarball to fetch from OSS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhisperModelsPack {
    /// Default deploy: `ggml-large-v3.bin` only (~3GB).
    LargeV3,
    /// All supported ggml models (tiny … large-v3).
    All,
}

impl WhisperModelsPack {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "large-v3" | "large_v3" => Some(Self::LargeV3),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    /// Tarball file name for a deploy asset version.
    pub fn archive_filename(&self, version: &str) -> String {
        match self {
            Self::LargeV3 => format!("whisper-ggml-large-v3-{version}.tar.gz"),
            Self::All => format!("whisper-ggml-all-{version}.tar.gz"),
        }
    }
}

/// Vendor key for the current platform, e.g. `darwin-arm64`.
pub fn platform_vendor_key() -> &'static str {
    vendor_key_for(std::env::consts::OS, std::env::consts::ARCH).unwrap_or_else(|| {
        panic!(
            "unsupported platform for deploy-installer: {}-{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })
}

/// 纯函数：OS/arch → vendor key（任意平台可单测）。未支持组合返回 None。
pub fn vendor_key_for(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("windows", "x86_64") => Some("windows-x64"),
        _ => None,
    }
}

/// 服务可执行文件名（Windows 带 `.exe` 后缀，vendor 与 install 目录统一）。
pub fn binary_name(service: &str) -> String {
    if cfg!(windows) {
        format!("{service}.exe")
    } else {
        service.to_string()
    }
}

/// Root of bundled vendor assets (`NUWAX_DEPLOY_ROOT` or adjacent to the binary).
pub fn deploy_root() -> PathBuf {
    if let Ok(root) = std::env::var("NUWAX_DEPLOY_ROOT")
        && !root.is_empty()
    {
        return PathBuf::from(root);
    }
    // Walk up from executable to find workspace npm vendor (cargo run / dev)
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe.parent().map(PathBuf::from);
        for _ in 0..12 {
            let Some(d) = dir.clone() else { break };
            let candidate = d.join("npm/deploy-installer/vendor");
            if candidate.is_dir() {
                return candidate;
            }
            let vendor = d.join("vendor");
            if vendor.is_dir() {
                return vendor;
            }
            let mut parent = d;
            if !parent.pop() {
                break;
            }
            dir = Some(parent);
        }
    }
    PathBuf::from("vendor")
}

/// Package version from `NUWAX_DEPLOY_VERSION` or workspace default.
pub fn deploy_version() -> String {
    std::env::var("NUWAX_DEPLOY_VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string())
}

/// SemVer core used for OSS optional assets.
///
/// Prefer `assetVersion` in `vendor/templates/manifest.json` so beta npm releases
/// (e.g. `0.2.3-beta.2`) can reuse stable OSS tarballs (`0.2.1`). Falls back to
/// stripping prerelease from the package version when `assetVersion` is absent.
pub fn deploy_asset_version() -> String {
    manifest_asset_version().unwrap_or_else(|| {
        let v = deploy_version();
        v.split('-').next().unwrap_or(&v).to_string()
    })
}

fn load_manifest() -> Option<DeployManifest> {
    let path = deploy_root().join("templates/manifest.json");
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Read `assetVersion` from manifest when set and non-empty.
fn manifest_asset_version() -> Option<String> {
    let manifest = load_manifest()?;
    let v = manifest.asset_version?;
    if v.is_empty() { None } else { Some(v) }
}

/// `vendor/<platform>/document-parser` bundled binary.
pub fn bundled_binary_path(service: &str) -> PathBuf {
    deploy_root()
        .join(platform_vendor_key())
        .join(binary_name(service))
}

/// `vendor/templates/<service>/`
pub fn bundled_templates_dir(service: &str) -> PathBuf {
    deploy_root().join("templates").join(service)
}

/// Default install directory for document-parser.
pub fn default_document_parser_install_dir() -> PathBuf {
    if let Some(home) = home_dir() {
        return home.join("document-parser");
    }
    PathBuf::from("./document-parser")
}

/// Default install directory for voice-cli.
pub fn default_voice_cli_install_dir() -> PathBuf {
    if let Some(home) = home_dir() {
        return home.join("voice-cli");
    }
    PathBuf::from("./voice-cli")
}

/// 用户主目录（unix HOME；Windows USERPROFILE——npm 全局运行环境两者其一存在）。
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Resolve optional prebuilt venv download URL from `vendor/templates/manifest.json`.
pub fn optional_venv_download_url() -> Option<String> {
    optional_asset_url(|assets| assets.venv.get(platform_vendor_key()))
}

fn optional_asset_url(pick: impl FnOnce(&OptionalAssets) -> Option<&String>) -> Option<String> {
    let manifest = load_manifest()?;
    let template = pick(&manifest.optional_assets)?;
    let version = deploy_asset_version();
    Some(template.replace("{version}", &version))
}

/// OSS tarball basename for prebuilt voice-cli + sherpa CUDA libs (Linux x86_64).
pub fn voice_cli_cuda_archive_filename(version: &str) -> String {
    format!("voice-cli-cuda-linux-x64-{version}.tar.gz")
}

/// Resolve optional voice-cli CUDA bundle URL from manifest (Linux x86_64 only).
pub fn optional_voice_cli_cuda_url() -> Option<String> {
    optional_asset_url(|assets| assets.voice_cli_cuda.get("linux-x64"))
}

/// Build voice-cli CUDA tarball URL from an OSS base directory.
pub fn voice_cli_cuda_download_url_from_base(base: &str) -> String {
    let version = deploy_asset_version();
    let name = voice_cli_cuda_archive_filename(&version);
    format!("{}/{}", base.trim_end_matches('/'), name)
}

/// OSS tarball basename for prebuilt voice-cli Vulkan bundle (Linux x86_64).
pub fn voice_cli_vulkan_archive_filename(version: &str) -> String {
    format!("voice-cli-vulkan-linux-x64-{version}.tar.gz")
}

/// Resolve optional voice-cli Vulkan bundle URL from manifest (Linux x86_64 only).
pub fn optional_voice_cli_vulkan_url() -> Option<String> {
    optional_asset_url(|assets| assets.voice_cli_vulkan.get("linux-x64"))
}

/// Build voice-cli Vulkan tarball URL from an OSS base directory.
pub fn voice_cli_vulkan_download_url_from_base(base: &str) -> String {
    let version = deploy_asset_version();
    let name = voice_cli_vulkan_archive_filename(&version);
    format!("{}/{}", base.trim_end_matches('/'), name)
}

/// OSS tarball basename for the SenseVoice STT model pack (platform-independent).
/// 模型版本独立于包版本：文件名固定，不带 {version} 占位符
/// （ SenseVoice 上游 release 名 `sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17` ）。
pub fn sensevoice_models_archive_filename() -> String {
    "sensevoice-models.tar.gz".to_string()
}

/// Resolve optional SenseVoice model pack URL from manifest.
///
/// 模型平台无关（三平台键同 URL）——按本平台键取，缺键时回退任一可用键
/// （同 `optional_mineru_models_url` 的容错）。
pub fn optional_sensevoice_models_url() -> Option<String> {
    optional_asset_url(|assets| {
        assets
            .sensevoice_models
            .get(platform_vendor_key())
            .or_else(|| assets.sensevoice_models.values().next())
    })
}

/// Build SenseVoice model pack URL from an OSS base directory
/// （`uploads/voice-cli` 层级；文件名固定、无 {version}，模型版本独立于包版本）。
pub fn sensevoice_models_download_url_from_base(base: &str) -> String {
    format!(
        "{}/models/{}",
        base.trim_end_matches('/'),
        sensevoice_models_archive_filename()
    )
}

/// Resolve optional prebuilt Whisper ggml tarball URL from manifest.
pub fn optional_whisper_download_url(pack: WhisperModelsPack) -> Option<String> {
    optional_asset_url(|assets| match pack {
        WhisperModelsPack::LargeV3 => assets.whisper_large_v3.get(platform_vendor_key()),
        WhisperModelsPack::All => assets.whisper_all.get(platform_vendor_key()),
    })
}

/// Resolve optional MinerU pipeline models cache URL from manifest.
///
/// 模型平台无关（三平台键同 URL）——按本平台键取，缺键时回退任一可用键
/// （manifest 只配部分平台的容错）。
pub fn optional_mineru_models_url() -> Option<String> {
    optional_asset_url(|assets| {
        assets
            .mineru_models
            .get(platform_vendor_key())
            .or_else(|| assets.mineru_models.values().next())
    })
}

/// Build MinerU models cache URL from an OSS base directory
/// （`uploads/document-parser` 层级，与 venv/whisper 的 from_base 模式对齐）。
/// 模型版本独立于包版本：路径稳定、无 {version} 占位符
pub fn mineru_models_download_url_from_base(base: &str) -> String {
    format!(
        "{}/models/mineru-pipeline-models-pdf-extract-kit-1.0.tar.gz",
        base.trim_end_matches('/')
    )
}

/// 纯函数：指定 vendor key 的 ffmpeg 资产 URL（任意平台可单测）。
/// 平台强相关——不做跨平台 fallback（错架构二进制比缺失更糟）
pub fn ffmpeg_url_for(vendor_key: &str) -> Option<String> {
    optional_asset_url(|assets| assets.ffmpeg.get(vendor_key))
}

/// 本平台（vendor key 精确匹配）的 ffmpeg 资产 URL
pub fn optional_ffmpeg_url() -> Option<String> {
    ffmpeg_url_for(platform_vendor_key())
}

/// Build ffmpeg tarball URL from an OSS base directory
/// （`uploads/voice-cli` 层级；文件名与 manifest 的 ffmpeg-static-<key> 约定一致）
pub fn ffmpeg_download_url_from_base(base: &str, vendor_key: &str) -> String {
    format!(
        "{base}/ffmpeg/ffmpeg-static-{vendor_key}.tar.gz",
        base = base.trim_end_matches('/')
    )
}

/// Build Whisper tarball URL from an OSS base directory and pack kind.
pub fn whisper_download_url_from_base(base: &str, pack: WhisperModelsPack) -> String {
    let version = deploy_asset_version();
    let name = pack.archive_filename(&version);
    format!("{}/{}", base.trim_end_matches('/'), name)
}

/// Copy a file if the source exists.
pub fn copy_if_exists(src: &Path, dst: &Path) -> std::io::Result<bool> {
    if !src.exists() {
        return Ok(false);
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(src, dst)?;
    Ok(true)
}

#[cfg(unix)]
pub fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
pub fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 这些测试都通过 set_var 突变全局 env（NUWAX_DEPLOY_ROOT/VERSION），
    /// 并行执行会互踩——用互斥锁在模块内串行化（无新依赖）。
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 读取仓库 manifest 的 assetVersion（测试期望跟随 manifest 而非硬编码，
    /// 提升 assetVersion 时无需同步改测试）。
    fn manifest_asset_version() -> String {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor/templates/manifest.json");
        let content = std::fs::read_to_string(path).unwrap();
        let v: serde_json::Value = serde_json::from_str(&content).unwrap();
        v["assetVersion"].as_str().unwrap().to_string()
    }

    #[test]
    fn asset_version_strips_prerelease_when_manifest_missing_asset_version() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // 构造无 assetVersion 的 manifest，验证回退到包版本剥离 prerelease
        let dir = tempfile::tempdir().unwrap();
        let templates = dir.path().join("templates");
        std::fs::create_dir_all(&templates).unwrap();
        std::fs::write(
            templates.join("manifest.json"),
            r#"{"version": "0.2.1", "optionalAssets": {}}"#,
        )
        .unwrap();
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", dir.path().display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.9-beta.2");
        }
        assert_eq!(deploy_asset_version(), "0.2.9");
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.9");
        }
        assert_eq!(deploy_asset_version(), "0.2.9");
    }

    #[test]
    fn asset_version_from_manifest_overrides_newer_package_version() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        let expected = manifest_asset_version();
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.3-beta.2");
        }
        assert_eq!(
            deploy_asset_version(),
            expected,
            "manifest assetVersion should pin OSS filenames"
        );
        // 交叉验证所有可选资产 URL 都被解析过：不含未替换的 {version} 占位符，
        // 也不被包版本（NUWAX_DEPLOY_VERSION 注入值）污染。
        // 注意：不断言具体版本号——manifest 允许把内容未变的资产钉字面旧版本
        // （venv/whisper 钉 0.2.33、cuda/vulkan 钉 0.2.34），版本策略由各资产
        // 自己的测试覆盖（断言文件名形态）
        for (name, url) in [
            ("cuda", optional_voice_cli_cuda_url()),
            ("vulkan", optional_voice_cli_vulkan_url()),
            (
                "whisper",
                optional_whisper_download_url(WhisperModelsPack::LargeV3),
            ),
        ]
        .into_iter()
        .filter_map(|(name, url)| url.map(|u| (name, u)))
        {
            assert!(!url.contains("{version}"), "{name} URL 占位符未替换: {url}");
            assert!(
                !url.contains("0.2.3-beta.2"),
                "{name} URL 应被 assetVersion 钉住，而非包版本: {url}"
            );
            assert!(!url.contains("beta"), "{name} URL 不应含 beta: {url}");
        }
    }

    #[test]
    fn optional_venv_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        // venv 预编译资产当前仅 darwin-arm64（按 platform_vendor_key 查表），
        // 断言按平台镜像生产语义：mac 有 URL，其他平台正确返回 None
        if cfg!(target_os = "macos") {
            let url = optional_venv_download_url()
                .expect("manifest should provide darwin-arm64 venv URL");
            // venv 内容随包版本演进慢——0.2.34 起 URL 钉字面版本（未必等于 assetVersion），
            // 断言文件名形态 + 无 beta 污染 + 占位符已替换，不锁具体版本号
            assert!(url.contains("venv-macos-arm64-"), "got {url}");
            assert!(url.ends_with(".tar.gz"), "got {url}");
            assert!(
                !url.contains("beta"),
                "beta 包须复用 stable venv 资产: {url}"
            );
            assert!(!url.contains("{version}"), "占位符应已替换: {url}");
        } else {
            assert!(
                optional_venv_download_url().is_none(),
                "manifest has no venv asset for this platform"
            );
        }
    }

    #[test]
    fn optional_whisper_large_v3_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        // whisper 资产全平台（ggml 平台无关，三平台同 URL——2026-09-10 起）。
        // ggml 模型文件与代码解耦——0.2.34 起 URL 钉字面版本（未必等于 assetVersion），
        // 断言文件名形态 + 无 beta 污染 + 占位符已替换，不锁具体版本号
        let url = optional_whisper_download_url(WhisperModelsPack::LargeV3)
            .expect("manifest should provide whisperLargeV3 URL on every platform");
        assert!(url.contains("whisper-ggml-large-v3-"), "got {url}");
        assert!(url.ends_with(".tar.gz"), "got {url}");
        assert!(!url.contains("beta"), "got {url}");
        assert!(!url.contains("{version}"), "占位符应已替换: {url}");
    }

    #[test]
    fn optional_mineru_models_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        let url = optional_mineru_models_url()
            .expect("manifest should provide mineruModels URL on every platform");
        // 模型版本独立于包版本：URL 无 {version} 占位符（替换为 no-op）、稳定路径
        assert!(
            url.contains("mineru-pipeline-models-pdf-extract-kit-1.0.tar.gz"),
            "got {url}"
        );
        assert!(!url.contains("0.2."), "models URL 不应带包版本: {url}");
    }

    #[test]
    fn optional_voice_cli_cuda_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        let expected = manifest_asset_version();
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        let url = optional_voice_cli_cuda_url();
        assert!(url.is_some(), "manifest should provide voiceCliCuda URL");
        let url = url.unwrap();
        // GPU bundle 内容与 npm 版本解耦：manifest 可能把 {version} 换成字面版本
        // （0.2.35 起 cuda/vulkan 钉 0.2.34——bundle 未变，免 705MB 重传）。
        // 断言文件名形态 + 无 beta 污染 + 占位符已替换，不锁具体版本号
        assert!(url.contains("voice-cli-cuda-linux-x64-"), "got {url}");
        assert!(url.ends_with(".tar.gz"), "got {url}");
        assert!(!url.contains("beta"), "got {url}");
        assert!(!url.contains("{version}"), "占位符应已替换: {url}");
        let _ = expected;
        assert!(!url.contains("beta"));
    }

    #[test]
    fn optional_ffmpeg_url_covers_all_five_platforms() {
        // 必须持 ENV_LOCK 并指向仓库 manifest 根：邻近测试会 set_var 到临时 root，
        // 不设的话本测试会偶发读到无 ffmpeg 键的临时 manifest。
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
        }
        // ffmpeg 资产五平台键齐全（arm64/amd64 双架构）；直查任意宿主可测
        for key in [
            "darwin-arm64",
            "darwin-x64",
            "linux-x64",
            "linux-arm64",
            "windows-x64",
        ] {
            let url = ffmpeg_url_for(key).unwrap_or_else(|| panic!("{key} 应有 ffmpeg URL"));
            assert!(
                url.contains(&format!("ffmpeg-static-{key}.tar.gz")),
                "{key}: {url}"
            );
        }
        // 无跨平台 fallback：未知键返回 None
        assert!(ffmpeg_url_for("windows-arm64").is_none());
        assert!(ffmpeg_url_for("nope").is_none());
    }

    #[test]
    fn optional_voice_cli_vulkan_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        let expected = manifest_asset_version();
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        // 与 cuda URL 测试不同：不按 platform_vendor_key 查表（linux-x64 直查），
        // 任意平台都能断言（vulkan bundle 是 manifest 新增键，缺失即测试失败）
        let url = optional_voice_cli_vulkan_url();
        assert!(url.is_some(), "manifest should provide voiceCliVulkan URL");
        let url = url.unwrap();
        // 同 cuda：bundle 版本可钉字面值，断言形态而非具体版本号
        assert!(url.contains("voice-cli-vulkan-linux-x64-"), "got {url}");
        assert!(url.ends_with(".tar.gz"), "got {url}");
        assert!(!url.contains("beta"), "got {url}");
        assert!(!url.contains("{version}"), "占位符应已替换: {url}");
        let _ = expected;
    }

    #[test]
    fn optional_sensevoice_models_url_from_manifest() {
        let _env_guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../npm/deploy-installer/vendor");
        // SAFETY: test-only env mutation; no concurrent env access in unit tests.
        unsafe {
            std::env::set_var("NUWAX_DEPLOY_ROOT", root.display().to_string());
            std::env::set_var("NUWAX_DEPLOY_VERSION", "0.2.1-beta.2");
        }
        let url =
            optional_sensevoice_models_url().expect("manifest should provide sensevoiceModels URL");
        assert!(url.contains("models/sensevoice-models.tar.gz"), "got {url}");
        // 模型版本独立于包版本：URL 无 {version} 占位符、不带包版本号
        assert!(!url.contains("{version}"), "URL 不应含占位符: {url}");
        assert!(!url.contains("0.2."), "models URL 不应带包版本: {url}");
    }

    #[test]
    fn sensevoice_models_url_from_base_is_versionless() {
        let url =
            sensevoice_models_download_url_from_base("https://oss.example.com/uploads/voice-cli/");
        assert_eq!(
            url,
            "https://oss.example.com/uploads/voice-cli/models/sensevoice-models.tar.gz"
        );
    }
}
