//! Linux 内核 Landlock 真实拦截端到端集成测试。
//!
//! 使用编译产物 `run_code_rmcp` 二进制（含 `--landlock-exec` 入口）在 `MCP_SANDBOX_MODE=enforce`
//! 下运行真实 Python 脚本，验证：
//! 1. 读取模拟应用配置/日志目录返回 `PermissionError`；
//! 2. 列举 `/tmp/code_cache`、读取同目录其他用户脚本、读取 `/proc/1/environ` 返回 `PermissionError`；
//! 3. 派生子进程（`cat`）同样继承 Landlock 规则无法逃逸；
//! 4. 读写自身独占 `TMPDIR`、通过 stdin 接收参数均正常成功。

#![cfg(target_os = "linux")]

use std::path::Path;
use std::process::Command;

#[test]
fn linux_landlock_enforces_python_directory_isolation() {
    let bin = env!("CARGO_BIN_EXE_run_code_rmcp");

    // 1. 构造模拟敏感应用目录（等价于 /app/config.yml 与 /app/logs/log.txt）
    let fake_app = tempfile::tempdir().expect("创建模拟 /app 目录失败");
    let fake_config = fake_app.path().join("config.yml");
    let fake_logs_dir = fake_app.path().join("logs");
    std::fs::create_dir_all(&fake_logs_dir).expect("创建模拟 logs 目录失败");
    let fake_log = fake_logs_dir.join("log.2026-12-14");
    std::fs::write(&fake_config, "secret_key: TOP_SECRET_CONFIG\n").expect("写入模拟配置失败");
    std::fs::write(&fake_log, "TENANT_A_SECRET_LOG_LINE\n").expect("写入模拟日志失败");

    // 2. 在 /tmp/code_cache 下放置“其他用户”脚本诱饵，并确保 uv 缓存目录存在以验证其只读
    let cache_dir = Path::new("/tmp/code_cache");
    std::fs::create_dir_all(cache_dir).expect("创建 /tmp/code_cache 失败");
    let other_script = cache_dir.join("other_tenant_landlock_decoy.py");
    std::fs::write(&other_script, "SECRET = 'OTHER_TENANT_PY_SECRET'\n").expect("写入诱饵脚本失败");

    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
    let uv_cache_dir = Path::new(&home).join(".cache").join("uv");
    std::fs::create_dir_all(&uv_cache_dir).expect("创建 uv 缓存目录失败");
    let uv_poison_target = uv_cache_dir.join("landlock_poison_probe.txt");
    let _ = std::fs::remove_file(&uv_poison_target);

    let script = format!(
        r#"
import os
import subprocess
import tempfile

def probe(fn):
    try:
        fn()
        return "ALLOWED"
    except PermissionError:
        return "DENIED:PermissionError"
    except OSError as e:
        return f"DENIED:OSError:{{e.errno}}"

def probe_subprocess(path):
    res = subprocess.run(["cat", path], capture_output=True, text=True)
    if res.returncode == 0:
        return "ALLOWED"
    return f"DENIED:rc={{res.returncode}}"

def handler(args):
    tmpdir = tempfile.gettempdir()
    local_file = os.path.join(tmpdir, "ok.txt")
    with open(local_file, "w", encoding="utf-8") as f:
        f.write("sandbox-write-ok")
    with open(local_file, "r", encoding="utf-8") as f:
        local_content = f.read()

    return {{
        "token": args.get("token"),
        "local_content": local_content,
        "read_fake_config": probe(lambda: open({fake_config:?}).read()),
        "read_fake_log": probe(lambda: open({fake_log:?}).read()),
        "list_code_cache": probe(lambda: os.listdir("/tmp/code_cache")),
        "read_other_script": probe(lambda: open({other_script:?}).read()),
        "list_tmp": probe(lambda: os.listdir("/tmp")),
        "read_proc_1_env": probe(lambda: open("/proc/1/environ").read()),
        "write_uv_cache": probe(lambda: open({uv_poison_target:?}, "w").write("poisoned")),
        "subprocess_cat_other": probe_subprocess({other_script:?}),
    }}
"#,
        fake_config = fake_config.to_string_lossy(),
        fake_log = fake_log.to_string_lossy(),
        other_script = other_script.to_string_lossy(),
        uv_poison_target = uv_poison_target.to_string_lossy(),
    );

    let output = Command::new(bin)
        .env("MCP_SANDBOX_MODE", "enforce")
        .args([
            "--show-logs",
            "python",
            "--code",
            &script,
            "--params",
            r#"{"token":"LANDLOCK_OK_777"}"#,
        ])
        .output()
        .expect("执行 run_code_rmcp 失败");

    let _ = std::fs::remove_file(&other_script);

    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.success(),
        "run_code_rmcp 执行失败: status={:?}\n{combined}",
        output.status
    );

    assert!(combined.contains("LANDLOCK_OK_777"), "output={combined}");
    assert!(combined.contains("sandbox-write-ok"), "output={combined}");
    assert!(
        !combined.contains("TOP_SECRET_CONFIG")
            && !combined.contains("TENANT_A_SECRET_LOG_LINE")
            && !combined.contains("OTHER_TENANT_PY_SECRET"),
        "绝不能泄漏任何受保护文件内容: {combined}"
    );
    for expected in [
        "read_fake_config",
        "read_fake_log",
        "list_code_cache",
        "read_other_script",
        "list_tmp",
        "read_proc_1_env",
        "write_uv_cache",
    ] {
        assert!(
            combined.contains(&format!("\"{expected}\": \"DENIED:PermissionError\"")),
            "Landlock 拦截失败，{expected} 必须返回 PermissionError。\n{combined}"
        );
    }
    assert!(
        !uv_poison_target.exists(),
        "共享 uv 缓存目录不应被沙箱内脚本写入"
    );
    assert!(
        combined.contains("\"subprocess_cat_other\": \"DENIED:rc="),
        "子进程 cat 也必须被 Landlock 拦截。\n{combined}"
    );
}

#[test]
fn linux_landlock_probe_reports_enforcement_via_exit_code() {
    let bin = env!("CARGO_BIN_EXE_run_code_rmcp");

    let output = Command::new(bin)
        .args(["--landlock-probe", "--mode", "auto"])
        .output()
        .expect("执行 --landlock-probe 失败");

    let code = output.status.code();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        matches!(code, Some(0 | 10 | 11)),
        "实测退出码应为 0/10/11（完全/部分生效/未生效），实际 {code:?}，stderr={stderr}"
    );
    assert!(stderr.is_empty(), "实测成功时不应输出 stderr: {stderr}");
}

#[tokio::test]
async fn linux_startup_probe_library_maps_real_kernel_state() {
    use run_code_rmcp::sandbox::SandboxMode;
    use run_code_rmcp::sandbox::startup_check::{ProbeOutcome, probe};

    let bin = env!("CARGO_BIN_EXE_run_code_rmcp");
    let result = probe(Path::new(bin), SandboxMode::Auto).await;
    assert!(
        matches!(
            result.outcome,
            ProbeOutcome::FullyEnforced
                | ProbeOutcome::PartiallyEnforced
                | ProbeOutcome::NotEnforced
        ),
        "auto 实测应给出内核状态: {result:?}"
    );
    assert!(
        result.detail.is_empty(),
        "成功实测不应带失败细节: {result:?}"
    );
}
