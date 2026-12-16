//! Windows 任务计划程序：直接通过 Task Scheduler COM API（windows crate）操作。
//!
//! 与 `systemd`（systemctl 包装）同层级。任务注册、查询、状态与启停全部在进程内
//! 完成，不启动 `schtasks.exe` / PowerShell，不依赖系统语言的命令输出，也没有
//! 命令行引号/编码问题。任务名已由 `validate_unit_name` 限制在 `[A-Za-z0-9._-]`。
//! COM 在调用线程以 MTA 初始化（`CoInitializeEx`）；若调用方已初始化了其它
//! apartment（`RPC_E_CHANGED_MODE`）则复用并交给调用方管理生命周期。

use crate::error::Result;
use std::path::Path;

/// 任务运行状态（与 `TASK_STATE` 枚举对齐）。
///
/// 非 Windows 平台仅 `Unknown` 可达（桩），其余变体由 Windows 的 `task_state` 构造。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Ready,
    Running,
    Disabled,
    /// 任务未注册。
    Missing,
    Unknown,
}

/// 将 `TASK_STATE` 数值映射到本模块状态。纯函数，供非 Windows 单测覆盖。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn map_task_state_code(code: i32) -> TaskState {
    match code {
        1 => TaskState::Disabled, // TASK_STATE_DISABLED
        3 => TaskState::Ready,    // TASK_STATE_READY
        4 => TaskState::Running,  // TASK_STATE_RUNNING
        _ => TaskState::Unknown,
    }
}

#[cfg(target_os = "windows")]
mod com {
    use super::{TaskState, map_task_state_code};
    use crate::error::{InstallerError, Result};
    use std::path::Path;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::TaskScheduler::{
        IRegisteredTask, ITaskFolder, ITaskService, TASK_CREATE_OR_UPDATE, TASK_LOGON_S4U,
        TASK_STATE_QUEUED, TASK_STATE_RUNNING, TaskScheduler,
    };
    use windows::Win32::System::Variant::VARIANT;
    use windows::core::{BSTR, Error as WinError};

    /// HRESULT `ERROR_FILE_NOT_FOUND`（任务/文件不存在）。
    const HRESULT_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;

    fn is_not_found(error: &WinError) -> bool {
        error.code().0 == HRESULT_FILE_NOT_FOUND
    }

    fn com_failed(operation: &str, error: WinError) -> InstallerError {
        InstallerError::Other(format!(
            "Task Scheduler COM {operation} failed: {error} (HRESULT 0x{:08X})",
            error.code().0 as u32
        ))
    }

    struct ComApartment {
        uninitialize: bool,
    }

    impl ComApartment {
        fn initialize() -> windows::core::Result<Self> {
            // SAFETY: balanced by Drop when this call (or an S_FALSE init) succeeded.
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == RPC_E_CHANGED_MODE {
                // 调用方已用其它 apartment 初始化 COM：复用，不配对 CoUninitialize。
                return Ok(Self {
                    uninitialize: false,
                });
            }
            hr.ok()?;
            Ok(Self { uninitialize: true })
        }
    }

    impl Drop for ComApartment {
        fn drop(&mut self) {
            if self.uninitialize {
                // SAFETY: paired with this thread's successful CoInitializeEx call.
                unsafe { CoUninitialize() };
            }
        }
    }

    struct Scheduler {
        service: ITaskService,
        folder: ITaskFolder,
        _apartment: ComApartment,
    }

    impl Scheduler {
        fn connect() -> windows::core::Result<Self> {
            let apartment = ComApartment::initialize()?;
            // SAFETY: COM is initialized on this thread; interfaces stay on this thread.
            let service: ITaskService =
                unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)? };
            let empty = VARIANT::default();
            unsafe {
                service.Connect(&empty, &empty, &empty, &empty)?;
            }
            let folder = unsafe { service.GetFolder(&BSTR::from("\\"))? };
            Ok(Self {
                service,
                folder,
                _apartment: apartment,
            })
        }

        fn task(&self, name: &str) -> windows::core::Result<IRegisteredTask> {
            // SAFETY: folder is a live COM interface on this thread.
            unsafe { self.folder.GetTask(&BSTR::from(name)) }
        }

        fn register_xml(&self, name: &str, xml: &str, user: &str) -> windows::core::Result<()> {
            // SAFETY: all COM interfaces are live on this thread; registration copies args.
            let definition = unsafe { self.service.NewTask(0)? };
            unsafe {
                definition.SetXmlText(&BSTR::from(xml))?;
            }
            let empty = VARIANT::default();
            let user_id = VARIANT::from(user);
            unsafe {
                self.folder.RegisterTaskDefinition(
                    &BSTR::from(name),
                    &definition,
                    TASK_CREATE_OR_UPDATE.0,
                    &user_id,
                    &empty,
                    TASK_LOGON_S4U,
                    &empty,
                )?;
            }
            Ok(())
        }

        fn delete_task(&self, name: &str) -> windows::core::Result<()> {
            // SAFETY: folder is a live COM interface on this thread.
            unsafe { self.folder.DeleteTask(&BSTR::from(name), 0) }
        }
    }

    pub(super) fn task_exists(name: &str) -> bool {
        let Ok(scheduler) = Scheduler::connect() else {
            return false;
        };
        match scheduler.task(name) {
            Ok(_) => true,
            Err(e) if is_not_found(&e) => false,
            Err(_) => false,
        }
    }

    pub(super) fn create_from_xml(name: &str, xml_path: &Path) -> Result<()> {
        let xml = crate::render_task::read_task_xml(xml_path).ok_or_else(|| {
            InstallerError::Other(format!(
                "task XML file is missing or not readable as UTF-8/UTF-16: {}",
                xml_path.display()
            ))
        })?;
        let user = crate::checks::current_user()?;
        let scheduler = Scheduler::connect().map_err(|e| com_failed("connect", e))?;
        scheduler
            .register_xml(name, &xml, &user)
            .map_err(|e| com_failed("register", e))
    }

    pub(super) fn run(name: &str) -> Result<()> {
        let scheduler = Scheduler::connect().map_err(|e| com_failed("connect", e))?;
        let task = scheduler
            .task(name)
            .map_err(|e| com_failed("get task", e))?;
        let empty = VARIANT::default();
        // SAFETY: task is a live COM interface on this thread.
        unsafe {
            task.Run(&empty).map_err(|e| com_failed("run", e))?;
        }
        Ok(())
    }

    pub(super) fn end(name: &str) -> Result<()> {
        let scheduler = Scheduler::connect().map_err(|e| com_failed("connect", e))?;
        let task = match scheduler.task(name) {
            Ok(task) => task,
            Err(e) if is_not_found(&e) => return Ok(()),
            Err(e) => return Err(com_failed("get task", e)),
        };
        // SAFETY: task is a live COM interface on this thread.
        let state = unsafe { task.State().map_err(|e| com_failed("state", e))? };
        if state == TASK_STATE_RUNNING || state == TASK_STATE_QUEUED {
            // SAFETY: task is a live COM interface on this thread; flags must be 0.
            unsafe {
                task.Stop(0).map_err(|e| com_failed("stop", e))?;
            }
        }
        Ok(())
    }

    pub(super) fn delete(name: &str) -> Result<()> {
        let scheduler = Scheduler::connect().map_err(|e| com_failed("connect", e))?;
        match scheduler.delete_task(name) {
            Ok(()) => Ok(()),
            Err(e) if is_not_found(&e) => Ok(()),
            Err(e) => Err(com_failed("delete", e)),
        }
    }

    pub(super) fn query_xml(name: &str) -> Result<String> {
        let scheduler = Scheduler::connect().map_err(|e| com_failed("connect", e))?;
        let task = scheduler
            .task(name)
            .map_err(|e| com_failed("get task", e))?;
        // SAFETY: task is a live COM interface on this thread.
        let xml = unsafe { task.Xml().map_err(|e| com_failed("read xml", e))? };
        Ok(xml.to_string())
    }

    pub(super) fn task_state(name: &str) -> TaskState {
        let Ok(scheduler) = Scheduler::connect() else {
            return TaskState::Unknown;
        };
        let task = match scheduler.task(name) {
            Ok(task) => task,
            Err(e) if is_not_found(&e) => return TaskState::Missing,
            Err(_) => return TaskState::Unknown,
        };
        // SAFETY: task is a live COM interface on this thread.
        match unsafe { task.State() } {
            Ok(state) => map_task_state_code(state.0),
            Err(_) => TaskState::Unknown,
        }
    }

    pub(super) fn last_task_result(name: &str) -> Option<i32> {
        let scheduler = Scheduler::connect().ok()?;
        let task = scheduler.task(name).ok()?;
        // SAFETY: task is a live COM interface on this thread.
        unsafe { task.LastTaskResult() }.ok()
    }
}

#[cfg(target_os = "windows")]
pub fn task_exists(name: &str) -> bool {
    com::task_exists(name)
}

#[cfg(target_os = "windows")]
pub fn create_from_xml(name: &str, xml_path: &Path) -> Result<()> {
    com::create_from_xml(name, xml_path)
}

#[cfg(target_os = "windows")]
pub fn run(name: &str) -> Result<()> {
    com::run(name)
}

#[cfg(target_os = "windows")]
pub fn end(name: &str) -> Result<()> {
    com::end(name)
}

#[cfg(target_os = "windows")]
pub fn delete(name: &str) -> Result<()> {
    com::delete(name)
}

#[cfg(target_os = "windows")]
pub fn query_xml(name: &str) -> Result<String> {
    com::query_xml(name)
}

#[cfg(target_os = "windows")]
pub fn task_state(name: &str) -> TaskState {
    com::task_state(name)
}

#[cfg(target_os = "windows")]
pub fn last_task_result(name: &str) -> Option<i32> {
    com::last_task_result(name)
}

// ---- 非 Windows 桩：保持模块全平台可编译（TaskScheduler 分支在非 Windows 上
// 不可达，但 service_mgr/checks 的 match 臂引用这些函数时不需再逐处 cfg 门控）----

#[cfg(not(target_os = "windows"))]
pub fn task_exists(_name: &str) -> bool {
    false
}

#[cfg(not(target_os = "windows"))]
pub fn create_from_xml(_name: &str, _xml_path: &Path) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
pub fn run(_name: &str) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
pub fn end(_name: &str) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
pub fn delete(_name: &str) -> Result<()> {
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
pub fn query_xml(_name: &str) -> Result<String> {
    Err(unavailable())
}

#[cfg(not(target_os = "windows"))]
pub fn task_state(_name: &str) -> TaskState {
    TaskState::Unknown
}

#[cfg(not(target_os = "windows"))]
pub fn last_task_result(_name: &str) -> Option<i32> {
    None
}

#[cfg(not(target_os = "windows"))]
fn unavailable() -> crate::error::InstallerError {
    crate::error::InstallerError::Other(
        "task scheduler backend is only available on Windows".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_task_state_codes() {
        assert_eq!(map_task_state_code(1), TaskState::Disabled);
        assert_eq!(map_task_state_code(3), TaskState::Ready);
        assert_eq!(map_task_state_code(4), TaskState::Running);
        assert_eq!(map_task_state_code(2), TaskState::Unknown); // queued 不冒充 running
        assert_eq!(map_task_state_code(0), TaskState::Unknown);
    }
}
