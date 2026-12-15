use crate::model::CommandExecutor;
use anyhow::Result;
use log::{info, warn};
use std::path::Path;
use tokio::process::Command;

//定义国内python加速地址: https://mirrors.aliyun.com/pypi/simple
const PYTHON_ACCELERATION_ADDRESS: &str = "https://mirrors.aliyun.com/pypi/simple";

//使用 uv安装 python 3.13，比如： uv python install 3.13
async fn install_python_3_13() -> Result<()> {
    let mut cmd = Command::new("uv");
    cmd.arg("python")
        .arg("install")
        .arg("3.13")
        .kill_on_drop(true);
    match CommandExecutor::with_timeout(cmd.status(), 600).await {
        Ok(Ok(status)) => {
            if !status.success() {
                warn!("安装Python 3.13失败");
                return Err(anyhow::anyhow!("安装Python 3.13失败"));
            }
            info!("安装Python 3.13成功");
            Ok(())
        }
        Ok(Err(e)) => {
            warn!("命令执行失败: {e}");
            Err(anyhow::anyhow!("命令执行失败: {}", e))
        }
        Err(e) => {
            warn!("执行超时或系统错误: {e}");
            Err(anyhow::anyhow!("执行超时或系统错误: {}", e))
        }
    }
}

// 检查 uv 虚拟环境是否存在
async fn check_and_create_uv_venv() -> Result<()> {
    info!("检查 uv 虚拟环境...");

    // 检查 .venv 目录是否存在
    if Path::new(".venv").exists() {
        info!("uv 虚拟环境已存在");
        return Ok(());
    }

    info!("未检测到 uv 虚拟环境，开始创建...");
    let mut cmd = Command::new("uv");
    cmd.arg("venv").kill_on_drop(true);

    match CommandExecutor::with_timeout(cmd.status(), 600).await {
        Ok(Ok(status)) => {
            if !status.success() {
                warn!("创建 uv 虚拟环境失败");
                return Err(anyhow::anyhow!("创建 uv 虚拟环境失败"));
            }
            info!("创建 uv 虚拟环境成功");
            Ok(())
        }
        Ok(Err(e)) => {
            warn!("命令执行失败: {e}");
            Err(anyhow::anyhow!("命令执行失败: {}", e))
        }
        Err(e) => {
            warn!("执行超时或系统错误: {e}");
            Err(anyhow::anyhow!("执行超时或系统错误: {}", e))
        }
    }
}

/// 预热Python环境，安装常用依赖
async fn warm_up_python_env(custom_deps: Option<Vec<String>>) -> Result<()> {
    info!("开始预热Python环境...");

    // 默认Python依赖列表
    let default_deps = [
        "requests",
        "pandas",
        "numpy",
        "matplotlib",
        "scikit-learn",
        "pytest",
        "pydantic",
        "fastapi",
        "uvicorn",
        "sqlalchemy",
        "opencv-python",
        "python-docx",
    ];

    // 使用自定义依赖或默认依赖
    let deps_to_install = if let Some(deps) = custom_deps {
        info!("使用自定义Python依赖列表");
        deps
    } else {
        info!("使用默认Python依赖列表");
        default_deps.iter().map(|&s| s.to_string()).collect()
    };

    let total_deps = deps_to_install.len();
    info!("总共需要预热 {total_deps} 个Python依赖");

    // 使用uv安装依赖
    for (index, dep) in deps_to_install.iter().enumerate() {
        let progress = ((index + 1) as f32 / total_deps as f32 * 100.0) as u32;
        info!("预热进度: {progress}% - 正在安装Python依赖: {dep}");

        let mut cmd = Command::new("uv");
        cmd.arg("pip")
            .arg("install")
            .arg("--default-index")
            .arg(PYTHON_ACCELERATION_ADDRESS)
            .arg(dep)
            .kill_on_drop(true);

        match CommandExecutor::with_timeout(cmd.status(), 600).await {
            Ok(Ok(status)) => {
                if !status.success() {
                    warn!("安装依赖 {dep} 失败");
                }
            }
            Ok(Err(e)) => {
                warn!("命令执行失败: {e} - 依赖: {dep}");
                continue;
            }
            Err(e) => {
                warn!("执行超时或系统错误: {e} - 依赖: {dep}");
                continue;
            }
        }
    }

    info!("Python环境预热完成 (100%)");
    Ok(())
}

/// 默认 npm 包列表
const DEFAULT_NPM_PACKAGES: &[&str] = &[
    "lodash",
    "axios",
    "moment",
    "uuid",
    "express",
    "react",
    "react-dom",
    "typescript",
    "jest",
    "webpack",
];

/// 默认 JSR 包列表：每一项都必须是 jsr.io 上真实存在的导出路径。
/// `@std/testing` 没有 `.` 导出、`@std/encoding/json` 不是有效导出，曾让预热固定失败 2 项。
const DEFAULT_JSR_PACKAGES: &[&str] = &[
    "@std/testing/bdd",
    "@std/http",
    "@std/path",
    "@std/fs",
    "@std/encoding",
];

/// 默认 Node.js 内置模块列表（由 Deno 运行时直接提供，无需下载缓存）
const DEFAULT_NODE_MODULES: &[&str] = &[
    "crypto", "buffer", "fs", "path", "http", "https", "url", "util", "stream", "events",
];

/// WARN 里保留的失败原因最大字符数
const MAX_REASON_CHARS: usize = 300;

/// 从 `deno cache` 的输出里挑一行最像失败原因的文本（stderr 的 `error:` 行优先）
fn cache_failure_reason(stderr: &str, stdout: &str) -> String {
    let pick = |text: &str| -> Option<String> {
        let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
        let first = lines.clone().next();
        let found = lines.find(|line| line.starts_with("error:")).or(first);
        found.map(|line| line.chars().take(MAX_REASON_CHARS).collect())
    };
    pick(stderr)
        .or_else(|| pick(stdout))
        .unwrap_or_else(|| "无输出".to_string())
}

/// 用 `deno cache --reload` 预热一个模块规格；失败时 WARN 带上退出码与 deno 给出的原因
async fn cache_deno_specifier(kind: &str, label: &str, specifier: &str) {
    let mut cmd = Command::new("deno");
    cmd.args(["cache", "--reload", specifier])
        .env("NO_COLOR", "1")
        .kill_on_drop(true);

    match CommandExecutor::with_timeout(cmd.output(), 600).await {
        Ok(Ok(output)) => {
            if output.status.success() {
                return;
            }
            let status = match output.status.code() {
                Some(code) => format!("退出码 {code}"),
                None => "被信号终止".to_string(),
            };
            let reason = cache_failure_reason(
                &String::from_utf8_lossy(&output.stderr),
                &String::from_utf8_lossy(&output.stdout),
            );
            warn!("缓存{kind} {label} 失败（{status}）: {reason}");
        }
        Ok(Err(e)) => warn!("命令执行失败: {e} - {kind}: {label}"),
        Err(e) => warn!("执行超时或系统错误: {e} - {kind}: {label}"),
    }
}

/// 预热JavaScript/TypeScript环境，缓存常用模块
async fn warm_up_js_env(
    custom_npm_packages: Option<Vec<String>>,
    custom_jsr_packages: Option<Vec<String>>,
    custom_node_modules: Option<Vec<String>>,
) -> Result<()> {
    info!("开始预热JavaScript/TypeScript环境...");

    // 使用自定义npm包或默认包
    let npm_packages: Vec<String> = if let Some(packages) = custom_npm_packages {
        info!("使用自定义npm包列表");
        packages
    } else {
        info!("使用默认npm包列表");
        DEFAULT_NPM_PACKAGES
            .iter()
            .map(|&s| s.to_string())
            .collect()
    };

    // 使用自定义JSR包或默认包
    let jsr_packages: Vec<String> = if let Some(packages) = custom_jsr_packages {
        info!("使用自定义JSR包列表");
        packages
    } else {
        info!("使用默认JSR包列表");
        DEFAULT_JSR_PACKAGES
            .iter()
            .map(|&s| s.to_string())
            .collect()
    };

    // 使用自定义Node.js模块或默认模块
    let node_modules: Vec<String> = if let Some(modules) = custom_node_modules {
        info!("使用自定义Node.js模块列表");
        modules
    } else {
        info!("使用默认Node.js模块列表");
        DEFAULT_NODE_MODULES
            .iter()
            .map(|&s| s.to_string())
            .collect()
    };

    // Node.js 内置模块由 Deno 运行时直接提供，无需也无法下载缓存
    // （`deno cache --reload node:<模块>` 必报 `Module not found "file:///.../node:<模块>"`）
    info!(
        "Node.js 内置模块由 Deno 运行时提供，无需下载缓存，跳过预热: {}",
        node_modules.join(", ")
    );

    // 计算总任务数
    let total_tasks = npm_packages.len() + jsr_packages.len();
    info!("总共需要预热 {total_tasks} 个JavaScript/TypeScript模块");

    let mut completed_tasks = 0;

    // 预热npm包
    for pkg in npm_packages.iter() {
        completed_tasks += 1;
        let progress = (completed_tasks as f32 / total_tasks as f32 * 100.0) as u32;
        info!("预热进度: {progress}% - 正在缓存npm包: {pkg}");
        cache_deno_specifier("npm包", pkg, &format!("npm:{pkg}")).await;
    }

    // 预热JSR包
    for pkg in jsr_packages.iter() {
        completed_tasks += 1;
        let progress = (completed_tasks as f32 / total_tasks as f32 * 100.0) as u32;
        info!("预热进度: {progress}% - 正在缓存JSR包: {pkg}");
        cache_deno_specifier("JSR包", pkg, &format!("jsr:{pkg}")).await;
    }

    info!("JavaScript/TypeScript环境预热完成 (100%)");
    Ok(())
}

/// 预热所有脚本执行环境
pub async fn warm_up_all_envs(
    custom_python_deps: Option<Vec<String>>,
    custom_npm_packages: Option<Vec<String>>,
    custom_jsr_packages: Option<Vec<String>>,
    custom_node_modules: Option<Vec<String>>,
) -> Result<()> {
    info!("开始预热所有脚本执行环境...");

    // 检查并创建 uv 虚拟环境
    if let Err(e) = check_and_create_uv_venv().await {
        warn!("检查或创建 uv 虚拟环境失败: {e}");
    }

    // 安装Python 3.13
    if let Err(e) = install_python_3_13().await {
        warn!("安装Python 3.13失败: {e}");
    }

    // 预热Python环境
    if let Err(e) = warm_up_python_env(custom_python_deps).await {
        warn!("预热Python环境失败: {e}");
    }

    // 预热JavaScript/TypeScript环境
    if let Err(e) = warm_up_js_env(
        custom_npm_packages,
        custom_jsr_packages,
        custom_node_modules,
    )
    .await
    {
        warn!("预热JavaScript/TypeScript环境失败: {e}");
    }

    info!("所有脚本执行环境预热完成");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_failure_reason_prefers_deno_error_line() {
        let stderr = "Download https://jsr.io/@std/testing/meta.json\n\
                      error: Unknown export '.' for '@std/testing@1.0.21'.\n  Package exports:\n";
        assert_eq!(
            cache_failure_reason(stderr, ""),
            "error: Unknown export '.' for '@std/testing@1.0.21'."
        );
        // 没有 error: 行时退到第一行非空输出
        assert_eq!(
            cache_failure_reason("\n  boom happens \n", ""),
            "boom happens"
        );
        assert_eq!(cache_failure_reason("", "stdout says no"), "stdout says no");
        assert_eq!(cache_failure_reason("  \n", ""), "无输出");
    }

    #[test]
    fn default_jsr_packages_replaced_rootless_specifiers() {
        // 只做形状守卫：真正是否可预热由下面的 ignored 实测兜底
        assert!(!DEFAULT_JSR_PACKAGES.contains(&"@std/testing"));
        assert!(!DEFAULT_JSR_PACKAGES.contains(&"@std/encoding/json"));
        assert!(DEFAULT_JSR_PACKAGES.contains(&"@std/testing/bdd"));
        assert!(DEFAULT_JSR_PACKAGES.contains(&"@std/encoding"));
        for spec in DEFAULT_JSR_PACKAGES
            .iter()
            .chain(DEFAULT_NPM_PACKAGES.iter())
        {
            assert!(
                !spec.trim().is_empty() && !spec.contains(char::is_whitespace),
                "{spec}"
            );
        }
    }

    /// 真跑默认清单的 `deno cache --reload`（需要网络与本地 deno，故默认 ignore）
    #[tokio::test]
    #[ignore = "需要网络与本地 deno；手动运行: cargo nextest run -p run_code_rmcp --run-ignored only js_warm_up_defaults"]
    async fn js_warm_up_defaults_all_succeed() {
        let specs = DEFAULT_NPM_PACKAGES
            .iter()
            .map(|p| format!("npm:{p}"))
            .chain(DEFAULT_JSR_PACKAGES.iter().map(|p| format!("jsr:{p}")));
        for spec in specs {
            let output = Command::new("deno")
                .args(["cache", "--reload", &spec])
                .env("NO_COLOR", "1")
                .output()
                .await
                .unwrap_or_else(|e| panic!("无法执行 deno cache {spec}: {e}"));
            assert!(
                output.status.success(),
                "预热 {spec} 失败: {}",
                cache_failure_reason(
                    &String::from_utf8_lossy(&output.stderr),
                    &String::from_utf8_lossy(&output.stdout)
                )
            );
        }
    }

    #[tokio::test]
    async fn test_warm_up_python_env() {
        // 测试默认依赖
        warm_up_python_env(None).await.unwrap();

        // 测试自定义依赖
        let custom_deps = vec!["requests".to_string(), "pandas".to_string()];
        warm_up_python_env(Some(custom_deps)).await.unwrap();
    }

    #[tokio::test]
    async fn test_warm_up_js_env() {
        // 测试默认依赖
        warm_up_js_env(None, None, None).await.unwrap();

        // 测试自定义依赖
        let custom_npm = vec!["lodash".to_string(), "axios".to_string()];
        let custom_jsr = vec!["@std/testing/bdd".to_string()];
        let custom_node = vec!["crypto".to_string(), "buffer".to_string()];
        warm_up_js_env(Some(custom_npm), Some(custom_jsr), Some(custom_node))
            .await
            .unwrap();
    }
}
