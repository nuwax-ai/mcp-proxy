//! Landlock 生效程度的启动期实测（`<self> --landlock-probe`）。
//!
//! `auto` 模式下内核不支持 Landlock 时，降级告警只打在执行脚本的子进程 stderr 上，父进程只在 DEBUG
//! 级别记录子进程输出，线上 `RUST_LOG=info` 看不到。这里在服务启动后拉起一次
//! `<self> --landlock-probe --mode <mode>`（多线程启动前单线程施加空规则、以退出码报告生效程度），
//! 由父进程把结论记进自己的日志。

use super::{
    Enforcement, LandlockSpec, SANDBOX_HELPER_BIN_ENV, SandboxMode, resolve_helper_binary,
    restrict_self, wraps_with_landlock,
};
use anyhow::{Result, anyhow, bail};
use log::{Level, error, info, warn};
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// 内部实测标志（必须在 argv[1]，与 `--landlock-exec` 一样在多线程运行时启动前处理）
pub const LANDLOCK_PROBE_FLAG: &str = "--landlock-probe";

/// 实测退出码：父进程只看退出码，不解析子进程输出
pub const PROBE_EXIT_FULLY_ENFORCED: i32 = 0;
pub const PROBE_EXIT_PARTIALLY_ENFORCED: i32 = 10;
pub const PROBE_EXIT_NOT_ENFORCED: i32 = 11;
/// 施加规则本身报错（规则构造/系统调用失败；非 Linux 平台上的 `enforce` 也走这里）
pub const PROBE_EXIT_ERROR: i32 = 12;

/// 实测子进程超时（秒）：只为一行启动日志，超时不能拖住服务
const PROBE_TIMEOUT_SECS: u64 = 5;

/// 写进日志的细节最多保留的字符数（子进程 stderr 可能很长）
const MAX_DETAIL_CHARS: usize = 200;

/// `argv`（含 argv[0]）是否为一次 `--landlock-probe` 调用
pub fn is_probe_invocation(argv: &[OsString]) -> bool {
    argv.get(1)
        .is_some_and(|arg| arg == OsStr::new(LANDLOCK_PROBE_FLAG))
}

/// 实测子进程入口：按 `--landlock-probe [--mode <m>]` 对空规则集调用 restrict_self，
/// 返回退出码；出错时把原因打到 stderr 并返回 [`PROBE_EXIT_ERROR`]。
pub fn run_probe() -> i32 {
    match probe_exit_code() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("[mcp-proxy sandbox] Landlock 实测失败: {e:#}");
            PROBE_EXIT_ERROR
        }
    }
}

fn probe_exit_code() -> Result<i32> {
    // argv[0] 是自身路径、argv[1] 是 --landlock-probe 标志，剩下的交给 parse_probe_mode
    let mode = parse_probe_mode(std::env::args_os().skip(2))?;
    let spec = LandlockSpec {
        mode,
        ro_paths: Vec::new(),
        rw_paths: Vec::new(),
        program: OsString::new(),
        args: Vec::new(),
    };
    Ok(exit_code_for(restrict_self(&spec)?))
}

fn exit_code_for(enforcement: Enforcement) -> i32 {
    match enforcement {
        Enforcement::FullyEnforced => PROBE_EXIT_FULLY_ENFORCED,
        Enforcement::PartiallyEnforced => PROBE_EXIT_PARTIALLY_ENFORCED,
        Enforcement::NotEnforced => PROBE_EXIT_NOT_ENFORCED,
    }
}

fn parse_probe_mode(mut args: impl Iterator<Item = OsString>) -> Result<SandboxMode> {
    let mut mode = SandboxMode::Auto;
    while let Some(arg) = args.next() {
        if arg != OsStr::new("--mode") {
            bail!(
                "未知的 {LANDLOCK_PROBE_FLAG} 参数: {}",
                arg.to_string_lossy()
            );
        }
        let raw = args
            .next()
            .ok_or_else(|| anyhow!("{LANDLOCK_PROBE_FLAG} 的 --mode 缺少参数值"))?;
        let raw = raw
            .to_str()
            .ok_or_else(|| anyhow!("--mode 参数包含非法 UTF-8"))?;
        mode = SandboxMode::parse(raw)?;
    }
    Ok(mode)
}

/// 一次实测的结论
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// 请求限制的文件系统访问全部受限
    FullyEnforced,
    /// 内核版本较低，只限制了其支持的访问类型
    PartiallyEnforced,
    /// 完全没有生效（内核不支持 Landlock）
    NotEnforced,
    /// 施加规则时报错（规则构造/系统调用失败，或非 Linux 上 `enforce`）
    Failed,
    /// 无法实测：进程未注册自执行入口且未设置 `MCP_SANDBOX_HELPER_BIN`
    NoHelper,
    /// 子进程无法启动、超时、被信号终止或退出码无法识别
    Unknown,
    /// 该模式下本来就不做 Landlock，无需实测
    NotApplicable,
}

/// 实测结果；`detail` 只在 Failed/Unknown 时可能非空，供排查
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub outcome: ProbeOutcome,
    pub detail: String,
}

impl ProbeResult {
    fn plain(outcome: ProbeOutcome) -> Self {
        Self {
            outcome,
            detail: String::new(),
        }
    }
}

/// 拉起 `<helper> --landlock-probe --mode <mode>` 实测，不改变本进程的 Landlock 状态
pub async fn probe(helper: &Path, mode: SandboxMode) -> ProbeResult {
    let mut cmd = Command::new(helper);
    cmd.arg(LANDLOCK_PROBE_FLAG)
        .arg("--mode")
        .arg(mode.as_str())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output =
        match tokio::time::timeout(Duration::from_secs(PROBE_TIMEOUT_SECS), cmd.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) => {
                return ProbeResult {
                    outcome: ProbeOutcome::Unknown,
                    detail: format!("无法启动实测子进程 {}: {e}", helper.display()),
                };
            }
            Err(_) => {
                return ProbeResult {
                    outcome: ProbeOutcome::Unknown,
                    detail: format!("实测子进程超过 {PROBE_TIMEOUT_SECS} 秒未退出"),
                };
            }
        };
    probe_result_from_exit(
        output.status.code(),
        &String::from_utf8_lossy(&output.stderr),
    )
}

fn probe_result_from_exit(exit_code: Option<i32>, stderr: &str) -> ProbeResult {
    let detail = last_line(stderr);
    match exit_code {
        Some(PROBE_EXIT_FULLY_ENFORCED) => ProbeResult::plain(ProbeOutcome::FullyEnforced),
        Some(PROBE_EXIT_PARTIALLY_ENFORCED) => ProbeResult::plain(ProbeOutcome::PartiallyEnforced),
        Some(PROBE_EXIT_NOT_ENFORCED) => ProbeResult::plain(ProbeOutcome::NotEnforced),
        Some(PROBE_EXIT_ERROR) => ProbeResult {
            outcome: ProbeOutcome::Failed,
            detail,
        },
        Some(code) => ProbeResult {
            outcome: ProbeOutcome::Unknown,
            detail: with_detail(&format!("实测子进程退出码 {code}"), &detail),
        },
        None => ProbeResult {
            outcome: ProbeOutcome::Unknown,
            detail: with_detail("实测子进程被信号终止", &detail),
        },
    }
}

fn with_detail(head: &str, detail: &str) -> String {
    if detail.is_empty() {
        head.to_string()
    } else {
        format!("{head}: {detail}")
    }
}

fn last_line(stderr: &str) -> String {
    stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().chars().take(MAX_DETAIL_CHARS).collect())
        .unwrap_or_default()
}

/// 把实测结论映射成一条启动日志（级别 + 文案）
pub fn startup_log(mode: SandboxMode, result: &ProbeResult) -> (Level, String) {
    let mode_text = mode.as_str();
    match result.outcome {
        ProbeOutcome::NotApplicable => (Level::Info, not_applicable_message(mode)),
        ProbeOutcome::FullyEnforced => (
            Level::Info,
            format!("Landlock 沙箱已启用（MCP_SANDBOX_MODE={mode_text}，内核实测：完全生效）"),
        ),
        ProbeOutcome::PartiallyEnforced => (
            Level::Info,
            format!(
                "Landlock 沙箱已启用（MCP_SANDBOX_MODE={mode_text}，内核实测：部分生效，低版本内核只限制其支持的文件访问）"
            ),
        ),
        ProbeOutcome::NotEnforced => match mode {
            SandboxMode::Enforce => (
                Level::Error,
                "MCP_SANDBOX_MODE=enforce，但当前内核不支持 Landlock (NotEnforced)，Python 脚本执行将全部失败"
                    .to_string(),
            ),
            _ => (
                Level::Warn,
                format!(
                    "Landlock 沙箱已降级：当前内核不支持 Landlock (NotEnforced)，MCP_SANDBOX_MODE={mode_text} 下 Python 脚本没有文件系统隔离，仍会照常执行"
                ),
            ),
        },
        ProbeOutcome::Failed => {
            let detail = fallback_detail(result, "施加规则报错");
            match mode {
                SandboxMode::Enforce => (
                    Level::Error,
                    format!(
                        "Landlock 实测失败（{detail}），MCP_SANDBOX_MODE=enforce 下 Python 脚本执行将全部失败"
                    ),
                ),
                _ => (
                    Level::Warn,
                    format!(
                        "Landlock 实测失败（{detail}），MCP_SANDBOX_MODE={mode_text} 下 Python 脚本仍会照常执行，运行时再尝试并告警"
                    ),
                ),
            }
        }
        ProbeOutcome::NoHelper => match mode {
            SandboxMode::Enforce => (
                Level::Error,
                format!(
                    "无法实测 Landlock：当前进程未注册 --landlock-exec 入口且未设置 {SANDBOX_HELPER_BIN_ENV}，MCP_SANDBOX_MODE=enforce 下 Python 脚本执行将全部失败"
                ),
            ),
            _ => (
                Level::Warn,
                format!(
                    "无法实测 Landlock：当前进程未注册 --landlock-exec 入口且未设置 {SANDBOX_HELPER_BIN_ENV}，Python 脚本将不经 Landlock 直接执行"
                ),
            ),
        },
        ProbeOutcome::Unknown => {
            let detail = fallback_detail(result, "未知原因");
            match mode {
                SandboxMode::Enforce => (
                    Level::Error,
                    format!(
                        "Landlock 实测未得出结论（{detail}），MCP_SANDBOX_MODE=enforce 下 Python 脚本执行可能全部失败"
                    ),
                ),
                _ => (
                    Level::Warn,
                    format!(
                        "Landlock 实测未得出结论（{detail}），MCP_SANDBOX_MODE={mode_text} 下无法确认 Python 脚本是否受 Landlock 隔离"
                    ),
                ),
            }
        }
    }
}

fn fallback_detail(result: &ProbeResult, fallback: &str) -> String {
    if result.detail.is_empty() {
        fallback.to_string()
    } else {
        result.detail.clone()
    }
}

fn not_applicable_message(mode: SandboxMode) -> String {
    match mode {
        SandboxMode::Off => {
            "Landlock 沙箱已关闭（MCP_SANDBOX_MODE=off），Python 脚本不经 Landlock 限制".to_string()
        }
        _ => format!(
            "Landlock 沙箱未启用：当前平台 {} 不支持 Landlock，MCP_SANDBOX_MODE={} 下 Python 脚本直接执行",
            std::env::consts::OS,
            mode.as_str()
        ),
    }
}

/// 收集实测结论：该模式用不到 Landlock 时直接返回 NotApplicable，不拉起子进程
async fn collect_result(mode: SandboxMode) -> ProbeResult {
    if !wraps_with_landlock(mode) {
        return ProbeResult::plain(ProbeOutcome::NotApplicable);
    }
    let Some(helper) = resolve_helper_binary() else {
        return ProbeResult::plain(ProbeOutcome::NoHelper);
    };
    probe(&helper, mode).await
}

/// 服务启动时调用一次：实测 Landlock 并把结论记进本进程日志。
///
/// 任何失败都只体现为一条日志，不返回错误、不中断启动。
pub async fn log_startup_status() {
    let mode = match SandboxMode::from_env() {
        Ok(mode) => mode,
        Err(e) => {
            error!("{e}");
            return;
        }
    };
    let result = collect_result(mode).await;
    let (level, message) = startup_log(mode, &result);
    match level {
        Level::Error => error!("{message}"),
        Level::Warn => warn!("{message}"),
        _ => info!("{message}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(outcome: ProbeOutcome) -> ProbeResult {
        ProbeResult::plain(outcome)
    }

    #[test]
    fn probe_invocation_only_matches_flag_at_argv1() {
        let argv = |args: &[&str]| args.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_probe_invocation(&argv(&[
            "mcp-proxy",
            LANDLOCK_PROBE_FLAG
        ])));
        assert!(is_probe_invocation(&argv(&[
            "mcp-proxy",
            LANDLOCK_PROBE_FLAG,
            "--mode",
            "auto"
        ])));
        assert!(!is_probe_invocation(&argv(&["mcp-proxy"])));
        assert!(!is_probe_invocation(&argv(&[
            "mcp-proxy",
            "--mode",
            "auto",
            LANDLOCK_PROBE_FLAG
        ])));
        assert!(!is_probe_invocation(&argv(&[
            "mcp-proxy",
            "--landlock-exec"
        ])));
    }

    #[test]
    fn probe_mode_parsing_defaults_to_auto_and_rejects_bad_args() {
        assert_eq!(
            parse_probe_mode(Vec::new().into_iter()).unwrap(),
            SandboxMode::Auto
        );
        assert_eq!(
            parse_probe_mode([OsString::from("--mode"), OsString::from("enforce")].into_iter())
                .unwrap(),
            SandboxMode::Enforce
        );
        assert!(parse_probe_mode([OsString::from("--mode")].into_iter()).is_err());
        assert!(
            parse_probe_mode([OsString::from("--mode"), OsString::from("enfoce")].into_iter())
                .is_err()
        );
        assert!(parse_probe_mode([OsString::from("--bogus")].into_iter()).is_err());
    }

    #[test]
    fn exit_codes_map_to_outcomes() {
        assert_eq!(
            probe_result_from_exit(Some(PROBE_EXIT_FULLY_ENFORCED), "").outcome,
            ProbeOutcome::FullyEnforced
        );
        assert_eq!(
            probe_result_from_exit(Some(PROBE_EXIT_PARTIALLY_ENFORCED), "").outcome,
            ProbeOutcome::PartiallyEnforced
        );
        assert_eq!(
            probe_result_from_exit(Some(PROBE_EXIT_NOT_ENFORCED), "").outcome,
            ProbeOutcome::NotEnforced
        );

        let failed = probe_result_from_exit(Some(PROBE_EXIT_ERROR), "line1\n  boom  \n\n");
        assert_eq!(failed.outcome, ProbeOutcome::Failed);
        assert_eq!(failed.detail, "boom");

        let unknown = probe_result_from_exit(Some(7), "");
        assert_eq!(unknown.outcome, ProbeOutcome::Unknown);
        assert!(unknown.detail.contains('7'), "{}", unknown.detail);

        let signaled = probe_result_from_exit(None, "killed");
        assert_eq!(signaled.outcome, ProbeOutcome::Unknown);
        assert!(signaled.detail.contains("killed"), "{}", signaled.detail);

        let long = "x".repeat(MAX_DETAIL_CHARS + 50);
        assert_eq!(last_line(&long).chars().count(), MAX_DETAIL_CHARS);
    }

    #[test]
    fn degraded_auto_warns_and_enforce_errors() {
        let (level, msg) = startup_log(SandboxMode::Auto, &result(ProbeOutcome::NotEnforced));
        assert_eq!(level, Level::Warn);
        assert!(
            msg.contains("Landlock") && msg.contains("NotEnforced"),
            "{msg}"
        );

        let (level, msg) = startup_log(SandboxMode::Enforce, &result(ProbeOutcome::NotEnforced));
        assert_eq!(level, Level::Error);
        assert!(msg.contains("enforce"), "{msg}");

        for mode in [SandboxMode::Auto, SandboxMode::Enforce] {
            assert_eq!(
                startup_log(mode, &result(ProbeOutcome::FullyEnforced)).0,
                Level::Info
            );
            assert_eq!(
                startup_log(mode, &result(ProbeOutcome::PartiallyEnforced)).0,
                Level::Info
            );
            let expected_problem = if mode == SandboxMode::Enforce {
                Level::Error
            } else {
                Level::Warn
            };
            for outcome in [
                ProbeOutcome::Failed,
                ProbeOutcome::NoHelper,
                ProbeOutcome::Unknown,
            ] {
                assert_eq!(startup_log(mode, &result(outcome)).0, expected_problem);
            }
        }

        let with_detail = ProbeResult {
            outcome: ProbeOutcome::Failed,
            detail: "Permission denied".to_string(),
        };
        let (_, msg) = startup_log(SandboxMode::Auto, &with_detail);
        assert!(msg.contains("Permission denied"), "{msg}");
    }

    #[test]
    fn not_applicable_modes_report_off_or_platform() {
        let (level, msg) = startup_log(SandboxMode::Off, &result(ProbeOutcome::NotApplicable));
        assert_eq!(level, Level::Info);
        assert!(msg.contains("off"), "{msg}");

        if !cfg!(target_os = "linux") {
            let (level, msg) = startup_log(SandboxMode::Auto, &result(ProbeOutcome::NotApplicable));
            assert_eq!(level, Level::Info);
            assert!(msg.contains(std::env::consts::OS), "{msg}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_maps_fake_helper_exit_codes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        let fully = script(
            "fully",
            &format!(
                "[ \"$1\" = {LANDLOCK_PROBE_FLAG} ] && [ \"$2\" = --mode ] && [ \"$3\" = auto ] || exit 99\nexit {PROBE_EXIT_FULLY_ENFORCED}"
            ),
        );
        assert_eq!(
            probe(&fully, SandboxMode::Auto).await.outcome,
            ProbeOutcome::FullyEnforced
        );

        let partial = script("partial", &format!("exit {PROBE_EXIT_PARTIALLY_ENFORCED}"));
        assert_eq!(
            probe(&partial, SandboxMode::Enforce).await.outcome,
            ProbeOutcome::PartiallyEnforced
        );

        let not_enforced = script("not_enforced", &format!("exit {PROBE_EXIT_NOT_ENFORCED}"));
        assert_eq!(
            probe(&not_enforced, SandboxMode::Auto).await.outcome,
            ProbeOutcome::NotEnforced
        );

        let failed = script(
            "failed",
            &format!("echo '规则构造失败' >&2\nexit {PROBE_EXIT_ERROR}"),
        );
        let failure = probe(&failed, SandboxMode::Auto).await;
        assert_eq!(failure.outcome, ProbeOutcome::Failed);
        assert_eq!(failure.detail, "规则构造失败");

        let unknown = script("unknown", "exit 3");
        assert_eq!(
            probe(&unknown, SandboxMode::Auto).await.outcome,
            ProbeOutcome::Unknown
        );

        let missing = dir.path().join("does-not-exist");
        assert_eq!(
            probe(&missing, SandboxMode::Auto).await.outcome,
            ProbeOutcome::Unknown
        );
    }
}
