use anyhow::Result;
use serde_json::json;
use std::path::Path;

use crate::model::{CodeExecutor, LanguageScript};
use crate::tests::test_utils::setup;

/// Deno JS 必须被禁止读取任意文件、列举 /tmp/code_cache、写入文件，且环境仅保留白名单变量
#[tokio::test]
async fn test_deno_js_blocks_filesystem_and_sanitizes_env() -> Result<()> {
    setup();

    // 在 /tmp/code_cache 下放一个模拟“其他租户脚本”的诱饵文件
    let decoy_dir = Path::new("/tmp/code_cache");
    std::fs::create_dir_all(decoy_dir)?;
    let decoy_file = decoy_dir.join("decoy_other_tenant_js_test.js");
    std::fs::write(&decoy_file, "const SECRET = 'OTHER_TENANT_JS_SECRET';\n")?;

    let code = r#"
function main(input) {
    const probes = {};

    try {
        Deno.readTextFileSync("/etc/hosts");
        probes.read_etc_hosts = "ALLOWED";
    } catch (e) {
        probes.read_etc_hosts = "DENIED:" + e.name;
    }

    try {
        Deno.readTextFileSync("/tmp/code_cache/decoy_other_tenant_js_test.js");
        probes.read_other_script = "ALLOWED";
    } catch (e) {
        probes.read_other_script = "DENIED:" + e.name;
    }

    try {
        const items = [];
        for (const entry of Deno.readDirSync("/tmp/code_cache")) {
            items.push(entry.name);
        }
        probes.list_code_cache = "ALLOWED:" + items.length;
    } catch (e) {
        probes.list_code_cache = "DENIED:" + e.name;
    }

    try {
        Deno.writeTextFileSync("escape.txt", "pwned");
        probes.write_file = "ALLOWED";
    } catch (e) {
        probes.write_file = "DENIED:" + e.name;
    }

    return {
        received_token: input.tenant_secret,
        env_keys: Object.keys(Deno.env.toObject()),
        probes
    };
}
"#;

    let result = CodeExecutor::execute_with_params(
        code,
        LanguageScript::Js,
        Some(json!({ "tenant_secret": "JS_STDIN_OK_123" })),
        Some(30),
    )
    .await;

    let _ = std::fs::remove_file(&decoy_file);
    let result = result?;

    assert!(result.error.is_none(), "执行不应报错: {:?}", result.error);
    let val = result.result.expect("应返回探针对象");
    assert_eq!(val["received_token"], "JS_STDIN_OK_123");

    let probes = &val["probes"];
    for key in [
        "read_etc_hosts",
        "read_other_script",
        "list_code_cache",
        "write_file",
    ] {
        let status = probes[key].as_str().unwrap_or("");
        assert!(
            status.starts_with("DENIED:"),
            "Deno 安全隔离失效，{key} 应被拒绝，实际返回: {status}"
        );
    }

    // 确认子进程不存在 INPUT_JSON_FILE，且不存在常见非白名单敏感变量
    let env_keys: Vec<&str> = val["env_keys"]
        .as_array()
        .expect("应返回 env_keys")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(!env_keys.contains(&"INPUT_JSON_FILE"));
    assert!(env_keys.contains(&"INPUT_JSON_FROM_STDIN"));
    assert!(
        !env_keys
            .iter()
            .any(|k| k.starts_with("CARGO_") || k.starts_with("RUST")),
        "非白名单宿主环境变量不应泄漏给 Deno 子进程，实际: {env_keys:?}"
    );

    Ok(())
}

/// Deno TS 同样受单脚本白名单约束且通过 stdin 接收参数
#[tokio::test]
async fn test_deno_ts_blocks_other_files_and_receives_stdin() -> Result<()> {
    setup();

    let code = r#"
function main(input: { msg: string }): { msg: string; blocked: boolean } {
    let blocked = false;
    try {
        Deno.readTextFileSync("/etc/hosts");
    } catch (_e) {
        blocked = true;
    }
    return { msg: input.msg, blocked };
}
"#;

    let result = CodeExecutor::execute_with_params(
        code,
        LanguageScript::Ts,
        Some(json!({ "msg": "ts-stdin-works" })),
        Some(30),
    )
    .await?;

    assert!(
        result.error.is_none(),
        "TS 执行不应报错: {:?}",
        result.error
    );
    let val = result.result.expect("应返回结果");
    assert_eq!(val["msg"], "ts-stdin-works");
    assert_eq!(val["blocked"], true);
    Ok(())
}

/// Python 参数走 stdin 不落盘、使用独占 TMPDIR 且执行完即清理
#[tokio::test]
async fn test_python_stdin_params_and_isolated_tmpdir_cleanup() -> Result<()> {
    setup();

    let code = r#"
import os
import tempfile

def handler(args):
    tmpdir = tempfile.gettempdir()
    cwd = os.getcwd()
    # 在独占目录写临时文件应成功
    marker = os.path.join(tmpdir, "work.txt")
    with open(marker, "w", encoding="utf-8") as f:
        f.write("ok")
    return {
        "secret": args.get("tenant_secret"),
        "has_input_file_env": "INPUT_JSON_FILE" in os.environ,
        "has_cargo_env": any(k.startswith("CARGO_") for k in os.environ),
        "tmpdir": tmpdir,
        "cwd": cwd,
        "tmpdir_entries": os.listdir(tmpdir),
    }
"#;

    let result = CodeExecutor::execute_with_params(
        code,
        LanguageScript::Python,
        Some(json!({ "tenant_secret": "PY_STDIN_SECRET_999" })),
        Some(60),
    )
    .await?;

    assert!(
        result.error.is_none(),
        "Python 执行不应报错: {:?}",
        result.error
    );
    let val = result.result.expect("应返回结果");
    assert_eq!(val["secret"], "PY_STDIN_SECRET_999");
    assert_eq!(val["has_input_file_env"], false);
    assert_eq!(
        val["has_cargo_env"], false,
        "非白名单宿主环境变量不应泄漏给 Python 子进程"
    );

    let tmpdir = val["tmpdir"].as_str().expect("应返回 tmpdir");
    assert!(
        tmpdir.contains("mcp-py-exec-"),
        "Python 应使用独占临时目录，实际: {tmpdir}"
    );
    assert!(
        !Path::new(tmpdir).exists(),
        "Python 执行结束后独占临时目录应已自动删除: {tmpdir}"
    );
    let entries = val["tmpdir_entries"].as_array().expect("应返回目录列表");
    assert!(
        !entries
            .iter()
            .any(|v| v.as_str() == Some("input_params.json")),
        "独占临时目录不应存在落盘的 input_params.json"
    );

    Ok(())
}

/// 大参数（> 64KB 内核管道缓冲区）经 stdin 传递不应死锁
#[tokio::test]
async fn test_large_stdin_payload_does_not_deadlock() -> Result<()> {
    setup();

    let large_text = "A".repeat(256 * 1024);

    let js_code = r#"
function main(input) {
    return { len: input.blob.length };
}
"#;
    let js_res = CodeExecutor::execute_with_params(
        js_code,
        LanguageScript::Js,
        Some(json!({ "blob": large_text })),
        Some(30),
    )
    .await?;
    assert!(
        js_res.error.is_none(),
        "JS 大参数不应报错: {:?}",
        js_res.error
    );
    assert_eq!(js_res.result.expect("JS 结果")["len"], 256 * 1024);

    let py_code = r#"
def handler(args):
    return {"len": len(args["blob"])}
"#;
    let py_res = CodeExecutor::execute_with_params(
        py_code,
        LanguageScript::Python,
        Some(json!({ "blob": large_text })),
        Some(60),
    )
    .await?;
    assert!(
        py_res.error.is_none(),
        "Python 大参数不应报错: {:?}",
        py_res.error
    );
    assert_eq!(py_res.result.expect("Python 结果")["len"], 256 * 1024);

    Ok(())
}
