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

/// 全部进程 PID（Toolhelp 快照；命令行全量采集等场景用）。
pub fn all_pids() -> Vec<u32> {
    imp::process_rows()
        .into_iter()
        .map(|(pid, _, _)| pid)
        .collect()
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

// ===== 服务写操作（应用整体 requireAdministrator 后本进程即有权限，
// 直接 SCM API，不再经 cmd/net/sc 提权脚本） =====

/// 删除 Windows 服务注册（等价 sc delete；失败返回 Err，成败以复核为准）。
pub fn service_delete(name: &str) -> Result<(), String> {
    imp::service_delete(name)
}

/// 启动 Windows 服务（等价 net start）。仅发起，成败以调用方复核为准。
pub fn service_start(name: &str) -> Result<(), String> {
    imp::service_start(name)
}

/// 停止 Windows 服务（等价 net stop）。仅发起，成败以调用方复核为准。
pub fn service_stop(name: &str) -> Result<(), String> {
    imp::service_stop(name)
}

/// 查询服务 (dwCurrentState, dwWin32ExitCode)。仅 Windows；非 Windows 返回 None。
pub fn service_status(name: &str) -> Option<(u32, u32)> {
    imp::service_status(name)
}

/// SCM 服务失败事件日志（7000/7009/7031/7034 中含服务名的摘要行）。
/// 仅 Windows；非 Windows 返回空。
pub fn service_event_log_recent(name: &str, max: usize) -> Vec<String> {
    imp::service_event_log_recent(name, max)
}

/// 服务真实启动命令（QueryServiceConfig → lpBinaryPathName，含 --defaults-file）。
/// 仅 Windows；非 Windows 返回 None。
pub fn service_config_path(name: &str) -> Option<String> {
    imp::service_config_path(name)
}

/// 用系统默认处理器打开 URL/文件（ShellExecuteExW verb=open，等价双击）。
pub fn open_url(target: &str) -> Result<(), String> {
    imp::open_url(target)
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

    /// DELETE 访问权（Win32 标准常量）。
    const DELETE_ACCESS: u32 = 0x0001_0000;

    pub fn service_delete(name: &str) -> Result<(), String> {
        use windows_sys::Win32::System::Services::DeleteService;
        unsafe {
            let Some(svc) = open_service(name, DELETE_ACCESS) else {
                return Err(format!("打开服务 {name} 失败（不存在或无权限）"));
            };
            let ok = DeleteService(svc);
            let err = std::io::Error::last_os_error();
            CloseServiceHandle(svc);
            if ok == 0 {
                return Err(format!("删除服务 {name} 失败：{err}"));
            }
            Ok(())
        }
    }

    pub fn service_start(name: &str) -> Result<(), String> {
        use windows_sys::Win32::System::Services::{StartServiceW, SERVICE_START};
        unsafe {
            let Some(svc) = open_service(name, SERVICE_START | SERVICE_QUERY_STATUS) else {
                return Err(format!("打开服务 {name} 失败（不存在或无权限）"));
            };
            let ok = StartServiceW(svc, 0, std::ptr::null());
            let err = std::io::Error::last_os_error();
            CloseServiceHandle(svc);
            if ok == 0 {
                return Err(format!("启动服务 {name} 失败：{err}"));
            }
            Ok(())
        }
    }

    /// 查询服务当前状态：Some((dwCurrentState, dwWin32ExitCode))。
    /// START_PENDING(4)/STOP_PENDING(5) 说明操作仍在过渡（InnoDB 恢复可达数分钟）；
    /// STOPPED(1) + exit 1067 = 进程意外终止（数据文件损坏/端口占用/配置错误）。
    pub fn service_status(name: &str) -> Option<(u32, u32)> {
        use windows_sys::Win32::System::Services::{QueryServiceStatus, SERVICE_STATUS};
        unsafe {
            let svc = open_service(name, SERVICE_QUERY_STATUS)?;
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            let ok = QueryServiceStatus(svc, &mut status);
            CloseServiceHandle(svc);
            if ok == 0 {
                return None;
            }
            Some((status.dwCurrentState, status.dwWin32ExitCode))
        }
    }

    /// 读取 System 事件日志中 SCM 的服务失败事件（7000=启动失败、7009=超时、
    /// 7031=意外终止、7034=反复崩溃），过滤包含服务名的最近 max 条。
    /// 这是 SCM「进程已退出」时 Windows 侧的第一现场——退出码之外唯一权威
    /// 诊断源。纯 Rust wevtapi（EvtQuery/EvtNext/EvtRender），不经 wevtutil。
    /// 返回形如 "[2026-12-14T02:05:56Z] MySQL80 …错误文本" 的摘要行。
    pub fn service_event_log_recent(name: &str, max: usize) -> Vec<String> {
        use windows_sys::Win32::System::EventLog::{
            EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection,
            EvtQueryTolerateQueryErrors, EvtRender, EvtRenderEventXml,
        };
        // windows-sys 0.52 未导出 EvtQueryXPath（=4，EvtQuery 的 XPath 标志）
        const EVT_QUERY_XPATH: u32 = 4;
        const EVTX_MAX: usize = 20;
        let lower_name = name.to_lowercase();
        let channel = wide("System");
        let xpath =
            wide("Event/System[EventID=7000 or EventID=7009 or EventID=7031 or EventID=7034]");
        unsafe {
            // 反向遍历（最新在前）+ 容忍查询错误（EVT_HANDLE 在 0.52 为 isize）
            let q = EvtQuery(
                0,
                channel.as_ptr(),
                xpath.as_ptr(),
                EvtQueryChannelPath
                    | EVT_QUERY_XPATH
                    | EvtQueryReverseDirection
                    | EvtQueryTolerateQueryErrors,
            );
            if q == 0 {
                return Vec::new();
            }
            let mut handles = [0isize; EVTX_MAX];
            let mut returned = 0u32;
            let ok = EvtNext(
                q,
                EVTX_MAX as u32,
                handles.as_mut_ptr(),
                2000,
                0,
                &mut returned,
            );
            EvtClose(q);
            if ok == 0 || returned == 0 {
                return Vec::new();
            }
            let mut out: Vec<String> = Vec::new();
            for h in handles.iter().take(returned as usize) {
                let mut used = 0u32;
                let mut _pc = 0u32;
                // 首调取缓冲大小（buffer 传 null）
                let _ = EvtRender(
                    0,
                    *h,
                    EvtRenderEventXml,
                    0,
                    std::ptr::null_mut(),
                    &mut used,
                    &mut _pc,
                );
                if used == 0 {
                    EvtClose(*h);
                    continue;
                }
                let mut buf = vec![0u16; (used as usize / 2) + 1];
                let r = EvtRender(
                    0,
                    *h,
                    EvtRenderEventXml,
                    (buf.len() * 2) as u32,
                    buf.as_mut_ptr().cast(),
                    &mut used,
                    &mut _pc,
                );
                EvtClose(*h);
                if r == 0 {
                    continue;
                }
                let xml = String::from_utf16_lossy(&buf[..used as usize / 2]);
                // 服务键名或显示名都可能出现——统一小写匹配
                if !xml.to_lowercase().contains(&lower_name) {
                    continue;
                }
                let time = xml_attr(&xml, "SystemTime");
                let datas = xml_values(&xml, "Data").join(" | ");
                out.push(format!("[{time}] {datas}"));
                if out.len() >= max {
                    break;
                }
            }
            out
        }
    }

    /// 事件 XML 中 attr="…" 属性值（SystemTime 等）。
    fn xml_attr(xml: &str, attr: &str) -> String {
        for q in ['"', '\''] {
            let pat = format!("{attr}={q}");
            if let Some(i) = xml.find(&pat) {
                let rest = &xml[i + pat.len()..];
                if let Some(end) = rest.find(q) {
                    return rest[..end].to_string();
                }
            }
        }
        String::new()
    }

    /// 事件 XML 中 <tag …>value</tag> 的全部值（SCM 事件的 param1/param2…）。
    fn xml_values(xml: &str, tag: &str) -> Vec<String> {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut out = Vec::new();
        let mut cursor = 0usize;
        while let Some(i) = xml[cursor..].find(&open) {
            let start = cursor + i;
            let Some(gt) = xml[start..].find('>') else {
                break;
            };
            let body_start = start + gt + 1;
            let Some(end) = xml[body_start..].find(&close) else {
                break;
            };
            out.push(xml[body_start..body_start + end].to_string());
            cursor = body_start + end + close.len();
        }
        out
    }

    /// 查询服务真实启动命令（QueryServiceConfig → lpBinaryPathName）。
    /// 这是 Windows 眼中该服务的实际启动方式——含 mysqld 的
    /// --defaults-file=...。2026-12-14 线上实证：按 registry 假设的安装目录
    /// 找不到 data/*.err，退出码 0 且无事件——必须以 SCM 登记的配置为准。
    pub fn service_config_path(name: &str) -> Option<String> {
        use windows_sys::Win32::System::Services::{
            QueryServiceConfigW, QUERY_SERVICE_CONFIGW, SERVICE_QUERY_CONFIG,
        };
        unsafe {
            let svc = open_service(name, SERVICE_QUERY_CONFIG)?;
            let mut need = 0u32;
            let _ = QueryServiceConfigW(svc, std::ptr::null_mut(), 0, &mut need);
            if need == 0 {
                CloseServiceHandle(svc);
                return None;
            }
            let mut buf = vec![0u8; need as usize];
            let mut ret = 0u32;
            let ok = QueryServiceConfigW(
                svc,
                buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW,
                need,
                &mut ret,
            );
            let out = if ok != 0 {
                let cfg = &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW);
                let p = cfg.lpBinaryPathName;
                let mut len = 0usize;
                while *p.add(len) != 0 {
                    len += 1;
                }
                Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, len)))
            } else {
                None
            };
            CloseServiceHandle(svc);
            out
        }
    }

    pub fn service_stop(name: &str) -> Result<(), String> {
        use windows_sys::Win32::System::Services::{
            ControlService, SERVICE_CONTROL_STOP, SERVICE_STOP,
        };
        unsafe {
            let Some(svc) = open_service(name, SERVICE_STOP | SERVICE_QUERY_STATUS) else {
                return Err(format!("打开服务 {name} 失败（不存在或无权限）"));
            };
            let mut status: windows_sys::Win32::System::Services::SERVICE_STATUS =
                std::mem::zeroed();
            let ok = ControlService(svc, SERVICE_CONTROL_STOP, &mut status);
            let err = std::io::Error::last_os_error();
            CloseServiceHandle(svc);
            if ok == 0 {
                return Err(format!("停止服务 {name} 失败：{err}"));
            }
            Ok(())
        }
    }

    /// ShellExecuteExW verb=open 打开 URL（系统默认浏览器/关联程序）。
    pub fn open_url(target: &str) -> Result<(), String> {
        use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SHELLEXECUTEINFOW};
        let verb = wide("open");
        let file = wide(target);
        unsafe {
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            info.lpVerb = verb.as_ptr();
            info.lpFile = file.as_ptr();
            info.nShow = 1; // SW_SHOWNORMAL
            if ShellExecuteExW(&mut info) == 0 {
                let err = std::io::Error::last_os_error();
                return Err(format!("打开 {target} 失败：{err}"));
            }
            Ok(())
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
    pub fn service_delete(_name: &str) -> Result<(), String> {
        Err("服务管理仅支持 Windows 目标机".into())
    }
    pub fn service_start(_name: &str) -> Result<(), String> {
        Err("服务管理仅支持 Windows 目标机".into())
    }
    pub fn service_status(_name: &str) -> Option<(u32, u32)> {
        None
    }
    pub fn service_event_log_recent(_name: &str, _max: usize) -> Vec<String> {
        Vec::new()
    }
    pub fn service_config_path(_name: &str) -> Option<String> {
        None
    }
    pub fn service_stop(_name: &str) -> Result<(), String> {
        Err("服务管理仅支持 Windows 目标机".into())
    }
    pub fn open_url(_target: &str) -> Result<(), String> {
        Err("打开 URL 仅支持 Windows 目标机".into())
    }
}
