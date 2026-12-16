//! Cross-platform service lifecycle via [`service-manager`](https://github.com/chipsenkbeil/service-manager-rs).
//!
//! macOS launchd uses user-level LaunchAgents. Linux systemd uses system-level units; when the
//! process is not root, file writes and `systemctl` run through the sudo helpers in [`crate::systemd`].
//! Windows Task Scheduler goes through the schtasks wrapper in [`crate::task_scheduler`]
//! (per-user S4U logon-triggered task; no service-manager crate involvement).

use crate::error::{InstallerError, Result};
use crate::platform::ServiceBackend;
use crate::render::{render_unit, validate_unit_name};
use crate::render_plist::{ensure_log_dir, render_launchd_plist};
use crate::service_task;
use crate::service_task::tail_log_file;
use crate::spec::{DropIn, ServiceSpec};
use crate::systemd;
use service_manager::{
    RestartPolicy, ServiceInstallCtx, ServiceLabel, ServiceLevel, ServiceManager, ServiceStartCtx,
    ServiceStatus, ServiceStatusCtx, ServiceStopCtx, ServiceUninstallCtx,
};
use std::fs;
use std::io::Write;

const LAUNCHD_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin:/Library/Frameworks/Python.framework/Versions/Current/bin";

/// Service label for the active backend (`com.nuwax.*` on launchd, unit basename on systemd).
pub fn service_label(spec: &ServiceSpec, backend: ServiceBackend) -> Result<ServiceLabel> {
    let raw = match backend {
        ServiceBackend::Launchd => spec.launchd_label(),
        ServiceBackend::Systemd => spec.name.clone(),
        // 任务计划程序与 launchd 同名形状；不走 service-manager，此值仅用于展示
        ServiceBackend::TaskScheduler => spec.task_name(),
    };
    raw.parse().map_err(|e: std::io::Error| {
        InstallerError::Other(format!("invalid service label `{raw}`: {e}"))
    })
}

fn map_io(e: std::io::Error) -> InstallerError {
    InstallerError::CommandFailed {
        cmd: "service-manager".into(),
        detail: e.to_string(),
    }
}

fn native_manager(backend: ServiceBackend) -> Result<Box<dyn ServiceManager>> {
    let mut mgr = <dyn ServiceManager>::native().map_err(map_io)?;
    let level = match backend {
        ServiceBackend::Launchd => ServiceLevel::User,
        ServiceBackend::Systemd => ServiceLevel::System,
        // 任务计划程序的生命周期经 task_scheduler 模块，不经 service-manager
        ServiceBackend::TaskScheduler => {
            return Err(InstallerError::Other(
                "task scheduler backend does not use service-manager".into(),
            ));
        }
    };
    mgr.set_level(level).map_err(map_io)?;
    Ok(mgr)
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim() == "0")
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn build_install_ctx(
    spec: &ServiceSpec,
    backend: ServiceBackend,
    contents: Option<String>,
    autostart: bool,
    run_at_load: bool,
) -> Result<ServiceInstallCtx> {
    let label = service_label(spec, backend)?;
    match backend {
        ServiceBackend::Launchd => {
            ensure_log_dir(spec)?;
            let plist = match contents {
                Some(c) => c,
                None => render_launchd_plist(spec, run_at_load)?,
            };
            let (program, args) = crate::exec_argv::program_and_args(spec);
            let mut environment = vec![
                ("PATH".into(), LAUNCHD_PATH.into()),
                (
                    "HOME".into(),
                    std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()),
                ),
                (
                    "TMPDIR".into(),
                    std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()),
                ),
            ];
            for (k, v) in &spec.extra_env {
                if environment.iter().any(|(ek, _)| ek == k) {
                    continue;
                }
                environment.push((k.clone(), v.clone()));
            }
            Ok(ServiceInstallCtx {
                label,
                program,
                args,
                contents: Some(plist),
                username: None,
                working_directory: Some(spec.install_dir.clone()),
                environment: Some(environment),
                autostart,
                restart_policy: RestartPolicy::OnFailure {
                    delay_secs: None,
                    max_retries: None,
                    reset_after_secs: None,
                },
            })
        }
        ServiceBackend::Systemd => {
            let (program, args) = crate::exec_argv::program_and_args(spec);
            let env = if spec.extra_env.is_empty() {
                None
            } else {
                Some(spec.extra_env.clone())
            };
            let unit = match contents {
                Some(c) => c,
                None => render_unit(spec)?,
            };
            Ok(ServiceInstallCtx {
                label,
                program,
                args,
                contents: Some(unit),
                username: Some(spec.identity.user.clone()),
                working_directory: Some(spec.install_dir.clone()),
                environment: env,
                autostart,
                restart_policy: RestartPolicy::OnFailure {
                    delay_secs: Some(5),
                    max_retries: None,
                    reset_after_secs: None,
                },
            })
        }
        // 任务计划程序不构造 service-manager ctx——生命周期在 install_service 的
        // TaskScheduler 分支直接经 task_scheduler 模块完成，此臂不可达
        ServiceBackend::TaskScheduler => Err(InstallerError::Other(
            "task scheduler backend does not use ServiceInstallCtx".into(),
        )),
    }
}

fn write_dropin_via_sudo(spec: &ServiceSpec, drop_in: &DropIn) -> Result<()> {
    validate_unit_name(&drop_in.name)?;
    let dir = spec.drop_in_dir();
    systemd::mkdir_p(&dir)?;
    let path = dir.join(format!("{}.conf", drop_in.name));
    let mut tmp = tempfile::NamedTempFile::new().map_err(InstallerError::Io)?;
    std::io::Write::write_all(&mut tmp, drop_in.content.as_bytes())?;
    tmp.flush()?;
    systemd::install_file(tmp.path(), &path)?;
    Ok(())
}

fn install_systemd_via_sudo(
    spec: &ServiceSpec,
    ctx: &ServiceInstallCtx,
    start: bool,
) -> Result<()> {
    let unit_text = ctx.contents.as_deref().ok_or_else(|| {
        InstallerError::Other("systemd install requires rendered unit contents".into())
    })?;
    let unit_path = spec.unit_path();
    let mut tmp = tempfile::NamedTempFile::new().map_err(InstallerError::Io)?;
    std::io::Write::write_all(&mut tmp, unit_text.as_bytes())?;
    tmp.flush()?;
    systemd::install_file(tmp.path(), &unit_path)?;
    for d in &spec.drop_ins {
        write_dropin_via_sudo(spec, d)?;
    }
    systemd::daemon_reload()?;
    if ctx.autostart {
        systemd::enable(&spec.name)?;
    }
    if start {
        systemd::restart(&spec.name)?;
    }
    println!("Installed {}.service → {}", spec.name, unit_path.display());
    if ctx.autostart {
        println!("  enabled (WantedBy=multi-user.target)");
    }
    if start {
        println!("  restarted");
    }
    Ok(())
}

/// Install or update a service using the native service manager.
pub fn install_service(spec: &ServiceSpec, dry_run: bool, enable: bool, start: bool) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();

    if backend != ServiceBackend::Systemd {
        for d in &spec.drop_ins {
            if !d.content.is_empty() {
                return Err(InstallerError::Other(
                    "launchd/task-scheduler backends do not support systemd drop-ins".into(),
                ));
            }
        }
    }

    // 任务计划程序的安装链路独立于 service-manager（无 ServiceInstallCtx）
    if backend == ServiceBackend::TaskScheduler {
        return service_task::install_task(spec, dry_run, enable, start);
    }

    let ctx = build_install_ctx(spec, backend, None, enable, start)?;

    if dry_run {
        let path = match backend {
            ServiceBackend::Launchd => spec.launchd_plist_path(),
            ServiceBackend::Systemd => spec.unit_path(),
            ServiceBackend::TaskScheduler => spec.task_xml_path(),
        };
        let body = ctx.contents.as_deref().unwrap_or("");
        println!("--- {} ---\n{body}", path.display());
        for d in &spec.drop_ins {
            println!(
                "--- drop-in {}.service.d/{}.conf ---\n{}",
                spec.name, d.name, d.content
            );
        }
        println!("(dry-run: no files written, service manager not invoked)");
        return Ok(());
    }

    match backend {
        ServiceBackend::Launchd => {
            // service-manager 0.11 仍用 legacy `launchctl load/start`；在新版 macOS 上
            // 会返回成功但 job 实际未加载（升级安装后 /health 一直不通，需手动
            // service start）。这里直接写 plist，并走与 start/restart 相同的现代
            // bootstrap + kickstart 兜底 + 健康验证路径。
            let plist_path = spec.launchd_plist_path();
            let label_s = ctx.label.to_string();
            let uid = current_uid();
            let target = format!("gui/{uid}/{label_s}");
            if plist_path.exists() {
                // 升级场景先 bootout 旧 job 并等端口释放，否则新 bootstrap 会 bind 失败。
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &target])
                    .output();
                if let Some(port) = spec.listen_port {
                    let _ = wait_port_released_soft(port, std::time::Duration::from_secs(30));
                }
            }
            if let Some(parent) = plist_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let contents = ctx.contents.as_deref().unwrap_or_default();
            fs::write(&plist_path, contents)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o644));
            }
            if start {
                let _ = launchd_bootstrap(&plist_path);
                launchd_verify_with_kickstart_retry(spec, &label_s)?;
            }
            println!(
                "Installed LaunchAgent {} → {}",
                spec.launchd_label(),
                plist_path.display()
            );
            if start {
                println!("  started");
            }
        }
        ServiceBackend::Systemd => {
            if is_root() {
                let mgr = native_manager(backend)?;
                mgr.install(ctx.clone()).map_err(map_io)?;
                if start {
                    mgr.start(ServiceStartCtx {
                        label: ctx.label.clone(),
                    })
                    .map_err(map_io)?;
                }
                println!(
                    "Installed {}.service → {}",
                    spec.name,
                    spec.unit_path().display()
                );
                if enable {
                    println!("  enabled (WantedBy=multi-user.target)");
                }
                if start {
                    println!("  restarted");
                }
            } else {
                install_systemd_via_sudo(spec, &ctx, start)?;
            }
        }
        // 已在函数开头分流处理；此处防御性兜底
        ServiceBackend::TaskScheduler => {
            return Err(InstallerError::Other(
                "task scheduler branch must be handled before ctx construction".into(),
            ));
        }
    }
    Ok(())
}

/// Stop, disable, and remove an installed service.
pub fn uninstall_service(spec: &ServiceSpec) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();
    let label = service_label(spec, backend)?;

    match backend {
        ServiceBackend::Launchd => {
            let mgr = native_manager(backend)?;
            mgr.uninstall(ServiceUninstallCtx {
                label: label.clone(),
            })
            .map_err(map_io)?;
            println!("Uninstalled LaunchAgent {}", spec.launchd_label());
        }
        ServiceBackend::Systemd => {
            if is_root() {
                // service-manager 的 uninstall 只 disable + 删 unit 文件，不 stop——
                // 先显式停止，否则运行中的进程变孤儿并继续占用端口（Linux 重装场景
                // 实测：旧进程带着已删除的 CWD 存活，顶替新服务的端口）。
                // systemctl stop 幂等：unit 未加载/未运行时同样返回成功。
                if let Err(e) = systemd::stop(&spec.name) {
                    println!("  note: stop before uninstall: {e}");
                }
                let mgr = native_manager(backend)?;
                mgr.uninstall(ServiceUninstallCtx { label })
                    .map_err(map_io)?;
            } else {
                let stop_err = systemd::stop(&spec.name).err();
                let disable_err = systemd::disable(&spec.name).err();
                systemd::remove_file(&spec.unit_path())?;
                let drop_in_dir = spec.drop_in_dir();
                if let Err(e) = systemd::remove_dir_all(&drop_in_dir) {
                    let detail = e.to_string();
                    if !detail.contains("No such file") && !detail.contains("cannot remove") {
                        let _ = systemd::daemon_reload();
                        return Err(e);
                    }
                }
                systemd::daemon_reload()?;
                if let Some(e) = stop_err {
                    println!("  note: stop: {e}");
                }
                if let Some(e) = disable_err {
                    println!("  note: disable: {e}");
                }
            }
            println!("Uninstalled {}.service", spec.name);
        }
        ServiceBackend::TaskScheduler => service_task::uninstall_task(spec)?,
    }
    Ok(())
}

/// Restart an installed service (stop then start when needed).
pub fn restart_service(spec: &ServiceSpec) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();
    let label = service_label(spec, backend)?;

    match backend {
        ServiceBackend::Launchd => {
            // 不用 service-manager 的 legacy stop/start（新版 macOS 会假成功）：
            // 先 bootout 卸载旧 job，等端口释放，再 bootstrap（带重试）+ 健康验证。
            let plist = spec.launchd_plist_path();
            if !plist.exists() {
                return Err(InstallerError::Other(format!(
                    "launchd plist not found at {} — service not installed; run install first",
                    plist.display()
                )));
            }
            let label_s = label.to_string();
            let uid = current_uid();
            let target = format!("gui/{uid}/{label_s}");
            let _ = std::process::Command::new("launchctl")
                .args(["bootout", &target])
                .output();
            if let Some(port) = spec.listen_port {
                wait_port_released_soft(port, std::time::Duration::from_secs(30));
            }
            let _ = launchd_bootstrap(&plist);
            launchd_verify_with_kickstart_retry(spec, &label_s)?;
            println!("Restarted {}", spec.launchd_label());
        }
        ServiceBackend::Systemd => {
            if is_root() {
                let mgr = native_manager(backend)?;
                let _ = mgr.stop(ServiceStopCtx {
                    label: label.clone(),
                });
                mgr.start(ServiceStartCtx { label }).map_err(map_io)?;
            } else {
                systemd::restart(&spec.name)?;
            }
            println!("Restarted {}", spec.name);
        }
        ServiceBackend::TaskScheduler => service_task::restart_task(spec)?,
    }
    Ok(())
}

/// 轮询等待端口停止监听（Unix 软等待：超时不强杀——进程归 systemd/launchd
/// 管，Windows 的强杀守卫语义见 service_task::wait_port_released）。
/// 返回是否已释放。
fn wait_port_released_soft(port: u16, timeout: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if !matches!(crate::checks::port_occupant(port), Ok(Some(_))) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

fn current_uid() -> String {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn launchctl_kickstart(label: &str) {
    let uid = current_uid();
    let _ = std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &format!("gui/{uid}/{label}")])
        .status();
}

/// `launchctl bootstrap` with a brief retry: right after `bootout` (or a port
/// release) launchd may still report `Bootstrap failed: 5: Input/output error`
/// for a few hundred ms on newer macOS. Returns the last stderr on failure.
fn launchd_bootstrap(plist: &std::path::Path) -> std::result::Result<(), String> {
    let uid = current_uid();
    let domain = format!("gui/{uid}");
    let path = plist.to_string_lossy();
    let mut last_err = String::new();
    for attempt in 0..10 {
        match std::process::Command::new("launchctl")
            .args(["bootstrap", &domain, &path])
            .output()
        {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => {
                last_err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            }
            Err(e) => last_err = e.to_string(),
        }
        if attempt < 9 {
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
    }
    Err(last_err)
}

/// 终态验证（93 实测三次）：bootstrap 可能静默未生效（服务不拉起，须手动
/// kickstart 才活）——只认 curl /health 通；未通自动 kickstart 重试一次，
/// 仍失败如实报错而非打印假成功。restart 与 start 共用。
fn launchd_verify_with_kickstart_retry(spec: &ServiceSpec, label: &str) -> Result<()> {
    let Some(port) = spec.listen_port else {
        return Ok(());
    };
    if crate::cli::common::wait_for_health(port, "/health", 30) {
        return Ok(());
    }
    println!("  note: health not up after start — kickstart retry");
    launchctl_kickstart(label);
    if crate::cli::common::wait_for_health(port, "/health", 30) {
        return Ok(());
    }
    Err(InstallerError::Other(format!(
        "launchd job {label} did not come up on port {port} (/health never responded) — \
         check logs: {}/logs",
        spec.install_dir.display()
    )))
}

/// Stop a running service（幂等：已停视为成功）。
pub fn stop_service(spec: &ServiceSpec) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();
    let label = service_label(spec, backend)?;
    let label_s = label.to_string();

    if !crate::checks::unit_is_active(&spec.name, backend) {
        let shown = match backend {
            ServiceBackend::Launchd => label_s,
            _ => spec.name.clone(),
        };
        println!("{shown} is not running (already stopped)");
        return Ok(());
    }

    match backend {
        ServiceBackend::Systemd => {
            if is_root() {
                let mgr = native_manager(backend)?;
                mgr.stop(ServiceStopCtx { label }).map_err(map_io)?;
            } else {
                systemd::stop(&spec.name)?;
            }
            if let Some(port) = spec.listen_port
                && !wait_port_released_soft(port, std::time::Duration::from_secs(30))
            {
                println!(
                    "  note: port {port} still occupied after stop (graceful shutdown may lag) — \
                     check journalctl -u {} -n 30 if start later fails on bind",
                    spec.name
                );
            }
            println!("Stopped {}", spec.name);
        }
        ServiceBackend::Launchd => {
            // 必须 bootout（卸载）而非 launchctl stop：出厂 plist 带
            // KeepAlive{SuccessfulExit:false}，进程非零退出会被 launchd 立即
            // 复活，stop 语义不可靠；bootout 的卸载不受 KeepAlive 影响
            let uid = current_uid();
            let target = format!("gui/{uid}/{label_s}");
            match std::process::Command::new("launchctl")
                .args(["bootout", &target])
                .output()
            {
                Ok(o) if !o.status.success() => {
                    // 多为 job 未加载（已停）——以端口终态判定为准，不在此报错
                    println!(
                        "  note: bootout: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    );
                }
                Err(e) => println!("  note: bootout: {e}"),
                Ok(_) => {}
            }
            if let Some(port) = spec.listen_port
                && !wait_port_released_soft(port, std::time::Duration::from_secs(30))
            {
                println!(
                    "  note: port {port} still occupied after stop — it may belong to another \
                     process; check before restarting"
                );
            }
            println!("Stopped {label_s}（已卸载，`service start` 重新加载）");
        }
        ServiceBackend::TaskScheduler => {
            service_task::stop_task(spec)?;
            println!("Stopped {}", spec.task_name());
        }
    }
    Ok(())
}

/// Start a stopped service and verify health（幂等：已在跑视为成功）。
pub fn start_service(spec: &ServiceSpec) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();
    let label = service_label(spec, backend)?;
    let label_s = label.to_string();

    // 健康预检：端口已知且已响应 → 已在跑，幂等成功
    if let Some(port) = spec.listen_port
        && crate::cli::common::wait_for_health(port, "/health", 3)
    {
        println!("{label_s} is already running (port {port} healthy)");
        return Ok(());
    }

    match backend {
        ServiceBackend::Systemd => {
            if is_root() {
                let mgr = native_manager(backend)?;
                mgr.start(ServiceStartCtx { label }).map_err(map_io)?;
            } else {
                systemd::start(&spec.name)?;
            }
            match spec.listen_port {
                Some(port) if !crate::cli::common::wait_for_health(port, "/health", 60) => {
                    return Err(InstallerError::Other(format!(
                        "service {} started but /health never responded on port {port} — \
                         check logs: journalctl -u {} -n 30",
                        spec.name, spec.name
                    )));
                }
                Some(_) => {}
                None => println!("  note: config.yml unreadable — skipped health verification"),
            }
            println!("Started {}", spec.name);
        }
        ServiceBackend::Launchd => {
            // 未安装的防呆：plist 不存在时 bootstrap/kickstart 双双失败而
            // listen_port（config 同缺）为 None 的验证会直接放行——假成功
            let plist = spec.launchd_plist_path();
            if !plist.exists() {
                return Err(InstallerError::Other(format!(
                    "launchd plist not found at {} — service not installed; run install first",
                    plist.display()
                )));
            }
            // bootstrap 加载并启动（plist RunAtLoad）。失败不立即 kickstart：
            // 常见失败原因是 job 已加载（服务可能活着、只是启动慢/暂未响应），
            // 立即 kickstart 会把它误杀重启——交给终态验证判断（30s 健康窗口
            // 不通才 kickstart 重试）；纯 SSH 无 GUI 域的失败同样由验证兜底报错
            let _ = launchd_bootstrap(&plist);
            if let Err(e) = launchd_verify_with_kickstart_retry(spec, &label_s) {
                // bootstrap 与 kickstart 双失败：常见于纯 SSH 会话无 GUI 域
                //（plist 已就位，桌面登录后自启——同 install 的降级语义）
                return Err(InstallerError::Other(format!(
                    "{e}; if this is an SSH session without desktop login, \
                     the agent starts at next GUI login"
                )));
            }
            println!("Started {label_s}");
        }
        ServiceBackend::TaskScheduler => {
            service_task::start_task(spec)?;
            println!("Started {}", spec.task_name());
        }
    }
    Ok(())
}

/// Print service state and recent logs.
pub fn status_service(spec: &ServiceSpec) -> Result<()> {
    validate_unit_name(&spec.name)?;
    let backend = crate::platform::current_backend();
    let label = service_label(spec, backend)?;

    println!("Service: {}", spec.name);
    println!(
        "  backend:    {}",
        match backend {
            ServiceBackend::Launchd => "launchd",
            ServiceBackend::Systemd => "systemd",
            ServiceBackend::TaskScheduler => "task scheduler",
        }
    );

    match backend {
        ServiceBackend::Launchd => {
            println!("  label:      {}", spec.launchd_label());
            println!("  plist:      {}", spec.launchd_plist_path().display());
            let mgr = native_manager(backend)?;
            match mgr.status(ServiceStatusCtx { label }).map_err(map_io)? {
                ServiceStatus::NotInstalled => println!("  state:      not loaded"),
                ServiceStatus::Running => println!("  state:      running"),
                ServiceStatus::Stopped(reason) => {
                    if let Some(r) = reason {
                        println!("  state:      stopped ({r})");
                    } else {
                        println!("  state:      stopped");
                    }
                }
            }
            print_launchd_plist_and_logs(spec);
        }
        ServiceBackend::Systemd => {
            if is_root() {
                let mgr = native_manager(backend)?;
                match mgr.status(ServiceStatusCtx { label }).map_err(map_io)? {
                    ServiceStatus::NotInstalled => {
                        println!("  is-enabled: not installed");
                        println!("  is-active:  not installed");
                    }
                    ServiceStatus::Running => {
                        println!("  is-enabled: (see unit)");
                        println!("  is-active:  active");
                    }
                    ServiceStatus::Stopped(_) => {
                        println!("  is-enabled: (see unit)");
                        println!("  is-active:  inactive");
                    }
                }
            } else {
                let enabled =
                    systemd::is_enabled(&spec.name).unwrap_or_else(|e| format!("(error: {e})"));
                let active =
                    systemd::is_active(&spec.name).unwrap_or_else(|e| format!("(error: {e})"));
                println!("  is-enabled: {enabled}");
                println!("  is-active:  {active}");
            }
            println!();
            match systemd::cat_unit(&spec.name) {
                Ok(text) => {
                    println!("--- unit ---");
                    println!("{text}");
                }
                Err(e) => println!("(could not cat unit: {e})"),
            }
            println!("--- recent logs ---");
            match systemd::recent_logs(&spec.name, 30) {
                Ok(logs) => println!("{logs}"),
                Err(e) => println!("(could not read journal: {e})"),
            }
        }
        ServiceBackend::TaskScheduler => service_task::status_task(spec)?,
    }
    Ok(())
}

fn print_launchd_plist_and_logs(spec: &ServiceSpec) {
    println!();
    if spec.launchd_plist_path().exists() {
        match fs::read_to_string(spec.launchd_plist_path()) {
            Ok(text) => {
                println!("--- plist ---");
                println!("{text}");
            }
            Err(e) => println!("(could not read plist: {e})"),
        }
    }
    let stdout_log = spec.install_dir.join("logs/launchd.stdout.log");
    let stderr_log = spec.install_dir.join("logs/launchd.stderr.log");
    println!("--- recent logs ---");
    for (name, path) in [("stdout", stdout_log), ("stderr", stderr_log)] {
        tail_log_file(name, &path);
    }
}

/// Whether the service is loaded/running (for precheck idempotency).
pub fn service_is_active(spec: &ServiceSpec, backend: ServiceBackend) -> bool {
    if backend == ServiceBackend::TaskScheduler {
        return crate::task_scheduler::task_state(&spec.task_name())
            == crate::task_scheduler::TaskState::Running;
    }
    service_label(spec, backend)
        .ok()
        .and_then(|label| {
            native_manager(backend)
                .ok()?
                .status(ServiceStatusCtx { label })
                .ok()
        })
        .is_some_and(|s| matches!(s, ServiceStatus::Running))
}
