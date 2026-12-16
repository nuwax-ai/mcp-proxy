//! Windows 任务计划程序（Task Scheduler）任务定义 XML 渲染。
//!
//! 与 [`crate::render::render_unit`]（systemd）/ [`crate::render_plist::render_launchd_plist`]
//! （launchd）同层级：从 [`ServiceSpec`] 渲染出可注册的任务定义。schema 1.3（Win8+）。
//!
//! 平台语义映射：
//! - `LogonTrigger` + 30s 延迟 ≈ launchd LaunchAgent 的登录加载；
//!   `Principals` 用 `S4U`（无需用户登录桌面即运行，安装时也不需要提权）。
//! - **环境变量不经任务定义传递**：`schtasks /create` 实测拒绝 `<Exec>` 下的
//!   `<EnvironmentVariables>` 元素（Win11 报"系统找不到指定的文件"）。凭证与
//!   配置走 `.env` 文件由**服务自读**（与 launchd 后端同一模式——launchd 无
//!   `EnvironmentFile=`，systemd 的 EnvironmentFile 只是冗余便利）。
//! - **无 RestartOnFailure**（曾配 1 分钟 × 10 次，53 实测撤除）：`/end` 强杀被
//!   记为失败，1 分钟后的自动重拉会**停掉刚被 restart 命令拉起的实例**
//!   （failure-restart 绕过 MultipleInstancesPolicy=IgnoreNew 直接重启任务），
//!   双起互杀致 restart 假成功。失败自愈交给安装器 restart / 用户。
//! - `kill_signal` / `timeout_stop_sec` / `syslog_identifier` / `supplementary_groups`
//!   在任务计划程序无对应物，忽略（服务自身写文件日志，stdout 不经任务捕获）。

use crate::error::{InstallerError, Result};
use crate::spec::ServiceSpec;

/// 以 Task Scheduler 要求的 UTF-16LE+BOM 编码写入任务定义 XML。
///
/// `render_task_xml` 的 XML 声明是 `encoding="UTF-16"`；把该字符串直接按 UTF-8
/// 落盘会让 `schtasks /create /xml` 报“无法切换编码/拒绝访问”（2026-12-16 Win10
/// 19045 实测）。所有写 task XML 的路径必须走本函数。
pub fn write_task_xml(path: &std::path::Path, xml: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut bytes = Vec::with_capacity(2 + xml.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in xml.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

/// 读取 task XML：优先 UTF-16LE+BOM（新格式），也兼容旧的 UTF-8 文件（升级迁移用）。
pub fn read_task_xml(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        if rest.len() % 2 != 0 {
            return None;
        }
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16(&units).ok();
    }
    String::from_utf8(bytes).ok()
}

/// 渲染 Windows 任务计划程序任务定义 XML。
///
/// `run_at_logon=false` 时触发器渲染为禁用（对齐 launchd 的 `run_at_load` 语义，
/// 供 dry-run / --no-start 展示同一份定义）。
pub fn render_task_xml(spec: &ServiceSpec, run_at_logon: bool) -> Result<String> {
    let task_name = spec.task_name();
    let install_dir = crate::render::sanitize_path(&spec.install_dir)?;
    let Some((program, args)) = spec.exec_start.split_first() else {
        return Err(InstallerError::EmptyExecStart);
    };
    let program = crate::render::sanitize_path(std::path::Path::new(program))?;
    let args = shell_join_args(args)?;

    let user_id = crate::checks::current_user()?;
    let user_id = crate::render::sanitize_unit_value("UserId", &user_id)?;

    let trigger_enabled = if run_at_logon { "true" } else { "false" };
    // 通过 cmd.exe 包装：部分 Windows 10 的 Task Scheduler 对没有 VERSIONINFO 资源的
    // exe（这些 Rust 产物）直接作为 <Command> 时，schtasks /create /xml 返回
    // 0x80004005 / 拒绝访问；cmd.exe /c 包装可正常注册并运行（2026-12-16 Windows 10
    // 19045 实测）。cmd 的 /c 会等待控制台子进程退出，任务状态与停止语义不变。
    let command = r"C:\Windows\System32\cmd.exe";
    let command_line = if args.is_empty() {
        format!("\"{program}\"")
    } else {
        format!("\"{program}\" {args}")
    };
    let arguments = format!("/c \"{command_line}\"");

    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<!-- 由 deploy-installer 生成；任务名 {task_name}，手动检查: schtasks /query /tn {task_name} /xml -->
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>{description}</Description>
    <URI>\{task_name}</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>{trigger_enabled}</Enabled>
      <Delay>PT30S</Delay>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user_id}</UserId>
      <LogonType>S4U</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
      <WorkingDirectory>{install_dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#,
        description = xml_escape(&spec.description),
    ))
}

/// Task XML `Arguments` 拼接：每个参数过一遍 unit-value 清洗再空格连接。
fn shell_join_args(args: &[String]) -> Result<String> {
    let mut cleaned = Vec::with_capacity(args.len());
    for a in args {
        cleaned.push(crate::render::sanitize_unit_value("arg", a)?);
    }
    Ok(cleaned.join(" "))
}

/// 最小 XML 实体转义（属性值与文本节点足够）。
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn minimal_spec() -> ServiceSpec {
        ServiceSpec {
            name: "document-parser".into(),
            description: "test".into(),
            identity: crate::spec::ServiceIdentity {
                user: "u".into(),
                group: "g".into(),
            },
            install_dir: std::path::PathBuf::from("C:\\dp"),
            exec_start: vec![
                "C:\\dp\\document-parser.exe".into(),
                "--config".into(),
                "C:\\dp\\config.yml".into(),
                "server".into(),
            ],
            env_file: Some(std::path::PathBuf::from("C:\\dp\\.env")),
            extra_env: vec![("RUST_LOG".into(), "info".into())],
            kill_signal: None,
            timeout_stop_sec: None,
            syslog_identifier: None,
            drop_ins: vec![],
            supplementary_groups: vec![],
            required_paths: vec![],
            listen_port: None,
        }
    }

    #[test]
    fn render_task_xml_no_env_inline_and_core_fields() {
        let spec = minimal_spec();
        let xml = render_task_xml(&spec, true).unwrap();
        // schtasks 实测拒绝 Exec 下的 EnvironmentVariables——绝不渲染
        assert!(!xml.contains("EnvironmentVariables"));
        // Windows 10 Task Scheduler 拒绝无 VERSIONINFO 的 Rust exe 直接作 Command
        // （0x80004005）；统一用 cmd.exe /c 包装。
        assert!(xml.contains("<Command>C:\\Windows\\System32\\cmd.exe</Command>"));
        assert!(xml.contains(
            "<Arguments>/c \"\"C:\\dp\\document-parser.exe\" --config C:\\dp\\config.yml server\"</Arguments>"
        ));
        assert!(xml.contains("<WorkingDirectory>C:\\dp</WorkingDirectory>"));
        assert!(xml.contains("S4U</LogonType>"));
        assert!(xml.contains("PT0S</ExecutionTimeLimit>"));
        // RestartOnFailure 已撤除（53 实测：failure-restart 会停掉刚拉起的实例）
        assert!(!xml.contains("RestartOnFailure"));
    }

    #[test]
    fn xml_escape_covers_five_entities() {
        assert_eq!(xml_escape("&<>\"'"), "&amp;&lt;&gt;&quot;&apos;");
    }

    #[test]
    fn task_xml_roundtrips_as_utf16le_with_bom() {
        let path = std::env::temp_dir().join(format!(
            "nuwax-render-task-{}-{}.xml",
            std::process::id(),
            line!()
        ));
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task>中文</Task>\n";
        write_task_xml(&path, xml).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            &bytes[..2],
            b"\xFF\xFE",
            "task XML must be UTF-16LE with BOM"
        );
        assert_eq!(read_task_xml(&path).as_deref(), Some(xml));
        let _ = std::fs::remove_file(path);
    }
}

/// 从已持久化的任务 XML 中剥除 `<RestartOnFailure>` 段（纯函数，任意平台可单测）。
///
/// 用途：**存量机器的任务定义迁移**——旧版模板（≤0.2.16）带 RestartOnFailure
/// （1 分钟 × 10 次），它与 restart/install 的手动 `/run` 存在双起互杀（53
/// 实测：failure-restart 停掉刚拉起的健康实例）。upgrade 流程对旧 XML 做
/// 文本手术后重注册，免于构造完整 ServiceSpec 重新渲染。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn strip_restart_on_failure(xml: &str) -> std::borrow::Cow<'_, str> {
    if !xml.contains("<RestartOnFailure>") {
        return std::borrow::Cow::Borrowed(xml);
    }
    let mut out = xml.to_string();
    // 段内不含嵌套同名标签（模板固定形态），非贪婪匹配到关闭标签
    while let Some(start) = out.find("<RestartOnFailure>") {
        let Some(end_rel) = out[start..].find("</RestartOnFailure>") else {
            break;
        };
        let end = start + end_rel + "</RestartOnFailure>".len();
        out.replace_range(start..end, "");
    }
    std::borrow::Cow::Owned(out)
}

#[cfg(test)]
mod restart_on_failure_tests {
    use super::strip_restart_on_failure;

    #[test]
    fn strips_the_segment_and_keeps_the_rest() {
        let xml = "<Settings>\n    <Priority>7</Priority>\n    <RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>10</Count>\n    </RestartOnFailure>\n  </Settings>";
        let out = strip_restart_on_failure(xml);
        assert!(!out.contains("RestartOnFailure"), "{out}");
        assert!(!out.contains("PT1M"), "{out}");
        assert!(out.contains("<Priority>7</Priority>"), "{out}");
    }

    #[test]
    fn no_op_when_absent() {
        let xml = "<Settings><Priority>7</Priority></Settings>";
        assert_eq!(strip_restart_on_failure(xml), xml);
    }
}
