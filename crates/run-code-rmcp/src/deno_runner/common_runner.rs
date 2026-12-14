use crate::cache::CodeFileCache;
use crate::model::{
    CodeExecutor, CodeScriptExecutionResult, LanguageScript, run_command_with_timeout_and_stdin,
};
use anyhow::{Context, Result};
use log::{debug, error, info};
use serde_json::Value;
use tokio::process::Command;

/// 通用的 Deno 脚本执行逻辑，供 JS/TS Runner 复用
pub async fn run_deno_script_with_params<F>(
    code: &str,
    params: Option<Value>,
    timeout_seconds: Option<u64>,
    lang: LanguageScript,
    prepare_code_fn: F,
) -> Result<CodeScriptExecutionResult>
where
    F: Fn(&str, bool) -> String,
{
    debug!("开始执行{lang:?}脚本...,执行参数: {params:?}");

    let hash = CodeFileCache::obtain_code_hash(code);
    let cache_exist = CodeFileCache::check_code_file_cache_exisht(&hash, &lang).await;

    let run_code_script_file_tuple = if cache_exist {
        let cache_code = CodeFileCache::get_code_file_cache(&hash, &lang).await;
        debug!("从缓存中读取代码:hash值 {:?}", hash);
        cache_code?
    } else {
        let wrapped_code = prepare_code_fn(code, true);
        CodeFileCache::save_code_file_cache(&hash, &wrapped_code, &lang).await?;
        let code_script_file_tuple = CodeFileCache::get_code_file_cache(&hash, &lang).await?;
        debug!("创建脚本缓存:hash值 {:?}", hash);
        code_script_file_tuple
    };

    let temp_path = run_code_script_file_tuple.1;

    // 每次执行独占工作目录 / TMPDIR，退出即自动清理，隔离默认 cwd (/app)
    let exec_workdir = tempfile::Builder::new()
        .prefix("mcp-deno-exec-")
        .tempdir()
        .context("创建 Deno 独占临时工作目录失败")?;

    let mut execute_command = Command::new("deno");
    crate::sandbox::apply_sanitized_env(&mut execute_command, exec_workdir.path());
    execute_command
        .current_dir(exec_workdir.path())
        .arg("run")
        .arg("--allow-net")
        // 敏感环境变量已由 apply_sanitized_env(env_clear+白名单) 在进程级剥离；
        // 保留 --allow-env 以兼容 npm:axios/debug 等调用 Object.keys(process.env) 的第三方包
        .arg("--allow-env")
        .arg(format!("--allow-read={}", temp_path.display()))
        .arg("--no-check")
        .arg("--v8-flags=--max-heap-size=512")
        .arg(&temp_path)
        .env("INPUT_JSON_FROM_STDIN", "1")
        .kill_on_drop(true);

    // 统一通过 stdin 管道传递参数，不在文件系统落盘
    let stdin_payload = match params.as_ref() {
        Some(value) => serde_json::to_vec(value).context("序列化 Deno 输入参数失败")?,
        None => b"{}".to_vec(),
    };

    debug!("Deno命令[{:?}]: {:?}", lang, execute_command);
    info!("执行命令: {:?}", execute_command);

    // 进程组执行 + 超时组杀
    let output = match run_command_with_timeout_and_stdin(
        execute_command,
        timeout_seconds,
        Some(stdin_payload),
    )
    .await
    {
        Ok(output) => output,
        Err(e) => {
            error!("Deno命令执行失败 [{lang:?}]: {e:?}");
            return Err(e.into());
        }
    };
    debug!("标准输出:\n{}", String::from_utf8_lossy(&output.stdout));
    debug!("错误输出:\n{}", String::from_utf8_lossy(&output.stderr));

    CodeExecutor::parse_execution_output(&output.stdout, &output.stderr).await
}
