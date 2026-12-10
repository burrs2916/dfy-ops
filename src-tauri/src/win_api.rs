//! Windows 系统状态查询/操作的纯 Rust 实现（windows-sys 直调 Win32 API）。
//!
//! 替代 tasklist / netstat / taskkill / sc 命令：不创建子进程、不解析命令
//! 输出文本（不同 Windows 版本输出格式差异是兼容性问题源头），进程、端口、
//! 服务状态直接取 API。调用点均在 cfg(windows) 分支；非 Windows 提供同签名
//! 空实现，保证开发机（macOS）编译与测试通过。

/// 镜像名（如 nginx.exe）对应的全部 pid；忽略大小写精确匹配文件名。
pub fn image_pids(image: &str) -> Vec<u32> {
    imp::image_pids(image)
}

/// 镜像是否在运行。
pub fn image_running(image: &str) -> bool {
    !imp::image_pids(image).is_empty()
}

/// pid 对应的进程镜像名（如 nginx.exe）；查不到返回 None。
pub fn image_of_pid(pid: u32) -> Option<String> {
    imp::image_of_pid(pid)
}

/// 强杀整个进程树（等价 taskkill /PID x /T /F）：先收集全部后代，
/// 再逐个 TerminateProcess。返回是否发起成功。
pub fn kill_tree(pid: u32) -> bool {
    imp::kill_tree(pid)
}

/// 按镜像名强杀全部进程树（等价 taskkill /IM x /T /F）。返回杀掉的数量。
pub fn kill_image(image: &str) -> usize {
    let pids = image_pids(image);
    let n = pids.len();
    for pid in pids {
        kill_tree(pid);
    }
    n
}

/// TCP 指定端口的 LISTENING 占用者 pid（等价 netstat -ano 过滤 LISTENING）。
pub fn listening_port_pids(port: u16) -> Vec<u32> {
    imp::listening_port_pids(port)
}

/// 全量 (镜像名 → pids)，一次快照替代逐进程查询（进程状态快照用）。
pub fn all_image_pids() -> std::collections::HashMap<String, Vec<u32>> {
    let mut map: std::collections::HashMap<String, Vec<u32>> = std::collections::HashMap::new();
    for (pid, _, name) in imp::process_rows() {
        map.entry(name).or_default().push(pid);
    }
    map
}

/// 全量 (pid → LISTEN 端口)，一次取表替代逐端口查询（进程状态快照用）。
pub fn all_pid_ports() -> std::collections::HashMap<u32, Vec<u16>> {
    let mut map: std::collections::HashMap<u32, Vec<u16>> = std::collections::HashMap::new();
    for (_, port, pid) in imp::tcp_rows_listener() {
        map.entry(pid).or_default().push(port);
    }
    map
}

/// Windows 服务是否存在（等价 sc query 退出码 0；无需管理员权限）。
pub fn service_exists(name: &str) -> bool {
    imp::service_exists(name)
}

/// Windows 服务是否 RUNNING（等价 sc query STATE 行；无需管理员权限）。
pub fn service_running(name: &str) -> bool {
    imp::service_running(name)
}

// UAC 提权执行 .cmd 脚本（纯 Rust：ShellExecuteExW + runas verb，不经
// PowerShell）——等待完成返回进程退出码。
// ① UAC 被取消/拒绝：Err，且能精确区分（Win32 错误码 1223 ERROR_CANCELLED）；
// ② 提权执行：命令输出由脚本内重定向到日志文件（Start-Process 不继承管道、
//    输出全被吞掉的问题根除），脚本窗口 SW_HIDE 不闪黑窗。
pub fn runas_script(script_path: &std::path::Path) -> Result<i32, String> {
    imp::runas_script(script_path)
}

#[cfg(target_os = "windows")]
mod imp {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    };
    use windows_sys::Win32::Security::SC_HANDLE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
        SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    /// AF_INET（IPv4）——与原 netstat -p tcp 口径一致。
    const AF_INET: u32 = 2;
    /// MIB_TCP_STATE_LISTEN。
    const TCP_STATE_LISTEN: u32 = 2;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 全进程快照 (pid, ppid, image)；快照失败返回空。
    fn process_snapshot() -> Vec<(u32, u32, String)> {
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Vec::new();
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut out = Vec::new();
            if Process32FirstW(snap, &mut entry) != 0 {
                loop {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    out.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
                    if Process32NextW(snap, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            out
        }
    }

    /// 全量进程快照行 (pid, ppid, image)；快照失败返回空。
    pub fn process_rows() -> Vec<(u32, u32, String)> {
        process_snapshot()
    }

    pub fn image_pids(image: &str) -> Vec<u32> {
        process_snapshot()
            .into_iter()
            .filter(|(_, _, name)| name.eq_ignore_ascii_case(image))
            .map(|(pid, _, _)| pid)
            .collect()
    }

    pub fn image_of_pid(pid: u32) -> Option<String> {
        process_snapshot()
            .into_iter()
            .find(|(p, _, _)| *p == pid)
            .map(|(_, _, name)| name)
    }

    unsafe fn terminate(pid: u32) -> bool {
        // PROCESS_TERMINATE 即可 TerminateProcess；尽力打开，失败（权限/已退出）忽略
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h == 0 {
            return false;
        }
        let ok = TerminateProcess(h, 1) != 0;
        CloseHandle(h);
        ok
    }

    pub fn kill_tree(pid: u32) -> bool {
        let procs = process_snapshot();
        // 后代闭包：迭代扩张（覆盖多层子孙），从 pid 出发沿 ppid 反向收集
        let mut doomed = vec![pid];
        let mut grew = true;
        while grew {
            grew = false;
            for &(p, ppid, _) in &procs {
                if doomed.contains(&ppid) && !doomed.contains(&p) {
                    doomed.push(p);
                    grew = true;
                }
            }
        }
        let mut any = false;
        for p in doomed {
            if unsafe { terminate(p) } {
                any = true;
            }
        }
        any
    }

    /// GetExtendedTcpTable 取 TCP 表，返回 (state, local_port, owning_pid) 列表。
    fn tcp_rows(
        table_class: windows_sys::Win32::NetworkManagement::IpHelper::TCP_TABLE_CLASS,
    ) -> Vec<(u32, u16, u32)> {
        unsafe {
            let mut size: u32 = 0;
            // 首调取尺寸（预期 ERROR_INSUFFICIENT_BUFFER）
            let _ =
                GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, AF_INET, table_class, 0);
            if size == 0 {
                return Vec::new();
            }
            let mut buf = vec![0u8; size as usize];
            let ret = GetExtendedTcpTable(
                buf.as_mut_ptr() as *mut _,
                &mut size,
                0,
                AF_INET,
                table_class,
                0,
            );
            if ret != 0 && ret != ERROR_INSUFFICIENT_BUFFER {
                return Vec::new();
            }
            let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
            let rows =
                std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
            rows.iter()
                .map(|r| {
                    // dwLocalPort 为网络字节序：高低位换回主机序
                    let port = ((r.dwLocalPort & 0xff) << 8) | ((r.dwLocalPort >> 8) & 0xff);
                    (r.dwState, port as u16, r.dwOwningPid)
                })
                .collect()
        }
    }

    pub fn listening_port_pids(port: u16) -> Vec<u32> {
        tcp_rows(TCP_TABLE_OWNER_PID_LISTENER)
            .into_iter()
            .filter(|(state, p, _)| *state == TCP_STATE_LISTEN && *p == port)
            .map(|(_, _, pid)| pid)
            .collect()
    }

    /// 全量 LISTENING TCP 行 (state, port, pid)——进程状态快照用。
    pub fn tcp_rows_listener() -> Vec<(u32, u16, u32)> {
        tcp_rows(TCP_TABLE_OWNER_PID_LISTENER)
    }

    /// 打开服务管理器 + 服务句柄；任一步失败返回 None（句柄由调用方关闭）。
    /// 0.52 的 SC_HANDLE 为 isize，0 = 打开失败。
    unsafe fn open_service(name: &str, access: u32) -> Option<SC_HANDLE> {
        let mgr = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if mgr == 0 {
            return None;
        }
        let svc_name = wide(name);
        let svc = OpenServiceW(mgr, svc_name.as_ptr(), access);
        CloseServiceHandle(mgr);
        if svc == 0 {
            None
        } else {
            Some(svc)
        }
    }

    pub fn service_exists(name: &str) -> bool {
        unsafe {
            match open_service(name, SERVICE_QUERY_STATUS) {
                Some(svc) => {
                    CloseServiceHandle(svc);
                    true
                }
                None => false,
            }
        }
    }

    pub fn service_running(name: &str) -> bool {
        unsafe {
            let Some(svc) = open_service(name, SERVICE_QUERY_STATUS) else {
                return false;
            };
            let mut ssp: SERVICE_STATUS_PROCESS = std::mem::zeroed();
            let mut needed: u32 = 0;
            let ok = QueryServiceStatusEx(
                svc,
                SC_STATUS_PROCESS_INFO,
                &mut ssp as *mut _ as *mut u8,
                std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            );
            CloseServiceHandle(svc);
            ok != 0 && ssp.dwCurrentState == SERVICE_RUNNING
        }
    }

    /// ShellExecuteExW runas 提权执行脚本；UAC 取消时报 ERROR_CANCELLED(1223)。
    pub fn runas_script(script_path: &std::path::Path) -> Result<i32, String> {
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, WaitForSingleObject, INFINITE,
        };
        use windows_sys::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        };
        // 临时 wide 缓冲必须先绑定：指针要活到 ShellExecuteExW 返回之后
        let verb = wide("runas");
        let file = wide("cmd.exe");
        let params = wide(&format!("/c \"{}\"", script_path.display()));
        unsafe {
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.fMask = SEE_MASK_NOCLOSEPROCESS;
            info.lpVerb = verb.as_ptr();
            info.lpFile = file.as_ptr();
            info.lpParameters = params.as_ptr();
            info.nShow = 0; // SW_HIDE：脚本的 cmd 窗口不弹（UAC 确认框是系统 UI，照常显示）
            if ShellExecuteExW(&mut info) == 0 {
                let err = std::io::Error::last_os_error();
                return Err(if err.raw_os_error() == Some(1223) {
                    "UAC 提权被取消或拒绝（用户点了「否」）".to_string()
                } else {
                    format!("提权启动失败：{err}")
                });
            }
            let h = info.hProcess;
            if h == 0 {
                return Err("提权成功但未获取到进程句柄".into());
            }
            WaitForSingleObject(h, INFINITE);
            let mut code: u32 = 0;
            GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            Ok(code as i32)
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    // 非 Windows（开发机）：与旧「系统命令不存在」行为一致的空实现。
    // 调用点均在 cfg(windows) 分支，此处仅保证编译与测试通过。
    pub fn image_pids(_image: &str) -> Vec<u32> {
        Vec::new()
    }
    pub fn process_rows() -> Vec<(u32, u32, String)> {
        Vec::new()
    }
    pub fn tcp_rows_listener() -> Vec<(u32, u16, u32)> {
        Vec::new()
    }
    pub fn image_of_pid(_pid: u32) -> Option<String> {
        None
    }
    pub fn kill_tree(_pid: u32) -> bool {
        false
    }
    pub fn listening_port_pids(_port: u16) -> Vec<u32> {
        Vec::new()
    }
    pub fn service_exists(_name: &str) -> bool {
        false
    }
    pub fn service_running(_name: &str) -> bool {
        false
    }
    pub fn runas_script(_script_path: &std::path::Path) -> Result<i32, String> {
        Err("提权执行仅支持 Windows 目标机".into())
    }
}
