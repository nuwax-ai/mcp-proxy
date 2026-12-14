//! 轻量级脚本执行目录隔离模块（零 `unsafe`）。
//!
//! 采用自执行（self-exec）模式在单线程阶段应用 Linux Landlock LSM 白名单规则，
//! 避免多线程 tokio 进程内 `pre_exec` 的锁死风险与 `unsafe` 代码：
//! 1. 父进程通过 `<self> --landlock-exec --mode <auto|enforce> [--ro ...] [--rw ...] -- <cmd> [args...]` 拉起子进程；
//! 2. 子进程在 `main()` 最早阶段（Tokio 启动前）拦截 `--landlock-exec`，加载 Landlock 规则后调用安全的 `CommandExt::exec()` 原地替换成目标程序（如 `uv`）；
//! 3. `exec()` 保持原 PID/PGID 不变，父进程 `process_group(0)` + 超时组杀语义完全保留；
//! 4. 在不支持 Landlock 的内核（如麒麟 V10 Linux 4.19）上，`auto` 模式打印告警并优雅降级，`enforce` 模式快速失败。

use anyhow::{Context, Result, anyhow, bail};
use log::{debug, warn};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::process::Command;

/// 沙箱策略环境变量名：`auto`（默认）| `enforce` | `off`
pub const SANDBOX_MODE_ENV: &str = "MCP_SANDBOX_MODE";

/// 可选覆盖自执行 helper 二进制路径（便于库单测/集成测试直接驱动真实 Landlock）
pub const SANDBOX_HELPER_BIN_ENV: &str = "MCP_SANDBOX_HELPER_BIN";

/// 内部自执行标志（必须在 argv[1]，且在 Tokio 初始化前处理）
pub const LANDLOCK_EXEC_FLAG: &str = "--landlock-exec";

static SELF_EXEC_SUPPORTED: AtomicBool = AtomicBool::new(false);

/// 允许传递给不可信脚本子进程的环境变量白名单（屏蔽宿主/业务敏感环境变量）
const SAFE_INHERITED_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TZ",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "ALL_PROXY",
    "all_proxy",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_CONFIG_HOME",
    "UV_INDEX_URL",
    "UV_DEFAULT_INDEX",
    "UV_CACHE_DIR",
    "UV_PYTHON_INSTALL_DIR",
    "UV_PYTHON_PREFERENCE",
    "UV_NO_PROGRESS",
    "UV_NATIVE_TLS",
    "UV_INSECURE_HOST",
    "PIP_INDEX_URL",
    "PIP_TRUSTED_HOST",
    "PYTHONUTF8",
    "PYTHONDONTWRITEBYTECODE",
    "DENO_DIR",
    "DENO_NO_UPDATE_CHECK",
    "DENO_TLS_CA_STORE",
    "NODE_ENV",
    "NODE_EXTRA_CA_CERTS",
    "NPM_CONFIG_REGISTRY",
    #[cfg(windows)]
    "SYSTEMROOT",
    #[cfg(windows)]
    "COMSPEC",
    #[cfg(windows)]
    "PATHEXT",
    #[cfg(windows)]
    "WINDIR",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "APPDATA",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "PROGRAMDATA",
    #[cfg(windows)]
    "SYSTEMDRIVE",
];

/// Linux 系统只读（含可执行）基础目录
const SYSTEM_RO_PATHS: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/lib32",
    "/bin",
    "/sbin",
    "/etc",
    "/sys/fs/cgroup",
    "/sys/devices/system/cpu",
    "/proc/cpuinfo",
    "/proc/meminfo",
    "/proc/stat",
    "/proc/filesystems",
    "/proc/mounts",
    "/proc/version",
    "/proc/uptime",
    "/proc/sys",
    "/dev/urandom",
    "/dev/random",
];

/// Linux 仅允许读写的标准空/零设备节点
const SYSTEM_RW_DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/full"];

/// Landlock 沙箱运行模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxMode {
    /// 支持 Landlock 则强制启用，内核不支持（如 4.19）则告警后降级执行
    Auto,
    /// 必须成功启用 Landlock，否则拒绝执行（Fail Fast）
    Enforce,
    /// 显式关闭 Landlock 封装（仅保留 Deno 原生沙箱与 stdin/TMPDIR 隔离）
    Off,
}

impl SandboxMode {
    pub fn from_env() -> Result<Self> {
        match std::env::var(SANDBOX_MODE_ENV) {
            Ok(raw) => Self::parse(&raw),
            Err(std::env::VarError::NotPresent) => Ok(Self::Auto),
            Err(e) => Err(anyhow!("读取环境变量 {SANDBOX_MODE_ENV} 失败: {e}")),
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(Self::Auto),
            "enforce" | "strict" => Ok(Self::Enforce),
            "off" | "disabled" | "none" => Ok(Self::Off),
            other => bail!("无效的 {SANDBOX_MODE_ENV} 取值 '{other}'，仅支持 auto | enforce | off"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Enforce => "enforce",
            Self::Off => "off",
        }
    }
}

/// 声明当前二进制在 `main()` 入口已接入 [`try_handle_landlock_exec_from_args`]
pub fn mark_self_exec_supported() {
    SELF_EXEC_SUPPORTED.store(true, Ordering::Relaxed);
}

/// 查询当前进程是否声明支持自执行 Landlock
pub fn is_self_exec_supported() -> bool {
    SELF_EXEC_SUPPORTED.load(Ordering::Relaxed)
}

/// 解析可用的 Landlock helper 二进制路径
pub fn resolve_helper_binary() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var(SANDBOX_HELPER_BIN_ENV) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    if is_self_exec_supported() {
        return std::env::current_exe().ok();
    }
    None
}

/// 清空子进程环境变量并仅回填白名单运行期变量与独占临时目录
pub fn apply_sanitized_env(command: &mut Command, workdir: &Path) {
    command.env_clear();
    for key in SAFE_INHERITED_ENV_VARS {
        if let Some(val) = std::env::var_os(key) {
            command.env(key, val);
        }
    }
    command
        .env("TMPDIR", workdir)
        .env("TEMP", workdir)
        .env("TMP", workdir);
}

/// 自执行 Landlock 规则规格
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandlockSpec {
    pub mode: SandboxMode,
    pub ro_paths: Vec<PathBuf>,
    pub rw_paths: Vec<PathBuf>,
    pub program: OsString,
    pub args: Vec<OsString>,
}

impl LandlockSpec {
    /// 序列化为 helper 子进程的命令行参数
    pub fn to_helper_args(&self) -> Vec<OsString> {
        let mut out = Vec::with_capacity(
            4 + self.ro_paths.len() * 2 + self.rw_paths.len() * 2 + self.args.len(),
        );
        out.push(OsString::from(LANDLOCK_EXEC_FLAG));
        out.push(OsString::from("--mode"));
        out.push(OsString::from(self.mode.as_str()));
        for path in &self.ro_paths {
            out.push(OsString::from("--ro"));
            out.push(path.as_os_str().to_os_string());
        }
        for path in &self.rw_paths {
            out.push(OsString::from("--rw"));
            out.push(path.as_os_str().to_os_string());
        }
        out.push(OsString::from("--"));
        out.push(self.program.clone());
        out.extend(self.args.iter().cloned());
        out
    }

    /// 从完整 argv（含 argv[0]）解析自执行规格；非自执行调用返回 `Ok(None)`
    pub fn parse_argv<I>(argv: I) -> Result<Option<Self>>
    where
        I: IntoIterator<Item = OsString>,
    {
        let mut iter = argv.into_iter();
        let _exe = iter.next();
        let Some(first) = iter.next() else {
            return Ok(None);
        };
        if first != OsStr::new(LANDLOCK_EXEC_FLAG) {
            return Ok(None);
        }

        let mut mode = SandboxMode::Auto;
        let mut ro_paths = Vec::new();
        let mut rw_paths = Vec::new();
        let mut saw_separator = false;

        while let Some(arg) = iter.next() {
            if arg == OsStr::new("--") {
                saw_separator = true;
                break;
            }
            if arg == OsStr::new("--mode") {
                let raw = iter.next().ok_or_else(|| anyhow!("--mode 缺少参数值"))?;
                let raw_str = raw
                    .to_str()
                    .ok_or_else(|| anyhow!("--mode 参数包含非法 UTF-8"))?;
                mode = SandboxMode::parse(raw_str)?;
            } else if arg == OsStr::new("--ro") {
                let val = iter.next().ok_or_else(|| anyhow!("--ro 缺少路径参数"))?;
                ro_paths.push(PathBuf::from(val));
            } else if arg == OsStr::new("--rw") {
                let val = iter.next().ok_or_else(|| anyhow!("--rw 缺少路径参数"))?;
                rw_paths.push(PathBuf::from(val));
            } else {
                bail!("未知的 --landlock-exec 参数: {}", arg.to_string_lossy());
            }
        }

        if !saw_separator {
            bail!("--landlock-exec 缺少 '--' 目标命令分隔符");
        }
        let program = iter
            .next()
            .ok_or_else(|| anyhow!("--landlock-exec 在 '--' 之后缺少目标命令"))?;
        let args: Vec<OsString> = iter.collect();

        Ok(Some(Self {
            mode,
            ro_paths,
            rw_paths,
            program,
            args,
        }))
    }
}

/// 进程最早入口钩子（必须在 Tokio 运行时启动之前调用，确保单线程）。
///
/// 若当前进程由 `--landlock-exec` 启动：应用 Landlock 后 `exec` 目标命令（成功则永不返回）；
/// 若非 `--landlock-exec` 启动：返回 `Ok(())` 交回正常主流程。
pub fn try_handle_landlock_exec_from_args() -> Result<()> {
    let Some(spec) = LandlockSpec::parse_argv(std::env::args_os())? else {
        return Ok(());
    };
    apply_landlock_and_exec(&spec)
}

/// 构建 Python (`uv run -s`) 的 Landlock 白名单规格。
///
/// 明确只授权：
/// - 系统基础只读目录（`/usr`, `/lib*`, `/bin`, `/sbin`, `/etc`, `/sys/fs/cgroup`, 部分 `/proc/*`）
/// - `uv` 可执行文件及配置目录
/// - **单个**目标脚本文件 `script_path`（绝不授权 `/tmp/code_cache` 目录）
/// - 本次执行独占临时工作目录 `workdir`（RW）与 `uv` 缓存/Python 工具链目录（RW）
/// - 标准空设备节点（`/dev/null`, `/dev/zero`, `/dev/full`, `/dev/urandom`, `/dev/random`）
///
/// 显式排除：`/app`（含 `/app/logs` 与 `/app/config.yml`）、`/tmp` 与 `/tmp/code_cache` 目录、`/root` 根目录、`/var`。
pub fn build_python_landlock_spec(
    script_path: &Path,
    workdir: &Path,
    uv_args: Vec<OsString>,
    mode: SandboxMode,
) -> Result<LandlockSpec> {
    let mut ro_paths: Vec<PathBuf> = Vec::new();
    let mut rw_paths: Vec<PathBuf> = Vec::new();

    for sys_path in SYSTEM_RO_PATHS {
        let p = Path::new(sys_path);
        if p.exists() {
            push_unique(&mut ro_paths, p.to_path_buf());
        }
    }

    // 仅允许读取当前这一份脚本文件，禁止遍历或读取 /tmp/code_cache 下其他脚本
    let canonical_script = std::fs::canonicalize(script_path)
        .with_context(|| format!("规范化 Python 脚本路径失败: {}", script_path.display()))?;
    push_unique(&mut ro_paths, canonical_script);

    // 解析 uv 可执行文件真实路径并授权其所在目录只读可执行
    let uv_program = resolve_program_in_path("uv").unwrap_or_else(|| PathBuf::from("uv"));
    if uv_program.is_absolute() {
        let real_uv = std::fs::canonicalize(&uv_program).unwrap_or_else(|_| uv_program.clone());
        if let Some(parent) = real_uv.parent() {
            push_unique(&mut ro_paths, parent.to_path_buf());
        }
        if let Some(parent) = uv_program.parent() {
            push_unique(&mut ro_paths, parent.to_path_buf());
        }
    }

    if let Some(home) = env_path("HOME") {
        let local_bin = home.join(".local").join("bin");
        if local_bin.exists() {
            push_unique(&mut ro_paths, local_bin);
        }
        let uv_config = home.join(".config").join("uv");
        if uv_config.exists() {
            push_unique(&mut ro_paths, uv_config);
        }
    }

    // 独占工作目录 / TMPDIR（可读写可执行，供脚本与 uv 临时文件使用）
    let canonical_workdir = std::fs::canonicalize(workdir)
        .with_context(|| format!("规范化独占工作目录失败: {}", workdir.display()))?;
    push_unique(&mut rw_paths, canonical_workdir);

    // uv 缓存目录（存放按需拉取的第三方包与隔离 venv，不含用户源码）；
    // 若默认目录不可写（如只读 HOME），不硬失败，由调用方回退到独占 workdir/.uv-cache
    if let Some(uv_cache) = resolve_uv_cache_dir() {
        match ensure_dir_exists(&uv_cache) {
            Ok(()) => {
                let real_cache = std::fs::canonicalize(&uv_cache).unwrap_or(uv_cache);
                push_unique(&mut rw_paths, real_cache);
            }
            Err(e) => {
                warn!("创建 uv 缓存目录失败，将在独占工作目录内回退: {e:#}");
            }
        }
    }

    // uv 托管 Python 工具链目录（可选，系统 python3 可用时允许不存在）
    if let Some(uv_data) = resolve_uv_data_dir() {
        match ensure_dir_exists(&uv_data) {
            Ok(()) => {
                let real_data = std::fs::canonicalize(&uv_data).unwrap_or(uv_data);
                push_unique(&mut rw_paths, real_data);
            }
            Err(e) => {
                warn!("创建 uv 数据目录失败，跳过白名单注册: {e:#}");
            }
        }
    }

    for dev in SYSTEM_RW_DEVICES {
        let p = Path::new(dev);
        if p.exists() {
            push_unique(&mut rw_paths, p.to_path_buf());
        }
    }

    Ok(LandlockSpec {
        mode,
        ro_paths,
        rw_paths,
        program: uv_program.into_os_string(),
        args: uv_args,
    })
}

/// 为 Python (`uv run -s`) 构造已应用环境清洗、独占工作目录和（按平台/模式）Landlock 封装的 `tokio::process::Command`
pub fn build_sandboxed_python_command(
    script_path: &Path,
    workdir: &Path,
    uv_args: Vec<OsString>,
) -> Result<Command> {
    let mode = SandboxMode::from_env()?;

    let should_wrap = match mode {
        SandboxMode::Off => false,
        SandboxMode::Enforce => true,
        SandboxMode::Auto => cfg!(target_os = "linux"),
    };

    if !should_wrap {
        let mut cmd = Command::new("uv");
        cmd.args(&uv_args).current_dir(workdir);
        apply_sanitized_env(&mut cmd, workdir);
        return Ok(cmd);
    }

    let Some(helper_bin) = resolve_helper_binary() else {
        if mode == SandboxMode::Enforce {
            bail!(
                "MCP_SANDBOX_MODE=enforce，但当前进程未注册 --landlock-exec 入口且未设置 {SANDBOX_HELPER_BIN_ENV}"
            );
        }
        warn!(
            "当前进程未注册 --landlock-exec 入口（例如库单元测试），按 auto 模式直接调用 uv（可设置 {SANDBOX_HELPER_BIN_ENV} 启用 Landlock）"
        );
        let mut cmd = Command::new("uv");
        cmd.args(&uv_args).current_dir(workdir);
        apply_sanitized_env(&mut cmd, workdir);
        return Ok(cmd);
    };

    let spec = build_python_landlock_spec(script_path, workdir, uv_args, mode)?;
    debug!(
        "Python Landlock 封装: helper={}, mode={}, ro={}, rw={}",
        helper_bin.display(),
        mode.as_str(),
        spec.ro_paths.len(),
        spec.rw_paths.len()
    );

    let mut cmd = Command::new(&helper_bin);
    cmd.args(spec.to_helper_args()).current_dir(workdir);
    apply_sanitized_env(&mut cmd, workdir);
    // 若默认 uv 缓存目录未能创建（如只读 HOME），显式指向独占工作目录内的子目录
    let default_cache_ready = resolve_uv_cache_dir().is_some_and(|dir| dir.is_dir());
    if !default_cache_ready {
        cmd.env("UV_CACHE_DIR", workdir.join(".uv-cache"));
    }
    Ok(cmd)
}

fn push_unique(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.iter().any(|existing| existing == &path) {
        list.push(path);
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn resolve_uv_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("UV_CACHE_DIR") {
        return Some(dir);
    }
    if let Some(xdg) = env_path("XDG_CACHE_HOME") {
        return Some(xdg.join("uv"));
    }
    env_path("HOME").map(|home| home.join(".cache").join("uv"))
}

fn resolve_uv_data_dir() -> Option<PathBuf> {
    if let Some(dir) = env_path("UV_PYTHON_INSTALL_DIR") {
        return Some(dir);
    }
    if let Some(xdg) = env_path("XDG_DATA_HOME") {
        return Some(xdg.join("uv"));
    }
    env_path("HOME").map(|home| home.join(".local").join("share").join("uv"))
}

fn ensure_dir_exists(dir: &Path) -> Result<()> {
    if !dir.exists() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("创建沙箱白名单目录失败: {}", dir.display()))?;
    }
    Ok(())
}

fn resolve_program_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn apply_landlock_and_exec(spec: &LandlockSpec) -> Result<()> {
    apply_platform_landlock(spec)?;
    exec_target_command(spec)
}

#[cfg(target_os = "linux")]
fn apply_platform_landlock(spec: &LandlockSpec) -> Result<()> {
    if spec.mode == SandboxMode::Off {
        return Ok(());
    }

    use landlock::{
        ABI, Access, AccessFs, BitFlags, PathBeneath, PathFd, Ruleset, RulesetAttr, RulesetCreated,
        RulesetCreatedAttr, RulesetStatus,
    };

    // ABI::V3 覆盖全部文件系统操作（读/写/执行/列目录/建删/重命名 Refer/截断 Truncate），
    // 默认 BestEffort 模式在低版本内核（5.13~6.1）自动向下兼容，4.19 返回 NotEnforced。
    let abi = ABI::V3;
    let dir_ro = AccessFs::from_read(abi);
    let dir_rw = AccessFs::from_all(abi);
    let file_ro: BitFlags<AccessFs> = AccessFs::Execute | AccessFs::ReadFile;
    let file_rw: BitFlags<AccessFs> =
        AccessFs::Execute | AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::Truncate;

    let mut ruleset = Ruleset::default()
        .handle_access(dir_rw)
        .context("构造 Landlock Ruleset 失败")?
        .create()
        .context("创建 Landlock Ruleset 失败")?;

    let add_path_rule = |rs: RulesetCreated,
                         path: &Path,
                         dir_access: BitFlags<AccessFs>,
                         file_access: BitFlags<AccessFs>|
     -> Result<RulesetCreated> {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(rs),
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("读取 Landlock 白名单路径元数据失败: {}", path.display())
                });
            }
        };
        let access = if meta.is_dir() {
            dir_access
        } else {
            file_access
        };
        let fd = PathFd::new(path)
            .with_context(|| format!("打开 Landlock 白名单路径失败: {}", path.display()))?;
        rs.add_rule(PathBeneath::new(fd, access))
            .with_context(|| format!("添加 Landlock 路径规则失败: {}", path.display()))
    };

    for path in &spec.ro_paths {
        ruleset = add_path_rule(ruleset, path, dir_ro, file_ro)?;
    }
    for path in &spec.rw_paths {
        ruleset = add_path_rule(ruleset, path, dir_rw, file_rw)?;
    }

    let status = ruleset
        .restrict_self()
        .context("调用 Landlock restrict_self 失败")?;

    match status.ruleset {
        RulesetStatus::FullyEnforced | RulesetStatus::PartiallyEnforced => Ok(()),
        RulesetStatus::NotEnforced => match spec.mode {
            SandboxMode::Enforce => bail!(
                "MCP_SANDBOX_MODE=enforce，但当前 Linux 内核不支持 Landlock (NotEnforced)，拒绝执行不可信脚本"
            ),
            SandboxMode::Auto => {
                eprintln!(
                    "[mcp-proxy sandbox] WARN: 当前 Linux 内核不支持 Landlock (NotEnforced)，按 auto 模式降级执行"
                );
                Ok(())
            }
            SandboxMode::Off => Ok(()),
        },
    }
}

#[cfg(not(target_os = "linux"))]
fn apply_platform_landlock(spec: &LandlockSpec) -> Result<()> {
    match spec.mode {
        SandboxMode::Enforce => bail!(
            "MCP_SANDBOX_MODE=enforce 仅在支持 Landlock 的 Linux 平台生效，当前非 Linux 平台拒绝执行"
        ),
        SandboxMode::Auto | SandboxMode::Off => Ok(()),
    }
}

#[cfg(unix)]
fn exec_target_command(spec: &LandlockSpec) -> Result<()> {
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&spec.program)
        .args(&spec.args)
        .exec();
    Err(err).with_context(|| {
        format!(
            "Landlock 自执行替换目标进程失败: {}",
            spec.program.to_string_lossy()
        )
    })
}

#[cfg(not(unix))]
fn exec_target_command(spec: &LandlockSpec) -> Result<()> {
    let status = std::process::Command::new(&spec.program)
        .args(&spec.args)
        .status()
        .with_context(|| format!("执行目标进程失败: {}", spec.program.to_string_lossy()))?;
    std::process::exit(status.code().unwrap_or(1));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sandbox_mode_parse_accepts_valid_and_rejects_typo() {
        assert_eq!(SandboxMode::parse("").unwrap(), SandboxMode::Auto);
        assert_eq!(SandboxMode::parse("AUTO").unwrap(), SandboxMode::Auto);
        assert_eq!(SandboxMode::parse("enforce").unwrap(), SandboxMode::Enforce);
        assert_eq!(SandboxMode::parse("strict").unwrap(), SandboxMode::Enforce);
        assert_eq!(SandboxMode::parse("off").unwrap(), SandboxMode::Off);
        assert_eq!(SandboxMode::parse("disabled").unwrap(), SandboxMode::Off);
        assert!(SandboxMode::parse("enfoce").is_err());
    }

    #[test]
    fn landlock_spec_roundtrip_and_non_exec_passthrough() {
        let normal = vec![OsString::from("mcp-proxy"), OsString::from("--help")];
        assert!(LandlockSpec::parse_argv(normal).unwrap().is_none());

        let spec = LandlockSpec {
            mode: SandboxMode::Enforce,
            ro_paths: vec![PathBuf::from("/usr"), PathBuf::from("/tmp/code_cache/a.py")],
            rw_paths: vec![PathBuf::from("/tmp/mcp-py-exec-123")],
            program: OsString::from("/root/.local/bin/uv"),
            args: vec![
                OsString::from("run"),
                OsString::from("-s"),
                OsString::from("/tmp/code_cache/a.py"),
            ],
        };

        let mut argv = vec![OsString::from("/app/mcp-proxy")];
        argv.extend(spec.to_helper_args());
        let parsed = LandlockSpec::parse_argv(argv).unwrap().unwrap();
        assert_eq!(parsed, spec);
    }

    #[test]
    fn landlock_spec_rejects_malformed_args() {
        let missing_sep = vec![
            OsString::from("mcp-proxy"),
            OsString::from(LANDLOCK_EXEC_FLAG),
            OsString::from("--ro"),
            OsString::from("/usr"),
        ];
        assert!(LandlockSpec::parse_argv(missing_sep).is_err());

        let missing_prog = vec![
            OsString::from("mcp-proxy"),
            OsString::from(LANDLOCK_EXEC_FLAG),
            OsString::from("--"),
        ];
        assert!(LandlockSpec::parse_argv(missing_prog).is_err());

        let bad_flag = vec![
            OsString::from("mcp-proxy"),
            OsString::from(LANDLOCK_EXEC_FLAG),
            OsString::from("--unknown"),
            OsString::from("--"),
            OsString::from("uv"),
        ];
        assert!(LandlockSpec::parse_argv(bad_flag).is_err());
    }

    #[test]
    fn python_landlock_spec_excludes_sensitive_dirs_and_code_cache_dir() {
        let cache_dir = tempfile::tempdir().unwrap();
        let script_file = cache_dir.path().join("only_this_script.py");
        let other_script = cache_dir.path().join("other_tenant.py");
        std::fs::write(&script_file, "def handler(a): return a\n").unwrap();
        std::fs::write(&other_script, "SECRET = 'tenant-b'\n").unwrap();

        let workdir = tempfile::tempdir().unwrap();
        let spec = build_python_landlock_spec(
            &script_file,
            workdir.path(),
            vec![OsString::from("run"), OsString::from("-s")],
            SandboxMode::Auto,
        )
        .unwrap();

        let canonical_script = std::fs::canonicalize(&script_file).unwrap();
        let canonical_cache_dir = std::fs::canonicalize(cache_dir.path()).unwrap();
        let canonical_other = std::fs::canonicalize(&other_script).unwrap();
        let canonical_workdir = std::fs::canonicalize(workdir.path()).unwrap();

        assert!(spec.ro_paths.contains(&canonical_script));
        assert!(!spec.ro_paths.contains(&canonical_cache_dir));
        assert!(!spec.ro_paths.contains(&canonical_other));
        assert!(!spec.rw_paths.contains(&canonical_cache_dir));
        assert!(spec.rw_paths.contains(&canonical_workdir));

        for forbidden in [
            Path::new("/app"),
            Path::new("/app/logs"),
            Path::new("/app/config.yml"),
            Path::new("/tmp"),
            Path::new("/tmp/code_cache"),
            Path::new("/root"),
            Path::new("/var"),
        ] {
            assert!(
                !spec.ro_paths.iter().any(|p| p == forbidden),
                "ro_paths 不应包含敏感路径: {}",
                forbidden.display()
            );
            assert!(
                !spec.rw_paths.iter().any(|p| p == forbidden),
                "rw_paths 不应包含敏感路径: {}",
                forbidden.display()
            );
        }
    }
}
