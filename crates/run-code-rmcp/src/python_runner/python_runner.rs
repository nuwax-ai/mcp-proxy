// 通过 uv 准备隔离依赖环境，并在沙箱内直接执行解析出的 Python 解释器
use crate::{
    cache::CodeFileCache,
    model::{
        CodeExecutor, CodeScriptExecutionResult, LanguageScript, RunCode, run_command_with_timeout,
        run_command_with_timeout_and_stdin,
    },
    python_runner::parse_import,
    sandbox::{build_sandboxed_python_command, resolve_program_in_path},
};
use anyhow::{Context, Result, bail};
use log::{debug, error, info, warn};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tokio::process::Command;

#[derive(Default)]
pub struct PythonRunner;

// 定义国内 python 加速地址
const PYTHON_ACCELERATION_ADDRESS: &str = "https://mirrors.aliyun.com/pypi/simple";

/// uv 辅助查询（`uv python find` / `uv cache dir`）的超时秒数
const UV_QUERY_TIMEOUT_SECS: u64 = 30;

/// PEP 723 元数据块起始标记（`uv add --script` 写入脚本头部）
const PEP723_SCRIPT_MARKER: &str = "# /// script";

/// `uv cache dir` 的进程内缓存（缓存目录在进程生命周期内不变）
static UV_CACHE_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();

impl RunCode for PythonRunner {
    async fn run_with_params(
        &self,
        code: &str,
        params: Option<serde_json::Value>,
        timeout_seconds: Option<u64>,
    ) -> Result<CodeScriptExecutionResult> {
        debug!("开始执行Python脚本...,执行参数: {params:?}");
        // 根据 code ,获取对应的hash, 对用户脚本代码,使用胶水代码处理后,缓存到文件系统里,下次使用如果hash相同,直接使用
        let hash = CodeFileCache::obtain_code_hash(code);
        let cache_exist =
            CodeFileCache::check_code_file_cache_exisht(&hash, &LanguageScript::Python).await;

        let run_code_script_file_tuple = if cache_exist {
            // 从缓存中读取代码
            let cache_code =
                CodeFileCache::get_code_file_cache(&hash, &LanguageScript::Python).await;
            debug!("从缓存中读取代码:hash值 {:?}", hash);
            cache_code?
        } else {
            // 分析用户python代码依赖
            let dependencies = parse_import(code)?;
            // 准备Python代码，添加日志捕获和handler函数执行逻辑
            let wrapped_code = self.prepare_python_code(code, true);
            // 缓存代码
            CodeFileCache::save_code_file_cache(&hash, &wrapped_code, &LanguageScript::Python)
                .await?;

            //保存后，获取文件
            let code_script_file_tuple =
                CodeFileCache::get_code_file_cache(&hash, &LanguageScript::Python).await?;
            let run_code_script_file_path = code_script_file_tuple.1.clone();
            // 按照 uv命令的规范,添加用户脚本所需的依赖
            // uv add --script example.py 'requests<3' 'rich'  这是添加依赖的参考命令,dependencies 是解析出来的依赖列表

            if !dependencies.is_empty() {
                // 执行添加依赖命令（仅解析并写入 PEP 723 元数据，不执行任何用户代码）
                info!("正在添加依赖: {dependencies:?}");
                let mut cmd = Command::new("uv");
                cmd.arg("add")
                    .arg("--script")
                    .arg(&run_code_script_file_path);
                //添加 python加速地址
                cmd.arg("--default-index").arg(PYTHON_ACCELERATION_ADDRESS);

                // 为每个依赖添加一个参数
                for dep in &dependencies {
                    cmd.arg(dep);
                }

                // 打印 cmd 命令,可以直接复制执行的命令字符串
                let cmd_str = format!("{cmd:?}");
                info!("uv命令字符串: {cmd_str}");

                let cmd_output = match run_command_with_timeout(cmd, timeout_seconds).await {
                    Ok(output) => output,
                    Err(e) => {
                        error!("安装Python依赖失败: {e:?}");
                        error!("失败的命令: {cmd_str}");
                        return Err(e).context("Failed to add dependencies with uv");
                    }
                };

                let stdout = String::from_utf8_lossy(&cmd_output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&cmd_output.stderr).to_string();
                info!("添加依赖结果 - stdout: {stdout}");
                info!("添加依赖结果 - stderr: {stderr}");

                if !cmd_output.status.success() {
                    warn!("添加依赖失败，状态码: {}", cmd_output.status);
                }
            }
            debug!("创建脚本缓存:hash值 {:?}", hash);
            code_script_file_tuple
        };

        let temp_path = run_code_script_file_tuple.1;

        // 在受信任的父进程中定位解释器（依赖环境缺失时先同步），沙箱内不再经过 uv
        let python_program = resolve_script_python(&temp_path, timeout_seconds).await?;

        // 每次执行独占工作目录 / TMPDIR，退出（成功/失败/超时）即由 Drop 自动清理
        let exec_workdir = tempfile::Builder::new()
            .prefix("mcp-py-exec-")
            .tempdir()
            .context("创建 Python 独占临时工作目录失败")?;

        // -B 禁止向共享的只读依赖目录写入 .pyc；Landlock 下共享 uv 缓存/托管 Python/预热 venv 均为只读
        let python_args = vec![OsString::from("-B"), temp_path.as_os_str().to_os_string()];
        let mut execute_command = build_sandboxed_python_command(
            &temp_path,
            exec_workdir.path(),
            &python_program,
            python_args,
        )?;
        execute_command
            .env("INPUT_JSON_FROM_STDIN", "1")
            .kill_on_drop(true);

        // 统一通过 stdin 管道传递参数，避免含敏感字段的参数文件落盘到 /tmp
        let stdin_payload = match params.as_ref() {
            Some(value) => serde_json::to_vec(value).context("序列化 Python 输入参数失败")?,
            None => b"{}".to_vec(),
        };

        info!("执行命令: {:?}", execute_command);

        // 进程组执行 + 超时组杀（覆盖脚本派生的孙进程）
        let output = match run_command_with_timeout_and_stdin(
            execute_command,
            timeout_seconds,
            Some(stdin_payload),
        )
        .await
        {
            Ok(output) => output,
            Err(e) => {
                error!("Python命令执行失败: {e:?}");
                return Err(e.into());
            }
        };
        // 调试输出
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        debug!("Python stdout: {stdout}");
        debug!("Python stderr: {stderr}");

        // 解析输出
        CodeExecutor::parse_execution_output(&output.stdout, &output.stderr).await
    }
}

impl PythonRunner {
    /// 准备Python代码，添加日志捕获和handler函数执行逻辑
    fn prepare_python_code(&self, code: &str, show_logs: bool) -> String {
        let show_logs_value = if show_logs { "True" } else { "False" };

        let template = include_str!("../templates/python_template.py");

        template
            .replace("{{USER_CODE}}", code)
            .replace("{{SHOW_LOGS}}", show_logs_value)
    }
}

/// 缓存脚本头部是否带 PEP 723 依赖元数据（由 `uv add --script` 写入）
async fn has_pep723_metadata(script_path: &Path) -> bool {
    let Ok(content) = tokio::fs::read_to_string(script_path).await else {
        return false;
    };
    content
        .lines()
        .take(40)
        .any(|line| line.trim() == PEP723_SCRIPT_MARKER)
}

/// 运行 `uv <args>` 并返回 stdout 中最后一行“已存在的绝对路径”。
/// uv 日志输出到 stderr；为防 `RUST_LOG` 调试日志混入 stdout，先移除该变量并逐行校验。
async fn run_uv_path_output(args: &[&OsStr]) -> Option<PathBuf> {
    let mut cmd = Command::new("uv");
    cmd.args(args).env_remove("RUST_LOG");
    let output = run_command_with_timeout(cmd, Some(UV_QUERY_TIMEOUT_SECS))
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| Path::new(line).is_absolute())
        .map(PathBuf::from)
        .find(|path| path.exists())
}

/// `uv cache dir`（uv 自身的权威口径，跨平台一致），进程内只解析一次
async fn uv_cache_dir() -> Option<PathBuf> {
    if let Some(cached) = UV_CACHE_DIR.get() {
        return cached.clone();
    }
    let resolved = run_uv_path_output(&[OsStr::new("cache"), OsStr::new("dir")])
        .await
        .filter(|dir| dir.is_dir());
    let _ = UV_CACHE_DIR.set(resolved.clone());
    resolved
}

/// 解释器是否位于 uv 缓存内的脚本专属隔离环境（带 `pyvenv.cfg` 的 venv）。
/// 环境尚未物化时 `uv python find --script` 会回退到默认解释器（如 `/.venv`），必须据此识别。
fn is_script_env_python(python_path: &Path, uv_cache: Option<&Path>) -> bool {
    let Some(venv_root) = python_path.parent().and_then(Path::parent) else {
        return false;
    };
    if !venv_root.join("pyvenv.cfg").is_file() {
        return false;
    }
    let Some(uv_cache) = uv_cache else {
        return false;
    };
    let real_cache = std::fs::canonicalize(uv_cache).unwrap_or_else(|_| uv_cache.to_path_buf());
    let real_venv = std::fs::canonicalize(venv_root).unwrap_or_else(|_| venv_root.to_path_buf());
    real_venv.starts_with(&real_cache)
}

/// 在受信任父进程执行 `uv sync --script`，物化脚本专属隔离 venv（只安装依赖，不执行用户代码）
async fn sync_script_env(script_path: &Path, timeout_seconds: Option<u64>) -> Result<()> {
    let mut cmd = Command::new("uv");
    cmd.arg("sync")
        .arg("--script")
        .arg(script_path)
        .arg("--default-index")
        .arg(PYTHON_ACCELERATION_ADDRESS)
        .env_remove("RUST_LOG");
    let cmd_str = format!("{cmd:?}");
    let output = run_command_with_timeout(cmd, timeout_seconds)
        .await
        .with_context(|| format!("uv sync --script 执行失败: {cmd_str}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("uv sync --script 退出码 {}: {stderr}", output.status);
    }
    Ok(())
}

/// 定位带依赖脚本的环境解释器：环境已物化则直接复用，否则先同步再定位
async fn resolve_script_env_python(
    script_path: &Path,
    timeout_seconds: Option<u64>,
) -> Result<PathBuf> {
    let uv_cache = uv_cache_dir().await;
    let find_args = [
        OsStr::new("python"),
        OsStr::new("find"),
        OsStr::new("--script"),
        script_path.as_os_str(),
    ];

    if let Some(py) = run_uv_path_output(&find_args).await
        && is_script_env_python(&py, uv_cache.as_deref())
    {
        return Ok(py);
    }

    // 容器重启、缓存清理或并发首跑后环境缺失：在父进程同步一次
    sync_script_env(script_path, timeout_seconds).await?;

    if let Some(py) = run_uv_path_output(&find_args).await
        && is_script_env_python(&py, uv_cache.as_deref())
    {
        return Ok(py);
    }
    bail!(
        "uv sync 完成后仍无法定位脚本隔离环境解释器: {}",
        script_path.display()
    )
}

/// 为目标脚本解析要直接执行的 Python 解释器：
/// - 带 PEP 723 依赖：uv 缓存内的脚本专属隔离 venv 解释器；
/// - 无依赖：与旧流程 `uv run -s` 同口径，由 uv 在服务工作目录解析默认解释器
///   （通常是预热了常用依赖的 `/app/.venv`），最后回退到 PATH 中的 python3。
async fn resolve_script_python(
    script_path: &Path,
    timeout_seconds: Option<u64>,
) -> Result<PathBuf> {
    if has_pep723_metadata(script_path).await {
        return resolve_script_env_python(script_path, timeout_seconds).await;
    }

    if let Some(py) = run_uv_path_output(&[OsStr::new("python"), OsStr::new("find")]).await {
        return Ok(py);
    }

    resolve_program_in_path("python3")
        .or_else(|| resolve_program_in_path("python"))
        .context("未找到可用的 Python 解释器（uv python find 失败且 PATH 中没有 python3）")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_script(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("script.py");
        std::fs::write(&path, content).expect("写入脚本失败");
        (dir, path)
    }

    #[tokio::test]
    async fn pep723_metadata_detected_only_in_script_header() {
        let (_dir, with_meta) = temp_script("# /// script\n# dependencies = []\n# ///\nprint(1)\n");
        let (_dir, without_meta) =
            temp_script("import sys\n\n\ndef handler(args):\n    return 1\n");
        let (_dir, meta_too_late) = temp_script(
            &(std::iter::repeat_n("# filler\n", 60).collect::<String>() + "# /// script\n"),
        );

        assert!(has_pep723_metadata(&with_meta).await);
        assert!(!has_pep723_metadata(&without_meta).await);
        assert!(!has_pep723_metadata(&meta_too_late).await);
        assert!(!has_pep723_metadata(Path::new("/nonexistent/script.py")).await);
    }

    #[tokio::test]
    async fn script_env_python_must_be_venv_under_uv_cache() {
        let cache = tempfile::tempdir().expect("创建缓存目录失败");
        let env_root = cache.path().join("environments-v2").join("demo-abc");
        let env_python = env_root.join("bin").join("python");
        std::fs::create_dir_all(env_root.join("bin")).expect("创建环境目录失败");
        std::fs::write(env_root.join("pyvenv.cfg"), "home = /usr/bin\n").expect("写 pyvenv 失败");
        std::fs::write(&env_python, "#!/bin/sh\n").expect("写解释器失败");

        let outside = tempfile::tempdir().expect("创建目录失败");
        let outside_python = outside.path().join("bin").join("python");
        std::fs::create_dir_all(outside.path().join("bin")).expect("创建目录失败");
        std::fs::write(outside.path().join("pyvenv.cfg"), "home = /usr/bin\n")
            .expect("写 pyvenv 失败");
        std::fs::write(&outside_python, "#!/bin/sh\n").expect("写解释器失败");

        assert!(is_script_env_python(&env_python, Some(cache.path())));
        // uv 缓存目录未知时无法确认隔离性，必须判否
        assert!(!is_script_env_python(&env_python, None));
        // venv 在 uv 缓存之外（如 /app/.venv、/.venv）不算脚本隔离环境
        assert!(!is_script_env_python(&outside_python, Some(cache.path())));
        // 非 venv 解释器（如 /usr/bin/python3）不算脚本隔离环境
        assert!(!is_script_env_python(
            Path::new("/usr/bin/python3"),
            Some(cache.path())
        ));
    }

    #[tokio::test]
    async fn uv_query_returns_existing_absolute_path() {
        let Some(cache) = uv_cache_dir().await else {
            // 未安装 uv 的开发机：跳过
            return;
        };
        assert!(
            cache.is_dir(),
            "uv cache dir 应为已存在目录: {}",
            cache.display()
        );
        // 进程内缓存生效：再次读取结果一致
        assert_eq!(uv_cache_dir().await.as_deref(), Some(cache.as_path()));

        // 失败命令与无路径输出均返回 None
        assert!(
            run_uv_path_output(&[
                OsStr::new("python"),
                OsStr::new("find"),
                OsStr::new("--definitely-not-a-flag")
            ])
            .await
            .is_none()
        );
    }
}
