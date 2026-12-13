use std::error::Error;
use std::path::Path;

const CLOSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);

pub(crate) fn after_closed_with<T, C, F>(close: C, action: F) -> Result<T, Box<dyn Error>>
where
    C: FnOnce() -> Result<bool, Box<dyn Error>>,
    F: FnOnce() -> Result<T, Box<dyn Error>>,
{
    close()?;
    action()
}

pub(crate) fn close_if_running() -> Result<bool, Box<dyn Error>> {
    if cfg!(test) {
        return Ok(false);
    }
    crate::oauth::ensure_login_active()?;
    let closed = platform::close_if_running()?;
    crate::oauth::ensure_login_active()?;
    assert_no_other_writers()?;
    Ok(closed)
}

// Request only the fields needed to identify the app. Arguments and environment
// variables can contain prompts and credentials and must not appear in a report.
fn process_snapshot() -> sysinfo::System {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        sysinfo::ProcessRefreshKind::nothing()
            .without_tasks()
            .with_exe(sysinfo::UpdateKind::OnlyIfNotSet),
    );
    system
}

fn process_details(system: &sysinfo::System, pid: u32, name: &str, path: Option<&Path>) -> String {
    let mut lines = vec![format!("{name}（PID {pid}）")];
    if let Some(process) = system.process(sysinfo::Pid::from_u32(pid)) {
        if let Some(parent_id) = process.parent() {
            let parent = system
                .process(parent_id)
                .filter(|p| p.start_time() <= process.start_time());
            lines.push(match parent {
                Some(p) => format!("父进程：{}（PID {parent_id}）", p.name().to_string_lossy()),
                None => format!("父进程 PID {parent_id}（名称无法确认）"),
            });
        }
        if process.start_time() > 0
            && let Some(time) = chrono::DateTime::from_timestamp(process.start_time() as i64, 0)
        {
            lines.push(format!(
                "启动时间：{}",
                time.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
            ));
        }
    }
    lines.push(match path {
        Some(path) => format!("程序路径：{}", path.display()),
        None => "无法读取程序路径，未能确认进程身份".into(),
    });
    lines.join("\n")
}

fn blocked_message(reason: &str, processes: &[String]) -> String {
    let instruction = if cfg!(windows) {
        "请在任务管理器的详细信息页核对 PID，保存工作并退出对应程序后重试。若进程反复出现，请检查启动它的终端或编辑器。"
    } else {
        "请按 PID 核对进程，保存工作并退出对应程序后重试。若进程反复出现，请检查启动它的终端或编辑器。"
    };
    format!(
        "{reason}。\n{}\n\n为避免同时写入会话记录，已停止本次切换。{instruction}",
        processes.join("\n\n")
    )
}

pub(crate) fn running_writers() -> Vec<String> {
    let system = process_snapshot();
    let mut writers = Vec::new();
    for process in system.processes().values() {
        let name = process.name().to_string_lossy();
        let lower = name.to_ascii_lowercase();
        if !matches!(
            lower.as_str(),
            "codex" | "codex.exe" | "codex-desktop" | "chatgpt" | "chatgpt.exe"
        ) {
            continue;
        }
        let desktop = process
            .exe()
            .is_some_and(|path| is_codex_desktop_process(&lower, path));
        if !desktop && matches!(lower.as_str(), "chatgpt" | "chatgpt.exe") {
            continue;
        }
        let pid = process.pid().as_u32();
        let kind = if desktop {
            "桌面端"
        } else {
            "其他 Codex 进程"
        };
        let details = process_details(&system, pid, &name, process.exe());
        writers.push((pid, format!("{kind} · {details}")));
    }
    writers.sort_by_key(|(pid, _)| *pid);
    writers.into_iter().map(|(_, text)| text).collect()
}

fn assert_no_other_writers() -> Result<(), Box<dyn Error>> {
    let details = running_writers();
    if details.is_empty() {
        return Ok(());
    }
    let reason = format!("仍有 {} 个进程可能在使用 Codex 会话", details.len());
    Err(blocked_message(&reason, &details).into())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn desktop_timeout(pids: &[u32]) -> String {
    let system = process_snapshot();
    let details = pids
        .iter()
        .map(|&pid| {
            let process = system.process(sysinfo::Pid::from_u32(pid));
            let name = process
                .map(|p| p.name().to_string_lossy())
                .unwrap_or(std::borrow::Cow::Borrowed("Codex"));
            process_details(&system, pid, &name, process.and_then(|p| p.exe()))
        })
        .collect::<Vec<_>>();
    blocked_message("等待 Codex 桌面端退出超时", &details)
}

fn is_codex_desktop_process(name: &str, executable: &Path) -> bool {
    let normalized = executable
        .to_string_lossy()
        .replace('\\', "/")
        .to_lowercase();
    let lower_name = name.to_lowercase();

    let macos_app = (lower_name == "codex" && normalized.ends_with(".app/contents/macos/codex"))
        || (lower_name == "chatgpt" && normalized.contains("/chatgpt.app/contents/macos/chatgpt"));
    let windows_store_app = (lower_name == "codex.exe" || lower_name == "chatgpt.exe")
        && normalized.contains("/program files/windowsapps/openai.codex_");
    let windows_app_server =
        lower_name == "codex.exe" && normalized.contains("/appdata/local/openai/codex/bin/");
    let windows_app = windows_store_app
        || windows_app_server
        || (lower_name == "codex.exe"
            && (normalized.contains("/program files/codex/")
                || normalized.contains("/appdata/local/codex/")
                || normalized.contains("/appdata/local/programs/codex/")));
    let bundled_cli = executable
        .parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "MacOS"))
        .and_then(Path::parent)
        .is_some_and(|contents| contents.join("Resources/codex").is_file());
    let linux_app = (lower_name == "codex" || lower_name == "codex-desktop")
        && (normalized.starts_with("/opt/codex/")
            || normalized.starts_with("/usr/lib/codex/")
            || normalized.contains("/app/codex/")
            || normalized.contains("/.mount_")
            || normalized.starts_with("/snap/codex/")
            || normalized.ends_with("/codex-desktop"));

    macos_app || bundled_cli || windows_app || linux_app
}

#[cfg(target_os = "windows")]
mod platform {
    use super::{CLOSE_TIMEOUT, POLL_INTERVAL, is_codex_desktop_process};
    use std::error::Error;
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::{
        CloseHandle, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
    };

    struct Process {
        pid: u32,
        executable: PathBuf,
        created: u64,
        handle: OwnedHandle,
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub(super) fn close_if_running() -> Result<bool, Box<dyn Error>> {
        let processes = find_codex_processes()?;
        if processes.is_empty() {
            return Ok(false);
        }

        close_windows(&processes)?;
        if wait_until_closed(&processes, CLOSE_TIMEOUT)? {
            return Ok(true);
        }

        let mut force_close_errors = std::collections::HashMap::new();
        for process in &processes {
            crate::oauth::ensure_login_active()?;
            if let Err(error) = terminate_verified_process(process) {
                force_close_errors.insert(process.pid, error.to_string());
            }
        }
        if !wait_until_closed(&processes, CLOSE_TIMEOUT)? {
            let system = super::process_snapshot();
            let mut remaining = Vec::new();
            for process in &processes {
                // A sibling may have exited after the timeout. Only list live handles.
                if has_exited(&process.handle)? {
                    continue;
                }
                let name = process
                    .executable
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy();
                let mut details =
                    super::process_details(&system, process.pid, &name, Some(&process.executable));
                if let Some(error) = force_close_errors.get(&process.pid) {
                    details.push_str(&format!("\n系统错误：{error}"));
                }
                remaining.push(details);
            }
            if !remaining.is_empty() {
                return Err(super::blocked_message("等待 Codex 桌面端退出超时", &remaining).into());
            }
        }
        Ok(true)
    }

    fn find_codex_processes() -> Result<Vec<Process>, Box<dyn Error>> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "读取 Windows 进程列表失败：{}",
                std::io::Error::last_os_error()
            )
            .into());
        }
        let snapshot = OwnedHandle(snapshot);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = Vec::new();
        let mut has_entry = unsafe { Process32FirstW(snapshot.0, &mut entry) } != 0;
        while has_entry {
            let end = entry
                .szExeFile
                .iter()
                .position(|character| *character == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            if (name.eq_ignore_ascii_case("Codex.exe") || name.eq_ignore_ascii_case("ChatGPT.exe"))
                && let Some(process) = process_identity(entry.th32ProcessID).map_err(|error| {
                    let system = super::process_snapshot();
                    let pid = entry.th32ProcessID;
                    let path = system
                        .process(sysinfo::Pid::from_u32(pid))
                        .and_then(|p| p.exe());
                    super::blocked_message(
                        &format!("无法确认进程身份，系统返回 {error}"),
                        &[super::process_details(&system, pid, &name, path)],
                    )
                })?
                && is_codex_desktop_process(&name, &process.executable)
            {
                found.push(process);
            }
            has_entry = unsafe { Process32NextW(snapshot.0, &mut entry) } != 0;
        }
        Ok(found)
    }

    fn process_identity(pid: u32) -> Result<Option<Process>, Box<dyn Error>> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(87) {
                return Ok(None);
            }
            return Err(format!("读取 Codex 进程 {pid} 失败：{error}").into());
        }
        let handle = OwnedHandle(handle);
        if has_exited(&handle)? {
            return Ok(None);
        }
        match handle_identity(&handle, pid) {
            Ok((executable, created)) => Ok(Some(Process {
                pid,
                handle,
                executable,
                created,
            })),
            Err(_) if has_exited(&handle)? => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn has_exited(handle: &OwnedHandle) -> Result<bool, Box<dyn Error>> {
        match unsafe { WaitForSingleObject(handle.0, 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(format!(
                "检查 Codex 退出状态失败：{}",
                std::io::Error::last_os_error()
            )
            .into()),
        }
    }

    fn handle_identity(handle: &OwnedHandle, pid: u32) -> Result<(PathBuf, u64), Box<dyn Error>> {
        let mut buffer = vec![0u16; 32_768];
        let mut length = buffer.len() as u32;
        let (mut created, mut exited, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        if unsafe { QueryFullProcessImageNameW(handle.0, 0, buffer.as_mut_ptr(), &mut length) } == 0
            || unsafe {
                GetProcessTimes(handle.0, &mut created, &mut exited, &mut kernel, &mut user)
            } == 0
        {
            return Err(format!(
                "查询 Codex 进程 {pid} 身份失败：{}",
                std::io::Error::last_os_error()
            )
            .into());
        }
        Ok((
            PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize])),
            ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64,
        ))
    }

    fn terminate_verified_process(process: &Process) -> Result<(), Box<dyn Error>> {
        if has_exited(&process.handle)? {
            return Ok(());
        }
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                0,
                process.pid,
            )
        };
        if handle.is_null() {
            let error = std::io::Error::last_os_error();
            if has_exited(&process.handle)? {
                return Ok(());
            }
            return Err(format!("打开待关闭 Codex 进程 {} 失败：{error}", process.pid).into());
        }
        let handle = OwnedHandle(handle);
        if unsafe { WaitForSingleObject(handle.0, 0) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        let (path, created) = handle_identity(&handle, process.pid)?;
        if path != process.executable || created != process.created {
            return Err(format!("Codex 进程 {} 已发生变化，保留新进程", process.pid).into());
        }
        // Terminate the verified handle, not a shell command or a subsequently reused PID.
        if unsafe { TerminateProcess(handle.0, 1) } == 0 {
            let error = std::io::Error::last_os_error();
            if has_exited(&process.handle)? {
                return Ok(());
            }
            return Err(format!("系统拒绝关闭 Codex 进程 {}：{}", process.pid, error).into());
        }
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        loop {
            crate::oauth::ensure_login_active()?;
            let status = unsafe { WaitForSingleObject(handle.0, 100) };
            if status == WAIT_OBJECT_0 {
                return Ok(());
            }
            if status != WAIT_TIMEOUT {
                return Err(format!(
                    "等待 Codex 进程 {} 退出失败：{}",
                    process.pid,
                    std::io::Error::last_os_error()
                )
                .into());
            }
            if Instant::now() >= deadline {
                return Err(format!("等待 Codex 进程 {} 退出超时", process.pid).into());
            }
        }
    }

    struct WindowTargets<'a> {
        pids: &'a [Process],
    }

    unsafe extern "system" fn close_window(hwnd: HWND, parameter: LPARAM) -> i32 {
        let targets = unsafe { &*(parameter as *const WindowTargets<'_>) };
        let mut pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if targets.pids.iter().any(|process| process.pid == pid) {
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
        1
    }

    fn close_windows(processes: &[Process]) -> Result<(), Box<dyn Error>> {
        let targets = WindowTargets { pids: processes };
        let result = unsafe {
            EnumWindows(
                Some(close_window),
                (&targets as *const WindowTargets<'_>).cast::<c_void>() as LPARAM,
            )
        };
        if result == 0 {
            return Err(format!(
                "请求 Codex 正常关闭失败：{}",
                std::io::Error::last_os_error()
            )
            .into());
        }
        Ok(())
    }

    fn wait_until_closed(
        processes: &[Process],
        timeout: std::time::Duration,
    ) -> Result<bool, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            crate::oauth::ensure_login_active()?;
            // Keep the original kernel handles: do not reopen dying processes by PID on every poll.
            if processes
                .iter()
                .map(|p| has_exited(&p.handle))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .all(|exited| exited)
            {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
    #[cfg(test)]
    mod native_process_tests {
        use super::*;
        #[test]
        fn child_fixture() {
            if std::env::var_os("CSWITCH_NATIVE_CLOSE_FIXTURE").is_some() {
                std::thread::sleep(std::time::Duration::from_secs(20));
            }
        }
        #[test]
        #[ignore = "isolated native child process; run scripts/run-process-tests.py"]
        fn native_close_verifies_identity_and_terminates_without_external_commands() {
            use std::os::windows::process::CommandExt;
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "codex_process::platform::native_process_tests::child_fixture",
                ])
                .env("CSWITCH_NATIVE_CLOSE_FIXTURE", "1")
                .creation_flags(0x08000000)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut process = process_identity(child.id()).unwrap().unwrap();
            let created = process.created;
            process.created += 1;
            assert!(terminate_verified_process(&process).is_err());
            assert!(child.try_wait().unwrap().is_none());
            process.created = created;
            terminate_verified_process(&process).unwrap();
            assert!(!child.wait().unwrap().success());
            assert!(wait_until_closed(std::slice::from_ref(&process), CLOSE_TIMEOUT).unwrap());
            // Child retains its handle after exit. It must not be queried/terminated a second time.
            assert!(process_identity(child.id()).unwrap().is_none());
            terminate_verified_process(&process).unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::{CLOSE_TIMEOUT, POLL_INTERVAL, is_codex_desktop_process};
    use std::error::Error;
    use std::process::Command;
    use std::thread;
    use std::time::Instant;

    pub(super) fn close_if_running() -> Result<bool, Box<dyn Error>> {
        let pids = find_codex_processes()?;
        if pids.is_empty() {
            return Ok(false);
        }

        for application in ["Codex", "ChatGPT"] {
            let script = format!("tell application \"{application}\" to quit");
            let _ = Command::new("osascript").args(["-e", &script]).status();
        }
        if wait_until_closed(CLOSE_TIMEOUT)? {
            return Ok(true);
        }

        signal_processes("-TERM")?;
        if wait_until_closed(CLOSE_TIMEOUT)? {
            return Ok(true);
        }
        signal_processes("-KILL")?;
        if !wait_until_closed(CLOSE_TIMEOUT)? {
            let remaining = find_codex_processes()?;
            if !remaining.is_empty() {
                return Err(super::desktop_timeout(&remaining).into());
            }
        }
        Ok(true)
    }

    fn find_codex_processes() -> Result<Vec<u32>, Box<dyn Error>> {
        let mut system = sysinfo::System::new();
        system.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut found = Vec::new();
        for process in system.processes().values() {
            let name = process.name().to_string_lossy();
            if let Some(executable) = process.exe() {
                if is_codex_desktop_process(&name, executable) {
                    found.push(process.pid().as_u32());
                }
            } else if name.eq_ignore_ascii_case("codex") || name.eq_ignore_ascii_case("chatgpt") {
                let details = super::process_details(&system, process.pid().as_u32(), &name, None);
                return Err(super::blocked_message(
                    "无法读取桌面进程路径，请检查应用权限",
                    &[details],
                )
                .into());
            }
        }
        Ok(found)
    }

    fn signal_processes(signal: &str) -> Result<(), Box<dyn Error>> {
        for pid in find_codex_processes()? {
            let output = Command::new("kill")
                .args([signal, &pid.to_string()])
                .output()?;
            if !output.status.success() && find_codex_processes()?.contains(&pid) {
                let system = super::process_snapshot();
                let path = system
                    .process(sysinfo::Pid::from_u32(pid))
                    .and_then(|p| p.exe());
                let details = super::process_details(&system, pid, "Codex", path);
                let reason = format!(
                    "退出请求失败，系统返回 {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                return Err(super::blocked_message(&reason, &[details]).into());
            }
        }
        Ok(())
    }

    fn wait_until_closed(timeout: std::time::Duration) -> Result<bool, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            crate::oauth::ensure_login_active()?;
            if find_codex_processes()?.is_empty() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{CLOSE_TIMEOUT, POLL_INTERVAL, is_codex_desktop_process};
    use std::error::Error;
    use std::fs;
    use std::process::Command;
    use std::thread;
    use std::time::Instant;

    pub(super) fn close_if_running() -> Result<bool, Box<dyn Error>> {
        if find_codex_processes()?.is_empty() {
            return Ok(false);
        }
        signal_processes("-TERM")?;
        if wait_until_closed(CLOSE_TIMEOUT)? {
            return Ok(true);
        }
        signal_processes("-KILL")?;
        if !wait_until_closed(CLOSE_TIMEOUT)? {
            let remaining = find_codex_processes()?;
            if !remaining.is_empty() {
                return Err(super::desktop_timeout(&remaining).into());
            }
        }
        Ok(true)
    }

    fn find_codex_processes() -> Result<Vec<u32>, Box<dyn Error>> {
        let mut found = Vec::new();
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|value| value.parse::<u32>().ok())
            else {
                continue;
            };
            let process_dir = entry.path();
            let Ok(name) = fs::read_to_string(process_dir.join("comm")) else {
                continue;
            };
            if !matches!(name.trim(), "codex" | "codex-desktop") {
                continue;
            }
            let executable = match fs::read_link(process_dir.join("exe")) {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    let details =
                        super::process_details(&super::process_snapshot(), pid, name.trim(), None);
                    return Err(super::blocked_message(
                        &format!("读取进程路径失败，系统返回 {error}"),
                        &[details],
                    )
                    .into());
                }
            };
            if is_codex_desktop_process(name.trim(), &executable) {
                found.push(pid);
            }
        }
        Ok(found)
    }

    fn signal_processes(signal: &str) -> Result<(), Box<dyn Error>> {
        for pid in find_codex_processes()? {
            let output = Command::new("kill")
                .args([signal, &pid.to_string()])
                .output()?;
            if !output.status.success() && find_codex_processes()?.contains(&pid) {
                let system = super::process_snapshot();
                let path = system
                    .process(sysinfo::Pid::from_u32(pid))
                    .and_then(|p| p.exe());
                let details = super::process_details(&system, pid, "Codex", path);
                let reason = format!(
                    "退出请求失败，系统返回 {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
                return Err(super::blocked_message(&reason, &[details]).into());
            }
        }
        Ok(())
    }

    fn wait_until_closed(timeout: std::time::Duration) -> Result<bool, Box<dyn Error>> {
        let deadline = Instant::now() + timeout;
        loop {
            crate::oauth::ensure_login_active()?;
            if find_codex_processes()?.is_empty() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn process_report_identifies_each_blocker_without_command_lines() {
        let system = process_snapshot();
        let me = std::process::id();
        let details = process_details(&system, me, "codex", Some(Path::new("/example/bin/codex")));
        let unknown = process_details(&system, 123456789, "codex.exe", None);
        let report = blocked_message("等待退出超时", &[details, unknown]);
        assert!(report.contains(&format!("codex（PID {me}）")));
        assert!(report.contains("父进程"));
        assert!(report.contains("/example/bin/codex"));
        assert!(report.contains("codex.exe（PID 123456789）"));
        assert!(report.contains("无法读取程序路径"));
        assert!(report.find("PID").unwrap() < report.find("保存工作").unwrap());
        assert!(report.contains("重试"));
        assert!(!report.contains("process_report_identifies_each_blocker"));
    }

    #[test]
    fn recognizes_only_desktop_installations() {
        assert!(is_codex_desktop_process(
            "Codex",
            Path::new("/Applications/Codex.app/Contents/MacOS/Codex")
        ));
        assert!(is_codex_desktop_process(
            "ChatGPT",
            Path::new("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT")
        ));
        assert!(is_codex_desktop_process(
            "Codex.exe",
            Path::new(r"C:\Users\fixture\AppData\Local\Programs\Codex\Codex.exe")
        ));
        assert!(is_codex_desktop_process(
            "ChatGPT.exe",
            Path::new(
                r"C:\Program Files\WindowsApps\OpenAI.Codex_26.908.4834.0_x64__fixture\app\ChatGPT.exe"
            )
        ));
        assert!(is_codex_desktop_process(
            "codex.exe",
            Path::new(r"C:\Users\fixture\AppData\Local\OpenAI\Codex\bin\build\codex.exe")
        ));
        assert!(is_codex_desktop_process(
            "codex-desktop",
            Path::new("/opt/codex/codex-desktop")
        ));
        assert!(!is_codex_desktop_process(
            "codex.exe",
            Path::new(r"C:\Users\fixture\.codex\bin\codex.exe")
        ));
        assert!(!is_codex_desktop_process(
            "OtherApplication.exe",
            Path::new(r"C:\Program Files\Codex\OtherApplication.exe")
        ));
        assert!(!is_codex_desktop_process(
            "ChatGPT.exe",
            Path::new(
                r"C:\Program Files\WindowsApps\OpenAI.ChatGPT-Desktop_1.0.0.0_x64__fixture\app\ChatGPT.exe"
            )
        ));
        assert!(!is_codex_desktop_process(
            "CSwitch",
            Path::new("/Applications/Codex.app/Contents/MacOS/CSwitch")
        ));
        assert!(!is_codex_desktop_process(
            "ChatGPT",
            Path::new("/Applications/ChatGPT Classic.app/Contents/MacOS/ChatGPT")
        ));
    }

    #[test]
    fn a_close_failure_prevents_the_following_write() {
        let wrote = Cell::new(false);
        let result = after_closed_with(
            || Err::<bool, Box<dyn Error>>("关闭失败".into()),
            || {
                wrote.set(true);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!wrote.get());
    }

    #[test]
    fn no_running_process_continues_to_the_write() {
        let wrote = Cell::new(false);
        after_closed_with(
            || Ok(false),
            || {
                wrote.set(true);
                Ok(())
            },
        )
        .expect("continue after process check");
        assert!(wrote.get());
    }
}
