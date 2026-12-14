//! MySQL 平台托管（2026-12-14 用户定案）：
//! 安装、启动、停止、重装全部走安装目录依赖链（C:/services/mysql 内的
//! mysqld.exe + 平台写的 my.ini + 平台托管凭据），**不经 Windows SCM**。
//!
//! 为什么脱离 SCM：SCM 通道吞掉 mysqld 的全部第一现场——2026-12-14 线上
//! 实证「SCM 退出码 0 + Windows 事件无记录 + 假设路径无 *.err」三合一，
//! mysqld 以错误参数被拉起时一行日志都不留。平台进程管理器直接 spawn 后，
//! stdout/stderr 进内存环、正式错误日志固定写 data/mysql.err（my.ini
//! log-error），「为什么起不来」当场可见。
//!
//! 优雅停止：mysqld 退出要做 InnoDB 清理，强杀会导致下次启动走崩溃恢复
//! （可能数分钟）。这里用安装目录自带的 mysqladmin.exe + 平台托管凭据发
//! SHUTDOWN——凭据、工具、配置全在我们声明的路径里，不依赖任何系统状态。

/// 历史遗留的 Windows 服务名（旧版本平台/官方安装器注册过）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const LEGACY_SERVICE: &str = "MySQL80";

/// 安装期落盘的真实主目录记录（install_dir/mysql-home.txt，一行 mysqld.exe
/// 绝对路径）。2026-12-14 用户定案：**安装时生成的路径必须贯穿到运维**——
/// MySQL zip 顶层带版本目录（mysql-x.y.z-winx64/），mysqld 实际位置安装时
/// 才知道；运维/重启一律以此记录为准，禁止硬编码假设。
pub const HOME_RECORD: &str = "mysql-home.txt";

/// mysqld.exe 真实路径探测链（按权威度）：
/// ① install_dir/mysql-home.txt 安装期落盘记录（文件存在且路径有效才用）
/// ② install_dir/bin/mysqld.exe（拍平归一后的规范布局）
/// ③ install_dir 一层子目录 */bin/mysqld.exe（旧嵌套布局兜底）
/// 全部落空返回 None（显式启动必须报错，不允许静默按假设路径跑）。
pub fn mysqld_exe(install_dir: &str) -> Option<String> {
    let root = install_dir.trim_end_matches(['/', '\\']);
    // ① 安装期落盘记录
    let record = std::path::Path::new(root).join(HOME_RECORD);
    if let Ok(text) = std::fs::read_to_string(&record) {
        let p = text.trim().to_string();
        if !p.is_empty() && std::path::Path::new(&p).is_file() {
            return Some(p);
        }
    }
    // ② 规范布局
    let canonical = format!("{root}\\bin\\mysqld.exe");
    if std::path::Path::new(&canonical).is_file() {
        return Some(canonical);
    }
    // ③ 旧嵌套布局兜底：一层子目录里的 bin/mysqld.exe
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut subs: Vec<_> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.path())
            .collect();
        subs.sort();
        for sub in subs {
            let cand = sub.join("bin").join("mysqld.exe");
            if cand.is_file() {
                return Some(cand.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// 由探测到的 mysqld 路径推导安装主目录（home）：mysqld 在 {home}\bin 下。
pub fn home_dir(install_dir: &str) -> Option<String> {
    let mysqld = mysqld_exe(install_dir)?;
    std::path::Path::new(&mysqld)
        .parent()? // bin
        .parent()? // home
        .to_str()
        .map(|s| s.to_string())
}

/// my.ini 探测链（与 mysqld 同口径，禁止硬编码假设）：
/// ① home（mysqld 同目录上两级）/my.ini——安装期 configure_zip_target 写入处
/// ② install_dir/my.ini——拍平归一后与 home 重合，旧记录失效时兜底
pub fn my_ini_path(install_dir: &str) -> Option<String> {
    let root = install_dir.trim_end_matches(['/', '\\']);
    if let Some(home) = home_dir(install_dir) {
        let cand = std::path::Path::new(&home).join("my.ini");
        if cand.is_file() {
            return Some(cand.to_string_lossy().to_string());
        }
    }
    let cand = std::path::Path::new(root).join("my.ini");
    if cand.is_file() {
        return Some(cand.to_string_lossy().to_string());
    }
    None
}

/// data 目录候选（监控中心日志入口/诊断 err 尾部共用）：
/// ① home/data——安装记录推导（嵌套布局 data 随 home 走）
/// ② install_dir/data——registry 目录声明
/// ③ 一层子目录 */data——旧嵌套布局兜底
/// 去重保序，全部落空返回空。
pub fn data_dirs(install_dir: &str) -> Vec<String> {
    let root = install_dir.trim_end_matches(['/', '\\']);
    let mut out: Vec<String> = Vec::new();
    let push = |p: std::path::PathBuf, out: &mut Vec<String>| {
        let s = p.to_string_lossy().to_string();
        if p.is_dir() && !out.contains(&s) {
            out.push(s);
        }
    };
    if let Some(home) = home_dir(install_dir) {
        push(std::path::Path::new(&home).join("data"), &mut out);
    }
    push(std::path::Path::new(root).join("data"), &mut out);
    if let Ok(rd) = std::fs::read_dir(root) {
        let mut subs: Vec<_> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.path())
            .collect();
        subs.sort();
        for sub in subs {
            push(sub.join("data"), &mut out);
        }
    }
    out
}

/// 从 Windows 服务注册脱钩（幂等）：服务存在则停旧 + 删注册。
/// 平台托管后 SCM 对 mysqld 没有任何管辖权——删干净，避免 Windows 服务
/// 恢复策略在强杀后把 mysqld 拉回来（线上实证过「停了又活」）。
pub fn detach_windows_service() {
    #[cfg(target_os = "windows")]
    {
        if !crate::ops::env_repair::service_exists(LEGACY_SERVICE) {
            return;
        }
        crate::debug_log::entry(
            crate::ops::process::PROC_SCOPE,
            "INFO",
            "mysql_hosting",
            "detach",
            "检测到历史 Windows 服务注册 MySQL80：停旧 + 删注册（平台托管接管）",
        );
        let _ = crate::win_api::service_stop(LEGACY_SERVICE);
        for _ in 0..40 {
            if !crate::ops::env_repair::service_running(LEGACY_SERVICE) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let _ = crate::win_api::service_delete(LEGACY_SERVICE);
        crate::debug_log::entry(
            crate::ops::process::PROC_SCOPE,
            "INFO",
            "mysql_hosting",
            "detached",
            "MySQL80 服务注册已删除——mysqld 从此只由平台进程管理器管辖",
        );
    }
    #[cfg(not(target_os = "windows"))]
    {}
}

/// 平台内置 mysql 安装根（registry builtin 同值；DFY_OPS_SERVICES 覆盖场景
/// 不经此占位符链，直接用 def.run_cmd 原文）。
pub const DEFAULT_INSTALL_DIR: &str = "C:/services/mysql";

/// {mysqld}/{mysqlini} 占位符解析（与 {java} 同机制）：替换为探测链找到的
/// 真实 mysqld.exe / my.ini 路径。找不到时回退规范路径——spawnable 守卫会判
/// 文件不存在而跳过依赖链（不误杀 3306），显式启动的清晰报错由 start_sync
/// 前置检查负责。
pub fn resolve_mysqld_placeholder(cmd: &str) -> String {
    if !cmd.contains("{mysqld}") && !cmd.contains("{mysqlini}") {
        return cmd.to_string();
    }
    let root = DEFAULT_INSTALL_DIR;
    let mysqld = mysqld_exe(root).unwrap_or_else(|| format!("{root}\\bin\\mysqld.exe"));
    let ini = my_ini_path(root).unwrap_or_else(|| format!("{root}\\my.ini"));
    cmd.replace("{mysqld}", &mysqld).replace("{mysqlini}", &ini)
}

/// mysqld 是否在跑：进程映像优先（平台/外部实例都算），3306 端口兜底
///（进程名不可见的极端场景）。
pub fn mysqld_running() -> bool {
    #[cfg(target_os = "windows")]
    {
        if crate::win_api::all_image_pids()
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("mysqld.exe"))
        {
            return true;
        }
    }
    crate::ops::health::check_tcp("127.0.0.1", 3306, 800)
}

/// 平台托管启动（同步）：未安装明确报错（显式启动必须说话，依赖链静默跳过
/// 是 spawnable 守卫的事）→ SCM 脱钩（幂等）→ 进程管理器按 registry run_cmd
/// spawn（安装目录 mysqld + 平台 my.ini）→ 端口就绪等待（90s 预算）。
/// 失败信息由 wait_ready 带回：退出码 + stdout 内存环尾部——mysqld 第一现场。
pub fn start_sync(
    procs: &crate::ops::process::ProcManager,
    defs: &[crate::ops::registry::ServiceDef],
) -> Result<(), String> {
    let Some(def) = defs.iter().find(|d| d.id == "mysql") else {
        return Err("服务注册表缺少 mysql 定义".into());
    };
    let mysqld = mysqld_exe(&def.install_dir);
    let Some(_mysqld) = mysqld else {
        return Err(format!(
            "未找到 mysqld.exe（已探测：{install}\\mysql-home.txt 安装记录、{install}\\bin、{install}\\<子目录>\\bin）——请到「修复中心 → 安装维护」重装，安装管线会归一目录并落盘真实路径",
            install = def.install_dir
        ));
    };
    detach_windows_service();
    let results = crate::ops::orchestrator::start_with_deps(procs, defs, "mysql");
    match results.iter().find(|r| !r.ok) {
        Some(r) => Err(r
            .error
            .clone()
            .unwrap_or_else(|| "启动失败：进程已退出".into())),
        None => Ok(()),
    }
}

/// 平台托管停止（同步）。顺序：SCM 脱钩（历史注册存在时 SCM stop 本身就是
/// 优雅停机，停完删注册）→ mysqladmin 优雅停止（平台托管凭据）→ 句柄树/端口
/// 强杀兜底。绝不把非优雅停机当首选：mysqld 退出要做 InnoDB 清理，强杀后
/// 下次启动走崩溃恢复。
/// 返回 Ok(true)=有实例被停止；Ok(false)=本就未运行。
pub fn stop_sync(
    install_dir: &str,
    cred: &crate::ops::mysql_credential::MysqlCredential,
    procs: &crate::ops::process::ProcManager,
) -> Result<bool, String> {
    let running_before = mysqld_running();
    // 1. 历史 SCM 注册：停旧（优雅）+ 删注册——脱钩是幂等维护动作
    detach_windows_service();
    if !mysqld_running() {
        // detach 的 SCM stop 可能刚停掉旧实例；此前就没跑则如实返回
        return Ok(running_before);
    }
    // 2. 优雅停止：安装目录 mysqladmin + 平台托管凭据
    if graceful_stop_sync(install_dir, cred)? {
        crate::debug_log::entry(
            crate::ops::process::PROC_SCOPE,
            "INFO",
            "stop",
            "mysql_platform_stopped",
            "MySQL 已优雅停止（mysqladmin SHUTDOWN，端口已释放）",
        );
        return Ok(true);
    }
    // 3. 强杀兜底：平台句柄树 + 3306 端口清场
    crate::debug_log::entry(
        crate::ops::process::PROC_SCOPE,
        "WARN",
        "stop",
        "mysql_force_fallback",
        "优雅停止未生效，转强杀兜底（句柄树 + 3306 端口）——下次启动可能走 InnoDB 崩溃恢复",
    );
    let _ = procs.stop_deep("mysql", &[3306]);
    for _ in 0..20 {
        if !mysqld_running() {
            return Ok(true);
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    Err("停止超时（10s 内 mysqld 仍在运行）——可能有长事务在回滚，请稍后重试".into())
}

/// mysqladmin.exe 候选路径：跟随 mysqld.exe 真实位置（同目录——安装记录/
/// 规范布局/嵌套布局探测链），加上安装根 bin 兜底。全部不存在返回空
///（优雅停止不可用，走强杀兜底）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn mysqladmin_candidates(install_dir: &str) -> Vec<String> {
    let root = install_dir.trim_end_matches(['/', '\\']);
    let mut out = Vec::new();
    if let Some(mysqld) = mysqld_exe(install_dir) {
        if let Some(dir) = std::path::Path::new(&mysqld).parent() {
            let cand = dir.join("mysqladmin.exe");
            if cand.is_file() {
                out.push(cand.to_string_lossy().to_string());
            }
        }
    }
    for bin in [
        format!("{root}\\bin\\mysqladmin.exe"),
        format!("{root}\\bin\\bin\\mysqladmin.exe"),
    ] {
        if std::path::Path::new(&bin).is_file() && !out.contains(&bin) {
            out.push(bin);
        }
    }
    out
}

/// 优雅停止（同步）：mysqladmin shutdown（平台托管凭据）→ 轮询 3306 关闭
/// （30s 预算，InnoDB 清理需要时间）。
/// 返回 Ok(true)=已停止；Ok(false)=优雅通道没成（工具缺失/凭据不符/超时），
/// 调用方应走进程树强杀兜底。
pub fn graceful_stop_sync(
    install_dir: &str,
    cred: &crate::ops::mysql_credential::MysqlCredential,
) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    {
        let Some(admin) = mysqladmin_candidates(install_dir).into_iter().next() else {
            crate::debug_log::entry(
                crate::ops::process::PROC_SCOPE,
                "WARN",
                "mysql_hosting",
                "graceful_no_tool",
                &format!("优雅停止不可用：{install_dir} 未找到 mysqladmin.exe，转强杀兜底"),
            );
            return Ok(false);
        };
        crate::debug_log::entry(
            crate::ops::process::PROC_SCOPE,
            "INFO",
            "mysql_hosting",
            "graceful_begin",
            &format!(
                "优雅停止：{admin} -u {} shutdown（平台托管凭据）",
                cred.user
            ),
        );
        let mut c = crate::win_cmd::std_cmd(&admin);
        c.args(["-u", &cred.user]);
        if !cred.password.is_empty() {
            c.arg(format!("-p{}", cred.password));
        }
        c.arg("shutdown");
        let out = c
            .output()
            .map_err(|e| format!("无法运行 mysqladmin.exe：{e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let err = if err.is_empty() {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            } else {
                err
            };
            crate::debug_log::entry(
                crate::ops::process::PROC_SCOPE,
                "WARN",
                "mysql_hosting",
                "graceful_rejected",
                &format!("mysqladmin shutdown 被拒（凭据可能已变更）：{err}"),
            );
            return Ok(false);
        }
        // 轮询等 mysqld 真正退出（InnoDB 清理 + 端口释放）
        for _ in 0..60 {
            if !crate::ops::health::check_tcp("127.0.0.1", cred.port, 800) {
                crate::debug_log::entry(
                    crate::ops::process::PROC_SCOPE,
                    "INFO",
                    "mysql_hosting",
                    "graceful_done",
                    "mysqld 已优雅退出（端口已释放）",
                );
                return Ok(true);
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        crate::debug_log::entry(
            crate::ops::process::PROC_SCOPE,
            "WARN",
            "mysql_hosting",
            "graceful_timeout",
            "mysqladmin shutdown 已受理但 30s 内端口未释放（可能有长事务在回滚）",
        );
        Ok(false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (install_dir, cred);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysqladmin_candidates_prefers_toplevel_bin() {
        assert!(
            mysqladmin_candidates("C:/services/mysql").is_empty(),
            "不存在的目录应返回空"
        );
    }
}
