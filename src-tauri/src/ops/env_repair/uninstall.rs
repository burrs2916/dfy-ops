//! 卸载管线：停止服务 → 注销服务 → 备份数据 → 卸载（MSI 静默 / 免安装目录清理）。

use std::sync::Arc;

#[cfg(target_os = "windows")]
use super::{finish, managed_java_home, remove_user_path_entry, service_spec, JDK_MANAGED_HOME};
use super::{EnvCache, RepairState};

// ===== 卸载 / 维护（mysql/redis：停服务 → 注销服务 → 可选删目录；java：MSI 静默卸载） =====

/// Windows 服务是否存在（SCM API 直查；探测无需管理员权限）。
pub fn service_exists(svc: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::win_api::service_exists(svc)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = svc;
        false
    }
}

/// 服务是否处于 RUNNING（SCM API 直查；探测无需管理员权限）。
pub fn service_running(svc: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        crate::win_api::service_running(svc)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = svc;
        false
    }
}

/// DisplayName 是否像 Java/JDK MSI 产品（避免 "JavaScript ..." 之类误伤）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn java_product_name(display: &str) -> bool {
    let d = display.to_lowercase();
    d.contains("temurin")
        || d.contains("adoptium")
        || d.contains("openjdk")
        || d.contains("jdk")
        || d.contains("jre")
        || (d.contains("java")
            && (d.contains("se ") || d.contains("update") || d.contains("development")))
}

/// DisplayName 是否为 MySQL MSI 产品（MySQL Installer 装的 Server/Connector 等）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn mysql_product_name(display: &str) -> bool {
    display.to_lowercase().contains("mysql")
}

/// 从 MSI 形态的 UninstallString 提取产品码 {GUID}；非 msiexec 条目返回 None。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn extract_msi_guid(uninstall_string: &str) -> Option<String> {
    let s = uninstall_string.trim();
    if !s.to_lowercase().contains("msiexec") {
        return None;
    }
    let start = s.find('{')?;
    let end = s.find('}')?;
    (end > start).then(|| s[start..=end].to_string())
}

/// 按名称过滤枚举注册表卸载条目里的 MSI 产品（DisplayName + 产品码 {GUID}）。
/// java/mysql 的「完全清理」共用：对机器上已有的外部 MSI 安装也能静默卸载干净。
#[cfg(target_os = "windows")]
fn msi_uninstall_entries(pred: fn(&str) -> bool) -> Vec<(String, String)> {
    use winreg::enums::HKEY_LOCAL_MACHINE;
    use winreg::RegKey;
    let mut out: Vec<(String, String)> = Vec::new();
    for sub in [
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall",
        r"SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall",
    ] {
        let Ok(root) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(sub) else {
            continue;
        };
        for name in root.enum_keys().flatten() {
            let Ok(k) = root.open_subkey(&name) else {
                continue;
            };
            let dn = k.get_value::<String, _>("DisplayName").unwrap_or_default();
            if dn.is_empty() || !pred(&dn) {
                continue;
            }
            let us = k
                .get_value::<String, _>("UninstallString")
                .unwrap_or_default();
            if let Some(guid) = extract_msi_guid(&us) {
                if !out.iter().any(|(_, g)| g == &guid) {
                    out.push((dn, guid));
                }
            }
        }
    }
    out
}

/// 注册表卸载条目里的 Java MSI 产品（Temurin/Adoptium/Oracle/Microsoft OpenJDK 等）；
/// zip 免安装版没有卸载条目，自然不在列表（那类卸载 = 删平台目录 + 清 JAVA_HOME）。
#[cfg(target_os = "windows")]
pub fn java_msi_entries() -> Vec<(String, String)> {
    msi_uninstall_entries(java_product_name)
}

/// MSI 安装的 java 版本标签（卡片展示用）：从第一条 DisplayName 提取首个
/// 纯数字词，如 "Eclipse Temurin JRE 21 (x64)" → "21"、"Java 8 Update 301"
/// → "8"。无条目或无法解析返回 None。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn java_msi_version_label() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let entries = java_msi_entries();
        let dn = entries.first()?.0.clone();
        dn.split(|c: char| !c.is_ascii_digit())
            .find(|p| !p.is_empty())
            .map(String::from)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// 注册表卸载条目里的 MySQL MSI 产品（完全清理用：平台卸载时一并静默卸载）。
#[cfg(target_os = "windows")]
pub fn mysql_msi_entries() -> Vec<(String, String)> {
    msi_uninstall_entries(mysql_product_name)
}

/// 非 Windows：无 MSI 注册表，恒为空（卸载入口在 start_uninstall 已按平台挡住）。
#[cfg(not(target_os = "windows"))]
pub fn java_msi_entries() -> Vec<(String, String)> {
    Vec::new()
}

/// 非 Windows：恒为空。
#[cfg(not(target_os = "windows"))]
pub fn mysql_msi_entries() -> Vec<(String, String)> {
    Vec::new()
}

/// 卸载任务（维护）：mysql/redis = 停止并注销 Windows 服务，可选删除安装目录
/// （含数据——必须由用户在弹窗里显式勾选，数据库数据删除后不可恢复）；
/// java = 枚举注册表 MSI 条目后 msiexec /x 静默卸载（remove_data 不适用）。
/// mysql 勾选删数据时，删除前先自动备份全部非系统数据库为单个 SQL 文件
/// （表结构+数据+例程，落 <config_dir>/backups；备份失败中止删除，数据分毫不动）。
/// install_dir 与安装管线同源（服务注册表 installDir），保证装、卸口径一致。
/// 成败以执行后的重探为准（服务不存在时 net stop/sc delete 的报错与退出码不作数）。
#[cfg(target_os = "windows")]
pub fn start_uninstall(
    target: &'static str,
    remove_data: bool,
    install_dir: String,
    config_dir: String,
    procs: Arc<crate::ops::process::ProcManager>,
    env_cache: EnvCache,
    state: Arc<RepairState>,
) -> Result<(), String> {
    if !matches!(
        target,
        "mysql"
            | "redis"
            | "java"
            | "nginx"
            | "dfy-backend"
            | "dfy-ui"
            | "edge-conductor"
            | "gateway-console"
            | "greptime"
            | "dfy-spatial"
    ) {
        return Err(format!(
            "{} 不支持平台内卸载（当前覆盖 MySQL/Redis/Java/Nginx/DFY 后端/DFY 前端/边缘计算/Gateway Console/GreptimeDB 时序库/空间数据系统），请使用 AI 方案或控制面板手动卸载",
            crate::ops::resource::target_label(target)
        ));
    }
    {
        let mut job = state.job.lock().unwrap();
        if job.running {
            return Err("已有修复任务在执行，请等待其完成".into());
        }
        job.running = true;
        job.target = Some(target.into());
        job.op = "uninstall".into();
        job.stage = "uninstall".into();
        job.ok = None;
        job.error = None;
        job.logs.clear();
    }
    tokio::spawn(async move {
        run_uninstall(
            state,
            target,
            remove_data,
            install_dir,
            config_dir,
            procs,
            env_cache,
        )
        .await;
    });
    Ok(())
}

/// 非 Windows：卸载管线仅在 Windows 目标机可用。
#[cfg(not(target_os = "windows"))]
pub fn start_uninstall(
    target: &'static str,
    _remove_data: bool,
    _install_dir: String,
    _config_dir: String,
    _procs: Arc<crate::ops::process::ProcManager>,
    _env_cache: EnvCache,
    _state: Arc<RepairState>,
) -> Result<(), String> {
    Err(format!(
        "平台内卸载仅支持 Windows 目标机，{} 请手动卸载",
        crate::ops::resource::target_label(target)
    ))
}

/// dfy-spatial（Tauri/NSIS 桌面应用）卸载（Windows）：先关在跑的应用（否则
/// 卸载器删不掉被占用的 exe），再按卸载注册表 QuietUninstallString /
/// UninstallString（+ /S）UAC 静默执行——与安装链路同一 Start-Process 语义。
/// 成败以复核「卸载条目消失」为准（与安装探测 appdetect 同一事实来源）。
/// remove_data = 连本机应用数据（地图/图标/背景等）与安装目录残留一起删。
#[cfg(target_os = "windows")]
async fn run_nsis_app_uninstall(
    state: Arc<RepairState>,
    remove_data: bool,
    install_dir: String,
    config_dir: String,
    env_cache: EnvCache,
) {
    use std::time::Instant;
    let label = crate::ops::resource::target_label("dfy-spatial");
    let t0 = Instant::now();
    state.log(format!(
        "开始卸载 {label}（NSIS 卸载器，静默模式，需 UAC 确认）"
    ));
    state.patch(|j| j.stage = "uninstall".into());

    // 服务定义取产品名/进程名（services.toml 覆盖优先，与检测同一事实来源）
    let def = crate::ops::registry::services_with_override(std::path::Path::new(&config_dir))
        .into_iter()
        .find(|d| d.id == "dfy-spatial");
    let (products, names) = def
        .map(|d| (d.product_names, d.process_names))
        .unwrap_or_default();
    if products.is_empty() && names.is_empty() {
        finish(
            state.clone(),
            env_cache,
            false,
            format!("{label} 服务定义缺失，无法定位卸载条目"),
        )
        .await;
        return;
    }

    // 1) 应用在跑先关掉——否则卸载器删不掉被占用的主程序
    {
        let n = names.clone();
        let acted =
            tokio::task::spawn_blocking(move || crate::ops::appdetect::kill_app_processes(&n))
                .await
                .unwrap_or(false);
        if acted {
            state.log("应用正在运行 → 已结束应用进程");
        }
    }

    // 2) 卸载注册表取卸载命令
    let entry = {
        let p = products.clone();
        tokio::task::spawn_blocking(move || crate::ops::appdetect::uninstall_entry(&p))
            .await
            .ok()
            .flatten()
    };
    let Some(entry) = entry else {
        finish(
            state.clone(),
            env_cache,
            false,
            format!("卸载注册表未找到 {label} 的卸载条目（可能未安装或已卸载）"),
        )
        .await;
        return;
    };
    let cmd = if !entry.quiet_cmd.trim().is_empty() {
        entry.quiet_cmd.clone()
    } else if !entry.uninstall_cmd.trim().is_empty() {
        format!("{} /S", entry.uninstall_cmd)
    } else {
        finish(
            state.clone(),
            env_cache,
            false,
            format!("{label} 卸载条目缺少 UninstallString，请到控制面板手动卸载"),
        )
        .await;
        return;
    };
    state.log(format!("执行卸载器：{cmd}"));

    // 3) 静默执行（应用整体管理员：子进程继承 token，直接执行——
    //    原 Start-Process -Verb RunAs 提权脚本；raw_arg 保持参数串语义）
    let (prog, args) = super::install::split_program_args(&cmd);
    let prog = prog.to_string();
    let args = args.to_string();
    let out = tokio::task::spawn_blocking(move || {
        use std::os::windows::process::CommandExt;
        let mut c = crate::win_cmd::std_cmd(&prog);
        if !args.is_empty() {
            c.raw_arg(&args);
        }
        c.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
    })
    .await
    .unwrap_or_else(|e| Err(std::io::Error::other(format!("执行线程失败：{e}"))));

    // 4) 复核：卸载条目消失才算成功（UAC 被拒 / 卸载器失败都不误报）
    let mut ok = false;
    let mut err = String::new();
    match out {
        Ok(o) if o.status.success() || o.status.code().is_none() => {
            for _ in 0..30 {
                let p = products.clone();
                let installed = tokio::task::spawn_blocking(move || {
                    crate::ops::appdetect::is_installed(&p, &[])
                })
                .await
                .unwrap_or(true);
                if !installed {
                    ok = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            if !ok {
                err = format!(
                    "{label} 卸载命令已执行但卸载条目仍在（UAC 可能被拒绝，或卸载器需要交互确认）"
                );
            }
        }
        Ok(o) => {
            err = format!(
                "卸载器执行失败（退出码 {}）：{}",
                o.status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "?".into()),
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        Err(e) => err = format!("卸载器启动失败：{e}"),
    }

    // 5) remove_data：连本机应用数据与安装残留一起删（默认不勾选）
    if ok && remove_data {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let data_dir = std::path::Path::new(&appdata).join("com.dfy.spatialdata-system");
            if data_dir.exists() {
                match std::fs::remove_dir_all(&data_dir) {
                    Ok(_) => state.log(format!("已删除应用数据目录：{}", data_dir.display())),
                    Err(e) => state.log(format!(
                        "⚠ 删除应用数据目录失败：{e}（目录被占用，可重启后手动删）"
                    )),
                }
            }
        }
        if !install_dir.is_empty() && std::path::Path::new(&install_dir).exists() {
            match std::fs::remove_dir_all(&install_dir) {
                Ok(_) => state.log(format!("已清理安装目录残留：{install_dir}")),
                Err(e) => state.log(format!("⚠ 安装目录残留清理失败：{e}")),
            }
        }
    }
    if ok {
        state.log(format!(
            "{label} 已卸载（用时 {:.0}s{}）",
            t0.elapsed().as_secs(),
            if remove_data {
                "，含本机数据"
            } else {
                ""
            }
        ));
    }
    crate::ops_events::record(
        "repair",
        "dfy-spatial",
        "uninstall",
        ok,
        if ok {
            "NSIS 静默卸载"
        } else {
            err.as_str()
        },
    );
    finish(state, env_cache, ok, err).await;
}

/// dfy-backend / dfy-ui 通用卸载：无服务注册、无 MSI 条目，产物是「平台进程 + 目录」。
/// - dfy-backend：先停平台拉起的 java 进程树（不误伤其他 Java 程序），再删目录
/// - dfy-ui：纯目录删除（nginx root 指向它，卸载后页面 404——日志提示）
///
/// 成败以复核为准：目录不存在 = 成功。
#[cfg(target_os = "windows")]
async fn run_flat_dir_uninstall(
    state: Arc<RepairState>,
    target: &'static str,
    install_dir: String,
    // gateway-console 静态托管的 Nginx 安装目录（卸载 = 摘除 nginx.conf 里
    // 的 4200 托管块，由调用方按带覆盖的注册表算好传入）
    nginx_dir: String,
    procs: Arc<crate::ops::process::ProcManager>,
    env_cache: EnvCache,
) {
    use crate::ops::resource::target_label;
    let label = target_label(target);
    let is_backend = target == "dfy-backend";
    let is_gateway = target == "gateway-console";

    // 前置探测：目录与进程现状（用户在卸载前看清要删什么）
    let dir_exists = std::path::Path::new(&install_dir).is_dir();
    // 运行态探测端口：backend 48085 / gateway 4200（dfy-ui 是纯静态目录，无监听端口）
    let watch_port: Option<u16> = if is_backend {
        Some(48085)
    } else if is_gateway {
        Some(4200)
    } else {
        None
    };
    let port_up = watch_port
        .map(|p| crate::api::handlers_repair::port_holder(p).is_some())
        .unwrap_or(false);
    state.log(format!("开始卸载 {label}（目录 {install_dir}）"));
    state.log(format!(
        "当前状态：安装目录 {}，{}",
        if dir_exists { "存在" } else { "不存在" },
        match watch_port {
            Some(p) => format!(
                "端口 {p} {}",
                if port_up {
                    if is_gateway {
                        "监听中（Nginx 托管，将摘除托管配置）"
                    } else {
                        "监听中（将先停止）"
                    }
                } else {
                    "未监听"
                }
            ),
            None => "静态目录（无监听端口）".to_string(),
        }
    ));
    if !dir_exists {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 {label} 的安装痕迹（目录 {install_dir} 不存在），无需卸载"),
        )
        .await;
        return;
    }
    if is_backend {
        state.log(
            "提示：卸载后 Nginx 反代 /admin-api/ 将返回 502，前端页面不可用（重新安装后恢复）",
        );
    } else if is_gateway {
        state.log("提示：卸载后边缘网关控制台（4200）页面将不可用（重新安装后恢复）");
    } else {
        state.log("提示：卸载后 Nginx 的 root 指向目录消失，前端页面将返回 404（重新安装后恢复）");
    }

    state.patch(|j| j.stage = "uninstall".into());

    // dfy-backend 运行中：先停进程树（平台句柄精确杀；停止动作已写 debug.log）
    if is_backend {
        if port_up {
            state.log("后端运行中 → 先停止平台拉起的 Java 进程…");
            state.patch(|j| j.stage = "stop".into());
            // stop_deep：平台重启过/外部拉起时无句柄，按 48085 兜底强杀，
            // 否则卸载流程会带着一个杀不掉的运行中后端
            if let Err(e) = procs.stop_deep("dfy-backend", &[48085]) {
                state.log(format!(
                    "停止指令执行失败：{e}（目录删除后进程自然失去工作目录，复核仍会确认 48085）"
                ));
            }
        } else {
            state.log("后端未在运行，跳过进程停止");
        }
    } else if is_gateway {
        // 静态托管（Nginx :4200）：绝不能按端口 4200 杀进程——那是 nginx worker，
        // 杀了会连带打断 dfy-ui/后端反代。卸载 = 摘除托管配置并热加载（nginx 继续跑），
        // 4200 随目录删除一起停止服务；摘除失败不阻断删目录，如实落日志
        state.log("Gateway Console 为静态托管 → 摘除 Nginx 4200 托管配置（Nginx 本身不停止）…");
        state.patch(|j| j.stage = "stop".into());
        let nd = nginx_dir.clone();
        let r = tokio::task::spawn_blocking(move || {
            crate::ops::env_repair::install::remove_nginx_gateway_console(&nd)
        })
        .await;
        match r {
            Ok(Ok(msg)) => state.log(msg),
            Ok(Err(e)) => state.log(format!(
                "摘除 Nginx 托管配置失败：{e}（目录照常删除；可手动清理 nginx.conf 中 gateway-console 标记块）"
            )),
            Err(e) => state.log(format!("摘除托管配置任务异常：{e}")),
        }
    }

    state.patch(|j| j.stage = "delete".into());
    // 删除前记录目录规模（文件数/字节数）：事后确认「删了什么、删干净没有」的唯一证据
    let scale = {
        let dir = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            fn walk(d: &std::path::Path, n: &mut u64, bytes: &mut u64, depth: u32) {
                if depth > 8 {
                    return;
                }
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            walk(&p, n, bytes, depth + 1);
                        } else if let Ok(m) = e.metadata() {
                            *n += 1;
                            *bytes += m.len();
                        }
                    }
                }
            }
            let mut n = 0u64;
            let mut bytes = 0u64;
            walk(std::path::Path::new(&dir), &mut n, &mut bytes, 0);
            (n, bytes)
        })
        .await
        .unwrap_or((0, 0))
    };
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        "INFO",
        "uninstall",
        "pre_delete",
        &format!(
            "target={target} 待删除目录 {install_dir}：{scale0} 个文件 / {scale1} 字节",
            scale0 = scale.0,
            scale1 = scale.1
        ),
    );
    // 目录删除：应用整体管理员权限 → 纯 Rust 直接删（原 rmdir /s /q UAC 脚本）
    let dir_del = install_dir.clone();
    let run = tokio::task::spawn_blocking(move || {
        std::fs::remove_dir_all(&dir_del).map_err(|e| format!("{e}（{dir_del}）"))
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复核：目录消失 = 卸载成功 =====
    state.patch(|j| j.stage = "verify".into());
    let dir_gone = !std::path::Path::new(&install_dir).is_dir();
    let residue = is_backend && crate::api::handlers_repair::port_holder(48085).is_some();
    let dir = install_dir.clone();
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        if dir_gone { "INFO" } else { "ERROR" },
        "uninstall",
        target,
        &format!("复核：目录已删除={dir_gone} 后端残留监听={residue} dir={dir}"),
    );
    if dir_gone {
        state.log(format!("{label} 已卸载：安装目录已删除，安装痕迹清零"));
        if residue {
            state.log("警告：48085 仍有监听——可能存在非平台拉起的 Java 进程，请到任务管理器确认");
        }
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!(
                "卸载未完成：目录 {install_dir} 仍存在（可能被资源管理器占用），请关闭占用后重试"
            ),
        )
        .await;
    }
}

/// edge-conductor 卸载：无服务注册、无 MSI 条目——停 edgecd-daemon 进程 + 删目录。
/// greptimedb 时序库目录（greptime.exe + 数据）随安装目录一并删除，卸载前如实告知。
/// 运行态探测与复核统一按进程镜像 edgecd-daemon.exe（与 probe_target 同源）。
#[cfg(target_os = "windows")]
async fn run_edge_uninstall(
    state: Arc<RepairState>,
    install_dir: String,
    procs: Arc<crate::ops::process::ProcManager>,
    env_cache: EnvCache,
) {
    let label = crate::ops::resource::target_label("edge-conductor");

    // 前置探测：目录与进程现状（用户在卸载前看清要删什么）
    let dir_exists = std::path::Path::new(&install_dir).is_dir();
    let proc_up = crate::api::handlers_repair::image_running("edgecd-daemon.exe");
    state.log(format!("开始卸载 {label}（目录 {install_dir}）"));
    state.log(format!(
        "当前状态：安装目录 {}，edgecd-daemon 进程 {}",
        if dir_exists { "存在" } else { "不存在" },
        if proc_up {
            "运行中（将先停止）"
        } else {
            "未运行"
        }
    ));
    if !dir_exists {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 {label} 的安装痕迹（目录 {install_dir} 不存在），无需卸载"),
        )
        .await;
        return;
    }
    state.log("提示：卸载后边缘计算数据采集中断，greptimedb 时序库目录随安装目录一并删除");

    // 运行中：先停进程树（平台句柄精确杀；停止动作已写 debug.log）
    state.patch(|j| j.stage = "stop".into());
    if proc_up {
        state.log("边缘计算运行中 → 先停止 edgecd-daemon 进程…");
        // stop_deep：平台重启过/外部拉起时无句柄，按 8084/8085 兜底强杀
        if let Err(e) = procs.stop_deep("edge-conductor", &[8084, 8085]) {
            state.log(format!("停止指令执行失败：{e}（复核仍会确认进程镜像）"));
        }
    } else {
        state.log("边缘计算未在运行，跳过进程停止");
    }

    state.patch(|j| j.stage = "delete".into());
    // 删除前记录目录规模：事后确认「删了什么、删干净没有」的唯一证据
    let dir_for_scale = install_dir.clone();
    let scale = tokio::task::spawn_blocking(move || {
        fn walk(d: &std::path::Path, n: &mut u64, bytes: &mut u64, depth: u32) {
            if depth > 8 {
                return;
            }
            if let Ok(rd) = std::fs::read_dir(d) {
                for e in rd.flatten() {
                    let p = e.path();
                    if p.is_dir() {
                        walk(&p, n, bytes, depth + 1);
                    } else if let Ok(m) = e.metadata() {
                        *n += 1;
                        *bytes += m.len();
                    }
                }
            }
        }
        let mut n = 0u64;
        let mut bytes = 0u64;
        walk(std::path::Path::new(&dir_for_scale), &mut n, &mut bytes, 0);
        (n, bytes)
    })
    .await
    .unwrap_or((0, 0));
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        "INFO",
        "uninstall",
        "pre_delete",
        &format!(
            "target=edge-conductor 待删除目录 {install_dir}：{} 个文件 / {} 字节",
            scale.0, scale.1
        ),
    );
    // 目录删除：应用整体管理员权限 → 纯 Rust 直接删（原 rmdir /s /q UAC 脚本）
    let dir_del = install_dir.clone();
    let run = tokio::task::spawn_blocking(move || {
        std::fs::remove_dir_all(&dir_del).map_err(|e| format!("{e}（{dir_del}）"))
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复核：目录消失 + 进程消失 = 卸载成功 =====
    state.patch(|j| j.stage = "verify".into());
    let dir_gone = !std::path::Path::new(&install_dir).is_dir();
    let residue = crate::api::handlers_repair::image_running("edgecd-daemon.exe");
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        if dir_gone && !residue {
            "INFO"
        } else {
            "ERROR"
        },
        "uninstall",
        "edge-conductor",
        &format!("复核：目录已删除={dir_gone} 进程残留={residue} dir={install_dir}"),
    );
    if dir_gone {
        state.log(format!(
            "{label} 已卸载：安装目录已删除（含 greptimedb 时序库），安装痕迹清零"
        ));
        if residue {
            state.log(
                "警告：edgecd-daemon.exe 仍在运行——可能是非平台拉起的实例，请到任务管理器确认",
            );
        }
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!("卸载未完成：目录 {install_dir} 仍存在（可能被资源管理器/greptime.exe 占用），请关闭占用后重试"),
        )
        .await;
    }
}

/// GreptimeDB（捆绑时序库）单独卸载：停 greptime.exe 子进程 + 删 greptimedb 目录。
/// install_dir 由 registry_install_dir 特判指向 edge-conductor\greptimedb。
/// - 勾选「删除数据」时连 data/greptime 时序数据一并清（greptimedb.toml 的
///   data-home 落在 edge-conductor\data\greptime，取 install_dir 的父目录拼接）
/// - 卸载后边缘计算无法启动（greptime 是 edgecd-daemon 的启动依赖），日志如实提示
#[cfg(target_os = "windows")]
async fn run_greptimedb_uninstall(
    state: Arc<RepairState>,
    install_dir: String,
    remove_data: bool,
    env_cache: EnvCache,
) {
    let label = crate::ops::resource::target_label("greptime");

    // 前置探测：目录与子进程现状（用户在卸载前看清要删什么）
    let dir_exists = std::path::Path::new(&install_dir).is_dir();
    let proc_up = crate::api::handlers_repair::image_running("greptime.exe");
    state.log(format!("开始卸载 {label}（目录 {install_dir}）"));
    state.log(format!(
        "当前状态：时序库目录 {}，greptime 子进程 {}",
        if dir_exists { "存在" } else { "不存在" },
        if proc_up {
            "运行中（将先停止）"
        } else {
            "未运行"
        }
    ));
    if !dir_exists {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 {label} 的安装痕迹（目录 {install_dir} 不存在），无需卸载"),
        )
        .await;
        return;
    }
    state.log("提示：greptime 是边缘计算的启动依赖——卸载后边缘计算无法启动，需重新安装 GreptimeDB 或整个边缘计算");

    // 运行中：先停子进程（taskkill /t /f /im：连 edgecd-daemon 再拉起的实例一起清）
    state.patch(|j| j.stage = "stop".into());
    if proc_up {
        state.log("greptime 子进程运行中 → 先停止…");
        let kill = tokio::task::spawn_blocking(|| {
            let n = crate::win_api::kill_image("greptime.exe");
            Ok::<String, std::convert::Infallible>(format!("已结束 {n} 个 greptime.exe 进程树"))
        })
        .await;
        match kill {
            Ok(Ok(out)) => state.log(out),
            Ok(Err(e)) => state.log(format!("停止指令执行失败：{e}（复核仍会确认进程镜像）")),
            Err(e) => {
                finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
                return;
            }
        }
    } else {
        state.log("greptime 子进程未在运行，跳过停止");
    }

    // 勾选删数据：连 data/greptime 时序数据一起删（data 在 edge-conductor 目录下）
    if remove_data {
        let data_dir = std::path::Path::new(&install_dir)
            .parent()
            .map(|p| p.join("data").join("greptime"))
            .map(|p| p.to_string_lossy().to_string());
        if let Some(data_dir) = data_dir {
            if std::path::Path::new(&data_dir).is_dir() {
                state.patch(|j| j.stage = "delete_data".into());
                state.log(format!("勾选了删除数据 → 一并删除时序数据目录 {data_dir}"));
                // 纯 Rust 直接删（应用整体管理员，原 rmdir UAC 脚本）
                let data_del = data_dir.clone();
                let run = tokio::task::spawn_blocking(move || {
                    std::fs::remove_dir_all(&data_del).map_err(|e| format!("{e}（{data_del}）"))
                })
                .await;
                match run {
                    Ok(Ok(())) => {
                        let gone = !std::path::Path::new(&data_dir).is_dir();
                        state.log(if gone {
                            "时序数据目录已删除".to_string()
                        } else {
                            format!("警告：时序数据目录 {data_dir} 仍在（可能被占用），已保留")
                        });
                    }
                    Ok(Err(e)) => state.log(format!("数据目录清理命令返回：{e}（已保留）")),
                    Err(e) => {
                        finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
                        return;
                    }
                }
            } else {
                state.log("未发现时序数据目录（data/greptime），跳过数据清理");
            }
        }
    }

    state.patch(|j| j.stage = "delete".into());
    // greptimedb 目录删除：应用整体管理员 → 纯 Rust 直接删（原 rmdir UAC 脚本）
    let dir_del = install_dir.clone();
    let run = tokio::task::spawn_blocking(move || {
        std::fs::remove_dir_all(&dir_del).map_err(|e| format!("{e}（{dir_del}）"))
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复核：目录消失 + 子进程消失 = 卸载成功 =====
    state.patch(|j| j.stage = "verify".into());
    let dir_gone = !std::path::Path::new(&install_dir).is_dir();
    let residue = crate::api::handlers_repair::image_running("greptime.exe");
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        if dir_gone && !residue {
            "INFO"
        } else {
            "ERROR"
        },
        "uninstall",
        "greptime",
        &format!("复核：目录已删除={dir_gone} 进程残留={residue} dir={install_dir}"),
    );
    if dir_gone {
        state.log(format!("{label} 已卸载：时序库目录已删除，安装痕迹清零"));
        if residue {
            state.log("警告：greptime.exe 仍在运行——请到任务管理器手动结束后再重试");
        }
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!("卸载未完成：目录 {install_dir} 仍存在（可能被资源管理器/greptime.exe 占用），请关闭占用后重试"),
        )
        .await;
    }
}

/// 通用卸载分派：按 target 路由到各管线（java/nginx/dfy/edge/greptime/mysql/redis）。
#[cfg(target_os = "windows")]
async fn run_uninstall(
    state: Arc<RepairState>,
    target: &'static str,
    remove_data: bool,
    install_dir: String,
    config_dir: String,
    procs: Arc<crate::ops::process::ProcManager>,
    env_cache: EnvCache,
) {
    if target == "java" {
        run_java_uninstall(state, env_cache).await;
        return;
    }
    if target == "nginx" {
        run_nginx_uninstall(state, remove_data, install_dir, env_cache).await;
        return;
    }
    // dfy-spatial：Tauri/NSIS 桌面应用——关在跑的应用 + 注册表卸载器静默卸载，
    // 复核以卸载注册表条目消失为准（与安装探测同源）。
    if target == "dfy-spatial" {
        run_nsis_app_uninstall(state, remove_data, install_dir, config_dir, env_cache).await;
        return;
    }
    // dfy-backend / dfy-ui：无服务注册、无 MSI 条目——停平台进程 + 删目录即可。
    // dfy-backend 卸载后 nginx 反代 /admin-api/ 会 502；dfy-ui 卸载后 nginx root
    // 指向的目录消失，页面 404——都提示但不阻止（用户主动行为）。
    if matches!(target, "dfy-backend" | "dfy-ui" | "gateway-console") {
        // gateway 卸载要按带本机覆盖的注册表定位 Nginx 目录（摘 4200 托管块用）
        let nginx_dir =
            crate::ops::registry::services_with_override(std::path::Path::new(&config_dir))
                .into_iter()
                .find(|d| d.id == "nginx")
                .map(|d| d.install_dir)
                .unwrap_or_else(|| "C:/services/nginx".to_string());
        run_flat_dir_uninstall(state, target, install_dir, nginx_dir, procs, env_cache).await;
        return;
    }
    // edge-conductor：无服务注册、无 MSI 条目——停 edgecd-daemon 进程 + 删目录
    //（greptimedb 时序库目录随安装目录一并删除，卸载前如实告知）。
    if target == "edge-conductor" {
        run_edge_uninstall(state, install_dir, procs, env_cache).await;
        return;
    }
    // greptime：边缘计算的捆绑时序库——单独卸载 = 停 greptime.exe 子进程 +
    // 删 greptimedb 目录（install_dir 已由 registry_install_dir 特判指向
    // edge-conductor\greptimedb）；勾选删数据时连 data/greptime 时序数据一起清。
    // 注意：卸载后边缘计算无法启动（greptime 是它的启动依赖），日志如实提示。
    if target == "greptime" {
        run_greptimedb_uninstall(state, install_dir, remove_data, env_cache).await;
        return;
    }
    let label = crate::ops::resource::target_label(target);
    let (svc, _port) = service_spec(target).unwrap();
    state.log(format!(
        "开始卸载 {label}（服务 {svc}，目录 {install_dir}）"
    ));

    // ===== 数据安全闸门：mysql 勾选删数据时，先备份全部非系统数据库为 SQL 文件 =====
    // 备份失败 = 数据可能无法恢复 → 直接中止删除（数据分毫不动），绝无侥幸
    if target == "mysql" && remove_data {
        state.patch(|j| j.stage = "backup".into());
        state.log("即将删除数据目录——正在先把全部非系统数据库（表结构 + 数据 + 例程）备份为 SQL 文件（mysql/sys 等系统库跳过）…");
        let install_dir_for_backup = install_dir.clone();
        let config_dir_for_backup = config_dir.clone();
        let b = tokio::task::spawn_blocking(move || {
            backup_mysql_before_delete(&install_dir_for_backup, &config_dir_for_backup)
        })
        .await;
        match b {
            Ok(Ok(Some(path))) => {
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                state.log(format!(
                    "备份完成：{path}（{} KB）。删除后可在「数据库运维 → 服务器 → 备份与恢复」用该文件一键恢复业务数据",
                    size / 1024
                ));
            }
            Ok(Ok(None)) => {
                state.log("实例中没有非系统数据库，无需备份，继续删除");
            }
            Ok(Err(e)) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("数据备份失败，已中止删除（数据未受影响）：{e}"),
                )
                .await;
                return;
            }
            Err(e) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("备份任务异常，已中止删除：{e}"),
                )
                .await;
                return;
            }
        }
    }

    // MySQL「完全清理」：机器上可能有外部 MSI 安装（MySQL Installer 装的 Server），
    // 一并枚举后静默卸载，不留注册表产品残留
    let msi_entries = if target == "mysql" {
        tokio::task::spawn_blocking(mysql_msi_entries)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if !msi_entries.is_empty() {
        state.log(format!(
            "检测到 {} 个 MySQL MSI 产品条目，将一并静默卸载…",
            msi_entries.len()
        ));
    }

    // 前置探测：无服务、无目录、无 MSI 条目 = 没装过，不用折腾 UAC
    let svc_installed = {
        let s = svc;
        tokio::task::spawn_blocking(move || service_exists(s))
            .await
            .unwrap_or(false)
    };
    let dir_exists = std::path::Path::new(&install_dir).is_dir();
    if !svc_installed && !dir_exists && msi_entries.is_empty() {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 {label} 的安装痕迹（无 Windows 服务 {svc}，目录 {install_dir} 也不存在，无 MSI 产品条目）"),
        )
        .await;
        return;
    }
    if svc_installed {
        state.log(format!(
            "检测到 Windows 服务 {svc}，将停止并注销… 请在 UAC 弹窗中点击「是」…"
        ));
    }

    state.patch(|j| j.stage = "uninstall".into());
    // 应用整体管理员：全部步骤纯 Rust 分步执行（原「一次 UAC 复合脚本」）。
    // 各段在对象不存在时报错无碍——成败以执行后的重探为准。
    let proc_image = if target == "mysql" {
        "mysqld.exe"
    } else {
        "redis-server.exe"
    };
    let install_dir2 = install_dir.clone();
    let svc_step: &str = svc; // &'static str，Copy——闭包 move 与后续复核共用
    let state_in = state.clone();
    let run = tokio::task::spawn_blocking(move || -> Result<(), String> {
        // 1. MSI 静默卸载（msiexec 是 Windows 安装机制，程序本身必须执行）
        for (_, g) in msi_entries.iter() {
            let out = crate::win_cmd::std_cmd("msiexec")
                .args(["/x", g, "/quiet", "/norestart"])
                .output()
                .map_err(|e| format!("msiexec 启动失败：{e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                state_in.log(format!(
                    "MSI 卸载 {g} 退出码 {:?}：{err}",
                    out.status.code()
                ));
            }
        }
        // 2. 停服务（SCM；不存在/已停止忽略）
        let _ = crate::win_api::service_stop(svc_step);
        // 3. 强杀残留进程（等价 taskkill /f /im）
        crate::win_api::kill_image(proc_image);
        // 4. 等句柄释放（原 ping -n 3 等价 3 秒）
        std::thread::sleep(std::time::Duration::from_secs(3));
        // 5. 注销服务（原 sc delete）
        let _ = crate::win_api::service_delete(svc_step);
        // 6. 删目录（原 rmdir /s /q）
        if remove_data {
            let _ = std::fs::remove_dir_all(&install_dir2);
            let _ = std::fs::remove_dir_all(r"C:\ProgramData\MySQL");
        }
        Ok(())
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复核 =====
    state.patch(|j| j.stage = "verify".into());
    // sc delete 是「标记删除」，句柄全释放才真正消失——轮询几次再下结论
    let svc_gone = {
        let s = svc;
        tokio::task::spawn_blocking(move || {
            for _ in 0..5 {
                if !service_exists(s) {
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            false
        })
        .await
        .unwrap_or(true)
    };
    let dir_gone = !std::path::Path::new(&install_dir).exists();
    let msi_gone = if target == "mysql" {
        tokio::task::spawn_blocking(|| mysql_msi_entries().is_empty())
            .await
            .unwrap_or(true)
    } else {
        true
    };
    if svc_gone && msi_gone && (!remove_data || dir_gone) {
        state.log("卸载完成");
        if !remove_data {
            state.log(format!(
                "已保留程序与数据目录 {install_dir}（重装可复用数据）"
            ));
        }
        state.log("请点击「重新检查」刷新环境状态");
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!(
                "卸载未完成：服务 {svc} {}，MSI 条目 {}，目录 {}（可能 UAC 被取消）——请重试或到 Windows 服务管理器手动处理",
                if svc_gone { "已注销" } else { "仍存在" },
                if msi_gone { "已清除" } else { "仍有残留" },
                if dir_gone { "已删除" } else { "仍保留" }
            ),
        )
        .await;
    }
}

/// Java 卸载（完全清理）：MSI 条目静默卸载 + 平台免安装目录删除 + 用户级
/// JAVA_HOME 清除，一次 UAC 内完成，复核三项全清。
#[cfg(target_os = "windows")]
async fn run_java_uninstall(state: Arc<RepairState>, env_cache: EnvCache) {
    state.log("正在枚举本机 MSI 方式安装的 Java/JDK 条目…");
    let entries = tokio::task::spawn_blocking(java_msi_entries)
        .await
        .unwrap_or_default();
    // 与安装/探测同口径：覆盖嵌套布局（Temurin zip 解压后 bin 不在顶层），
    // 只查顶层 bin 会把嵌套安装误判成「无安装痕迹」而拒绝卸载
    let managed = managed_java_home().is_some();
    if entries.is_empty() && !managed {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 Java 安装痕迹（无 MSI 卸载条目，平台免安装目录 {JDK_MANAGED_HOME} 也不存在）"),
        )
        .await;
        return;
    }
    state.patch(|j| j.stage = "uninstall".into());
    for (dn, _) in &entries {
        state.log(format!("待卸载（MSI）：{dn}"));
    }
    if managed {
        state.log(format!(
            "待删除（免安装）：平台 JDK 目录 {JDK_MANAGED_HOME}"
        ));
    }
    state.log("将清除用户级 JAVA_HOME 并从用户 PATH 移除平台 JDK… 请在 UAC 弹窗中点击「是」…");
    // 记录卸载前的托管主目录（删除后 managed_java_home 探测不到，PATH 清理要用）
    let managed_home_before = if managed { managed_java_home() } else { None };
    // 一次 UAC 内完成全部清理：MSI 静默逐条卸载 + 删平台目录 + 删用户级 JAVA_HOME
    // （JAVA_HOME 变量不存在时删除报错无碍；成败以复核为准）
    // 应用整体管理员：MSI 卸载逐条直接执行 + 目录纯 Rust 删 + 注册表 winreg 删值
    //（原「一次 UAC 复合脚本」——msiexec 是安装机制程序本身，其余全部内部）
    let state_in = state.clone();
    let run = tokio::task::spawn_blocking(move || -> Result<(), String> {
        for (_, g) in entries.iter() {
            let out = crate::win_cmd::std_cmd("msiexec")
                .args(["/x", g, "/quiet", "/norestart"])
                .output()
                .map_err(|e| format!("msiexec 启动失败：{e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                state_in.log(format!(
                    "MSI 卸载 {g} 退出码 {:?}：{err}",
                    out.status.code()
                ));
            }
        }
        let _ = std::fs::remove_dir_all(JDK_MANAGED_HOME);
        // reg delete HKCU\Environment /v JAVA_HOME /f（winreg 纯 Rust 等价）
        let _ = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
            .open_subkey("Environment")
            .and_then(|k| k.delete_value("JAVA_HOME"));
        Ok(())
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }
    // 用户 PATH 里的 {home}\bin 条目：注册表操作无需提权，在 Rust 侧清理
    if let Some(home) = managed_home_before {
        let bin = format!("{home}\\bin");
        match tokio::task::spawn_blocking(move || remove_user_path_entry(&bin)).await {
            Ok(Ok(true)) => state.log("已从用户 PATH 移除平台 JDK bin 条目"),
            Ok(Ok(false)) => {}
            Ok(Err(e)) => state.log(format!("PATH 条目清理失败：{e}")),
            Err(e) => state.log(format!("PATH 条目清理任务异常：{e}")),
        }
    }

    // ===== 复核 =====
    state.patch(|j| j.stage = "verify".into());
    let after = tokio::task::spawn_blocking(java_msi_entries)
        .await
        .unwrap_or_default();
    let dir_gone = managed_java_home().is_none();
    if after.is_empty() && dir_gone {
        state.log("卸载完成：MSI 条目已清空，平台免安装目录已删除，JAVA_HOME 与 PATH 条目已清理");
        state.log("提示：已开终端里的 JAVA_HOME/PATH 是旧值，重开终端或重新登录后生效");
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!(
                "卸载未完成：MSI 条目 {}，平台目录 {}（可能 UAC 被取消或 MSI 卸载被拒）——可到「设置 → 应用」手动处理",
                if after.is_empty() { "已清空" } else { "仍有残留" },
                if dir_gone { "已删除" } else { "仍保留" }
            ),
        )
        .await;
    }
}

/// Nginx 卸载（安全闸门）：
/// 1. 前置探测 Windows 服务是否存在（手动装的可能 `sc create nginx` 过，也可能纯命令行跑）
/// 2. 服务运行中 → net stop 给 3s 让 pending 请求优雅退出（反代不能硬断）
/// 3. taskkill /f /im nginx.exe 兜底（net stop 后进程还在 = 有人绕过服务跑 / 优雅退出没走通）
/// 4. sc delete nginx 注销服务（如果有注册）
/// 5. rmdir /s /q 删目录
/// 6. 复核：服务没了 + 进程没了 + 目录没了 = 成功
///
/// nginx 是 dfy-ui 的反代入口——卸载后前端 SPA 没人托管，日志里提示但不阻止
/// （用户主动行为，知道自己在干嘛）。
#[cfg(target_os = "windows")]
async fn run_nginx_uninstall(
    state: Arc<RepairState>,
    _remove_data: bool,
    install_dir: String,
    env_cache: EnvCache,
) {
    use crate::ops::resource::target_label;
    let label = target_label("nginx");
    let svc = "nginx";

    // ===== 前置探测：让用户在卸载前看清当前状态 =====
    let (svc_exists, svc_running, proc_running, dir_exists) = {
        let s = svc;
        let id = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            let svc_e = service_exists(s);
            let svc_r = svc_e && service_running(s);
            // 进程探测：Rust 进程快照（原 tasklist 文本过滤）
            let proc = crate::win_api::image_running("nginx.exe");
            (svc_e, svc_r, proc, std::path::Path::new(&id).is_dir())
        })
        .await
        .unwrap_or((false, false, false, false))
    };

    state.log(format!("开始卸载 {label}（目录 {install_dir}）"));
    state.log(format!(
        "当前状态：Windows 服务 {}，服务 {}，nginx.exe 进程 {}，安装目录 {}",
        if svc_exists { "存在" } else { "未注册" },
        if svc_running {
            "运行中"
        } else {
            "已停止"
        },
        if proc_running { "存在" } else { "不存在" },
        if dir_exists { "存在" } else { "不存在" },
    ));

    if !svc_exists && !proc_running && !dir_exists {
        finish(
            state,
            env_cache,
            false,
            format!("未检测到 {label} 的安装痕迹（无 Windows 服务，无 nginx.exe 进程，目录 {install_dir} 也不存在）"),
        )
        .await;
        return;
    }

    // nginx 是 dfy-ui 的反代入口——卸载提示但不阻止（用户主动行为）
    state.log("提示：Nginx 是前端 SPA 的反代入口，卸载后前端将无法访问（后端 API 不受影响）");

    state.patch(|j| j.stage = "uninstall".into());

    // 安全闸门（应用整体管理员 → 纯 Rust 分步，原「一次 UAC 复合脚本」）：
    // 1. SCM 停 nginx —— 给 pending 请求优雅退出（反代不能硬断）
    // 2. kill_image nginx.exe —— 兜底：停服务后进程还在 = 有人绕过服务直接跑
    // 3. SCM 注销服务
    // 4. 纯 Rust 删目录
    // 没有服务注册时 stop/delete 报错但不影响（成败以复核为准）
    let dir_del = install_dir.clone();
    let svc_step = svc.to_string();
    let run = tokio::task::spawn_blocking(move || -> Result<(), String> {
        if svc_exists && svc_running {
            let _ = crate::win_api::service_stop(&svc_step);
            std::thread::sleep(std::time::Duration::from_secs(4));
        }
        // 兜底：不管有没有服务，都杀进程（防止有人绕过服务直接双击 nginx.exe）
        crate::win_api::kill_image("nginx.exe");
        std::thread::sleep(std::time::Duration::from_secs(2));
        if svc_exists {
            let _ = crate::win_api::service_delete(&svc_step);
        }
        std::fs::remove_dir_all(&dir_del).map_err(|e| format!("{e}（{dir_del}）"))
    })
    .await;
    match run {
        Ok(Ok(())) => {}
        Ok(Err(e)) => state.log(format!("清理返回：{e}（将以实际状态复核）")),
        Err(e) => {
            finish(state, env_cache, false, format!("卸载任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复核 =====
    state.patch(|j| j.stage = "verify".into());
    let (svc_gone, proc_gone, dir_gone) = {
        let s = svc;
        let id = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            // sc delete 是「标记删除」，句柄全释放才真正消失——轮询几次
            let svc_g = {
                let mut ok = !service_exists(s);
                if !ok {
                    for _ in 0..5 {
                        if !service_exists(s) {
                            ok = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_secs(1));
                    }
                }
                ok
            };
            let proc_g = !crate::win_api::image_running("nginx.exe");
            let dir_g = !std::path::Path::new(&id).exists();
            (svc_g, proc_g, dir_g)
        })
        .await
        .unwrap_or((true, true, true))
    };

    if svc_gone && proc_gone && dir_gone {
        state.log("卸载完成：服务已注销，进程已清除，目录已删除");
        state.log("请点击「重新检查」刷新环境状态");
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!(
                "卸载未完成：服务 {}，进程 {}，目录 {}（可能 UAC 被取消或目录仍被占用）——请重试或手动处理",
                if svc_gone { "已注销" } else { "仍存在" },
                if proc_gone { "已清除" } else { "仍存在" },
                if dir_gone { "已删除" } else { "仍保留" }
            ),
        )
        .await;
    }
}

/// MySQL datadir 是否已初始化（data/mysql 系统库目录存在）。
/// 卸载时保留数据 → 重装复用时必须跳过 --initialize-insecure（目录非空会失败）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(super) fn mysql_data_initialized(home: &str) -> bool {
    std::path::Path::new(home)
        .join("data")
        .join("mysql")
        .is_dir()
}

/// UNIX 秒 → UTC "YYYYmmdd-HHMMSS"（civil_from_days 算法，不引时间库）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
/// Unix 秒 → "YYYYMMDD-HHMMSS"（UTC，文件名安全）。
pub(crate) fn timestamp_utc(secs: u64) -> String {
    let days = (secs / 86400) as i64;
    let rem = secs % 86400;
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}{mo:02}{d:02}-{h:02}{m:02}{s:02}")
}

/// 候选 mysqldump 路径（按优先级）：平台安装目录顶层 bin → 一层嵌套 bin（zip
/// 带顶层目录时主目录在嵌套层，与 locate_home 同口径）→ MySQL Installer 常见
/// 安装位 → PATH（平台无关字符串生成 + 嵌套实扫，供测试与查找共用）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
/// mysqldump 候选：平台目录顶层 bin → 嵌套子目录 → MSI 常见位 → PATH。
pub(crate) fn mysqldump_candidates(install_dir: &str) -> Vec<String> {
    let bin = |base: &std::path::Path| {
        base.join("bin")
            .join("mysqldump.exe")
            .to_string_lossy()
            .to_string()
    };
    let root = std::path::Path::new(install_dir);
    let mut out = Vec::new();
    // 安装记录优先（2026-12-14 用户定案：安装与运维路径必须贯穿）——
    // mysqld.exe 同目录下的 mysqldump.exe 即真实客户端位
    if let Some(dir) = crate::ops::mysql_hosting::mysqld_exe(install_dir)
        .and_then(|p| std::path::Path::new(&p).parent().map(|d| d.to_path_buf()))
    {
        out.push(dir.join("mysqldump.exe").to_string_lossy().to_string());
    }
    out.push(bin(root));
    if let Ok(entries) = std::fs::read_dir(root) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.push(bin(&p));
            }
        }
    }
    for v in ["8.4", "8.0", "5.7"] {
        out.push(format!(
            r"C:\Program Files\MySQL\MySQL Server {v}\bin\mysqldump.exe"
        ));
    }
    out.push("mysqldump.exe".into());
    out
}

/// 系统数据库清单：卸载前备份跳过这些（实例自带，无业务数据）。
#[cfg(target_os = "windows")]
const MYSQL_SYS_DBS: &[&str] = &["information_schema", "mysql", "performance_schema", "sys"];

/// 由 mysqldump 候选路径推导同目录 mysql.exe 客户端路径（枚举业务库用）。
#[cfg(target_os = "windows")]
fn mysql_client_from_dump(p: &str) -> String {
    if p.ends_with("mysqldump.exe") {
        p.replace("mysqldump.exe", "mysql.exe")
    } else if p.ends_with("mysqldump") {
        p.replace("mysqldump", "mysql")
    } else {
        p.to_string()
    }
}

/// 连接认证参数：优先平台托管凭据（config/mysql_credential.json），未托管时
/// 兜底 root 无密码。密码为空必须省略 --password，否则 CLI 会挂起等输入。
#[cfg(target_os = "windows")]
fn mysql_auth_args(port: u16, user: &str, password: &str) -> Vec<String> {
    let mut a = vec![
        "-h127.0.0.1".to_string(),
        format!("--port={port}"),
        format!("--user={user}"),
    ];
    if !password.is_empty() {
        a.push(format!("--password={password}"));
    }
    a
}

/// 卸载前备份（数据保险）：仅导出非系统数据库（表结构 + 数据 + 例程 + 触发器）
/// 为单个 SQL 文件，落 <工作目录>/backups。服务未运行时先经 UAC 启动。任何一步
/// 失败都返回 Err（调用方据此中止删除——宁可卸载不成，不可数据白丢）。
#[cfg(target_os = "windows")]
fn backup_mysql_before_delete(
    install_dir: &str,
    config_dir: &str,
) -> Result<Option<String>, String> {
    // 1. 定位 mysqldump 与同目录 mysql.exe 客户端
    let dump_exe = mysqldump_candidates(install_dir)
        .into_iter()
        .find(|p| {
            if p.contains('\\') {
                std::path::Path::new(p).is_file()
            } else {
                // PATH 兜底：能用 --version 跑通即视为可用
                crate::win_cmd::std_cmd(p)
                    .arg("--version")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            }
        })
        .ok_or_else(|| {
            "未找到 mysqldump.exe（安装目录与常见 MySQL Server 路径均无）。请手动备份数据目录后再执行删除"
                .to_string()
        })?;
    let dump_client = mysqldump_candidates(install_dir)
        .into_iter()
        .find(|p| {
            let c = mysql_client_from_dump(p);
            if c.contains('\\') {
                std::path::Path::new(&c).is_file()
            } else {
                crate::win_cmd::std_cmd(&c)
                    .arg("--version")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false)
            }
        })
        .map(|p| mysql_client_from_dump(&p))
        .ok_or_else(|| "未找到 mysql.exe 客户端，无法枚举数据库清单".to_string())?;

    // 2. 确保服务在运行（mysqldump 需要连接实例；未运行则 UAC 启动后等就绪）
    if !crate::ops::health::check_tcp("127.0.0.1", 3306, 800) {
        let (svc, _) = service_spec("mysql").unwrap();
        if !service_exists(svc) {
            return Err(format!("MySQL 服务 {svc} 不存在且端口未监听，无实例可备份"));
        }
        // 应用整体管理员：SCM 直接发起（原 net start UAC 脚本）
        crate::win_api::service_start(svc).map_err(|e| format!("服务未运行且启动失败：{e}"))?;
        let mut up = false;
        for _ in 0..15 {
            if crate::ops::health::check_tcp("127.0.0.1", 3306, 800) {
                up = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        if !up {
            return Err("服务已尝试启动但 3306 未监听，无法连接备份".to_string());
        }
    }

    // 3. 枚举非系统数据库（SHOW DATABASES 减系统库）
    let cred = crate::ops::mysql_credential::load(std::path::Path::new(config_dir));
    let enum_out = crate::win_cmd::std_cmd(&dump_client)
        .args(mysql_auth_args(cred.port, &cred.user, &cred.password))
        .args(["-B", "-e", "SHOW DATABASES"])
        .output()
        .map_err(|e| format!("无法运行 mysql.exe 枚举数据库：{e}"))?;
    if !enum_out.status.success() {
        let err = String::from_utf8_lossy(&enum_out.stderr).trim().to_string();
        return Err(format!("枚举数据库失败（检查连接凭据）：{err}"));
    }
    let dbs: Vec<String> = String::from_utf8_lossy(&enum_out.stdout)
        .lines()
        .skip(1) // -B 批量模式首行是列名 Database
        .map(|l| l.trim().to_string())
        .filter(|d| !d.is_empty() && !MYSQL_SYS_DBS.contains(&d.to_ascii_lowercase().as_str()))
        .collect();
    if dbs.is_empty() {
        return Ok(None);
    }

    // 4. 按库导出：--databases 带建库语句；--single-transaction 一致性快照不锁库；
    //    --result-file 直写文件避免 shell 重定向的编码问题（UTF-8 原样落盘）
    let backup_dir = std::path::Path::new(config_dir).join("backups");
    std::fs::create_dir_all(&backup_dir)
        .map_err(|e| format!("创建备份目录 {} 失败：{e}", backup_dir.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    // 毫秒后缀：卸载备份是强确认才触发的大动作，但同秒并发两次仍会
    // 互相覆盖——备份文件一旦被覆盖就找不回来，毫秒级区分成本低得多
    let out_file = backup_dir.join(format!(
        "mysql-biz-{}.{:03}.sql",
        timestamp_utc(now.as_secs()),
        now.subsec_millis()
    ));
    let out = crate::win_cmd::std_cmd(&dump_exe)
        .args(mysql_auth_args(cred.port, &cred.user, &cred.password))
        .args([
            "--single-transaction",
            "--routines",
            "--triggers",
            "--events",
            "--databases",
        ])
        .args(&dbs)
        .arg(format!("--result-file={}", out_file.display()))
        .output()
        .map_err(|e| format!("无法运行 mysqldump：{e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let err = stderr.trim();
        let _ = std::fs::remove_file(&out_file);
        return Err(format!("mysqldump 导出失败：{err}"));
    }
    let size = std::fs::metadata(&out_file).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        let _ = std::fs::remove_file(&out_file);
        return Err("备份文件为空，视为备份失败".to_string());
    }
    Ok(Some(out_file.to_string_lossy().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Java MSI 卸载：DisplayName 过滤（防 "JavaScript" 误伤）与产品码提取。
    #[test]
    fn java_msi_entry_parsing() {
        assert!(java_product_name("Eclipse Temurin JRE 21 (x64)"));
        assert!(java_product_name("Java 8 Update 301"));
        assert!(java_product_name("Microsoft OpenJDK 17"));
        assert!(java_product_name("Java SE Development Kit 21"));
        assert!(!java_product_name("JavaScript Runtime"));
        assert!(!java_product_name("MySQL Server 8.0"));

        assert_eq!(
            extract_msi_guid(r"MsiExec.exe /I{A1B2C3D4-1111-2222-3333-444455556666}"),
            Some("{A1B2C3D4-1111-2222-3333-444455556666}".into())
        );
        assert_eq!(
            extract_msi_guid(r"MsiExec.exe /X{ABCDEF00-0000-0000-0000-000000000000}"),
            Some("{ABCDEF00-0000-0000-0000-000000000000}".into())
        );
        assert_eq!(extract_msi_guid(r#""C:\x\uninstall.exe" /silent"#), None);
        assert_eq!(extract_msi_guid("MsiExec.exe /I no-guid"), None);
    }

    /// MySQL 重装复用数据目录：datadir 已初始化（data/mysql 存在）→ 跳过 initialize。
    #[test]
    fn mysql_data_initialized_detects_system_schema() {
        let tmp = std::env::temp_dir().join(format!("dfy-mysql-init-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("data").join("mysql")).unwrap();
        assert!(mysql_data_initialized(tmp.to_str().unwrap()));
        let partial =
            std::env::temp_dir().join(format!("dfy-mysql-partial-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&partial);
        std::fs::create_dir_all(partial.join("data")).unwrap();
        assert!(!mysql_data_initialized(partial.to_str().unwrap()));
        let _ = std::fs::remove_dir_all(&tmp);
        let _ = std::fs::remove_dir_all(&partial);
    }

    /// 备份链路：mysqldump 候选顺序 + 时间戳格式。
    #[test]
    fn mysql_backup_helpers() {
        let cands = mysqldump_candidates(r"C:\services\mysql");
        assert!(cands[0].starts_with(r"C:\services\mysql"));
        assert!(cands[0].ends_with("mysqldump.exe") && cands[0].contains("bin"));
        assert!(cands.iter().any(|p| p.contains("MySQL Server 8.0")));
        assert_eq!(cands.last().unwrap(), "mysqldump.exe", "PATH 兜底必须最后");

        assert_eq!(timestamp_utc(0), "19700101-000000");
        assert_eq!(timestamp_utc(1_700_000_000), "20231114-221320");
        assert_eq!(timestamp_utc(86399), "19700101-235959");
        assert_eq!(timestamp_utc(86400), "19700102-000000");
    }
}
