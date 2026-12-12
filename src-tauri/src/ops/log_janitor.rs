//! 日志自动保洁（log janitor）。
//!
//! 服务日志会无限增长：logback/tracing 按天轮转的归档（dfy-server.log.2026-xx-xx、
//! .gz）、平台备份（.bak-*）、轮转的 .prev.log 长年堆积；主日志（dfy-server.log、
//! platform-spawn.log）也在持续追加。此前只有监控中心的**手动**清理——没人点就
//! 一直涨到把磁盘吃满。本模块启动一个保洁线程：启动 60s 后跑首轮（避开启动
//! 高峰），之后每 24h 一轮：
//!
//! 1. **归档清理**：声明日志（file 形式 log_paths）的衍生文件（`<主日志名>.` 前缀
//!    且非 `.pid`），mtime 超过 KEEP_DAYS（14 天）的删除；目录声明跳过（范围
//!    过大易误删，与手动清理同口径）；正在写的主日志永不删。
//! 2. **主日志体积治理**：主日志超过 MAIN_LOG_MAX_BYTES（20MB）→ rename 成
//!    `.bak-auto-<unix>` 留现场（同目录，14 天后被归档清理回收）。rename 失败
//!    （运行中进程持有句柄，Windows 锁定）只记 debug.log 下轮再试——绝不
//!    truncate 运行中的文件（丢失现场）。
//!
//! debug.log（5MB 原地截断）与 ops-events.jsonl（512KB 原地截断）自带上限，
//! 不归本模块管。

use std::path::Path;
use std::time::Duration;

use crate::ops::registry::ServiceDef;

/// debug.log 里保洁动作的结构化 scope（与 Proc/Watchdog 并列，可按 scope 过滤）。
const JANITOR_SCOPE: &str = "Logs";

/// 归档/备份衍生文件的保留天数：超过即删。
const KEEP_DAYS: u32 = 14;
/// 主日志体积上限：超过即轮转留现场。
const MAIN_LOG_MAX_BYTES: u64 = 20 * 1024 * 1024;
/// 保洁轮询间隔：24h。
const INTERVAL: Duration = Duration::from_secs(24 * 3600);
/// 启动后首轮延迟：避开安装/探测高峰，也避免刚装完就动文件。
const FIRST_DELAY: Duration = Duration::from_secs(60);

/// 启动日志保洁线程（独立 std 线程，与保活看门狗同模式）。
/// `debug_log`：平台自身 debug.log 的绝对路径——纳入同一套保洁规则
///（会话留档压缩、衍生文件 14 天回收）；None 时只管各服务声明的日志。
pub fn spawn(defs: Vec<ServiceDef>, debug_log: Option<String>) {
    std::thread::Builder::new()
        .name("log-janitor".into())
        .spawn(move || {
            std::thread::sleep(FIRST_DELAY);
            loop {
                run_round(&defs, debug_log.as_deref());
                std::thread::sleep(INTERVAL);
            }
        })
        .expect("日志保洁线程启动失败");
}

/// 跑一轮保洁：归档压缩 + 归档清理 + 主日志体积治理，动作与失败都写 debug.log。
fn run_round(defs: &[ServiceDef], debug_log: Option<&str>) {
    // 0. 冗余残留回收：旧版本生成的 platform-spawn.log（先于一切，避免被
    //    轮转改名后残留 .bak-auto-* 占位）
    let (spawn_removed, spawn_errors) = remove_obsolete_spawn_logs(defs);
    if spawn_removed > 0 || !spawn_errors.is_empty() {
        crate::debug_log::entry(
            JANITOR_SCOPE,
            if spawn_errors.is_empty() {
                "INFO"
            } else {
                "WARN"
            },
            "janitor",
            "obsolete_spawn_logs_removed",
            &format!(
                "回收旧版冗余 spawn 日志 {spawn_removed} 个（stdout 已改内存捕获，不再落盘）{}",
                if spawn_errors.is_empty() {
                    String::new()
                } else {
                    format!("；失败：{}", spawn_errors.join("；"))
                }
            ),
        );
    }
    let mut log_paths: Vec<String> = defs
        .iter()
        .flat_map(|d| d.log_paths.iter().cloned())
        .collect();
    if let Some(dl) = debug_log {
        if !log_paths.iter().any(|p| p == dl) {
            log_paths.push(dl.to_string());
        }
    }

    // 1. 压缩留档：未压缩的归档/会话留档压成同名 .zip（先压再清，zip 进 14 天回收）
    let (compressed, cbytes, cerrs) = compress_uncompressed_archives(&log_paths);
    if compressed > 0 || !cerrs.is_empty() {
        crate::debug_log::entry(
            JANITOR_SCOPE,
            if cerrs.is_empty() { "INFO" } else { "WARN" },
            "janitor",
            "archives_compressed",
            &format!(
                "压缩 {compressed} 个日志留档为 .zip，占用 {cbytes} 字节{}",
                if cerrs.is_empty() {
                    String::new()
                } else {
                    format!("；失败：{}", cerrs.join("；"))
                }
            ),
        );
    }

    // 2. 归档清理：14 天回收
    let (removed, bytes, errors) = cleanup_archives(&log_paths, KEEP_DAYS);
    if removed > 0 || !errors.is_empty() {
        crate::debug_log::entry(
            JANITOR_SCOPE,
            if errors.is_empty() { "INFO" } else { "WARN" },
            "janitor",
            "archives_cleaned",
            &format!(
                "自动清理 {removed} 个归档/备份文件，释放 {bytes} 字节{}",
                if errors.is_empty() {
                    String::new()
                } else {
                    format!("；失败：{}", errors.join("；"))
                }
            ),
        );
    }

    let mut rotated: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    for path in main_log_paths(defs) {
        match rotate_if_over(Path::new(&path), MAIN_LOG_MAX_BYTES) {
            Ok(true) => {
                // 轮转出的留档立即压缩成 .bak-auto-*.zip，不再占原始体积；
                // 顺带把同目录此前未压成的旧留档一并补压
                let main_name = Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let prefix = format!("{main_name}.bak-auto-");
                if let Some(dir) = Path::new(&path).parent() {
                    if let Ok(rd) = std::fs::read_dir(dir) {
                        for p in rd.flatten().map(|e| e.path()) {
                            let ok_name = p
                                .file_name()
                                .map(|n| {
                                    let n = n.to_string_lossy();
                                    n.starts_with(&prefix) && !n.ends_with(".zip")
                                })
                                .unwrap_or(false);
                            if ok_name {
                                if let Err(e) = compress_archive(&p) {
                                    failed.push(format!("{}: 压缩失败 {e}", p.display()));
                                }
                            }
                        }
                    }
                }
                rotated.push(path)
            }
            Ok(false) => {}
            Err(e) => failed.push(format!("{path}: {e}")),
        }
    }
    if !rotated.is_empty() || !failed.is_empty() {
        crate::debug_log::entry(
            JANITOR_SCOPE,
            if failed.is_empty() { "INFO" } else { "WARN" },
            "janitor",
            "main_logs_rotated",
            &format!(
                "轮转 {} 个超限主日志（留现场 .bak-auto-*）{}",
                rotated.len(),
                if failed.is_empty() {
                    String::new()
                } else {
                    format!("；轮转失败（文件被占用，下轮再试）：{}", failed.join("；"))
                }
            ),
        );
    }
}

/// 主日志文件清单：各服务声明的 file 形式 log_paths。去重保序。
/// 每个服务目录只保留一份正式日志（2026-12-12 用户定案：一服务一日志）；
/// platform-spawn.log（stdout 整体落盘，与自写日志一模一样）已移除生成，
/// 旧版本残留由 run_round 的 obsolete 步骤一次性回收。
fn main_log_paths(defs: &[ServiceDef]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in defs {
        for lp in &d.log_paths {
            if Path::new(lp).is_file() && !out.contains(lp) {
                out.push(lp.clone());
            }
        }
    }
    out
}

/// 回收旧版本残留的 platform-spawn.log（stdout 整体落盘，2026-12-12 起已
/// 不再生成、内容与自写日志一模一样——纯磁盘冗余）。返回 (删除数, 失败明细)。
fn remove_obsolete_spawn_logs(defs: &[ServiceDef]) -> (u64, Vec<String>) {
    let mut removed = 0u64;
    let mut errors: Vec<String> = Vec::new();
    for d in defs {
        if d.install_dir.is_empty() {
            continue;
        }
        let p = Path::new(d.install_dir.trim_end_matches('/'))
            .join("logs")
            .join("platform-spawn.log");
        if p.is_file() {
            match std::fs::remove_file(&p) {
                Ok(()) => removed += 1,
                Err(e) => errors.push(format!("{}: {e}", p.display())),
            }
        }
    }
    (removed, errors)
}

/// 归档清理核心（与监控中心手动清理同一规则，手动接口复用本函数）：
/// 对每个 file 形式的声明日志，删除同目录以「<声明名>.」开头（且非 .pid）
/// 的衍生文件中 mtime 超过 keep_days 的；keep_days=0 全清。目录声明跳过。
/// 返回 (删除数, 释放字节, 失败明细)。
pub fn cleanup_archives(log_paths: &[String], keep_days: u32) -> (u64, u64, Vec<String>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cutoff = now.saturating_sub(keep_days as u64 * 86400);
    let mut removed = 0u64;
    let mut bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();
    for lp in log_paths {
        let lpb = Path::new(lp);
        if lpb.is_dir() {
            continue; // 目录声明（edge-conductor）不做批量清理，避免误删范围过大
        }
        let (dir, name) = match (lpb.parent(), lpb.file_name()) {
            (Some(d), Some(n)) => (d.to_path_buf(), n.to_string_lossy().to_string()),
            _ => continue,
        };
        let prefix = format!("{name}.");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let ep = e.path();
            if !ep.is_file() {
                continue;
            }
            let en = e.file_name().to_string_lossy().to_string();
            if !en.starts_with(&prefix) || en.ends_with(".pid") {
                continue;
            }
            let size = std::fs::metadata(&ep).map(|m| m.len()).unwrap_or(0);
            let mtime = std::fs::metadata(&ep)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if keep_days > 0 && mtime >= cutoff {
                continue; // 保留期内，跳过
            }
            match std::fs::remove_file(&ep) {
                Ok(()) => {
                    removed += 1;
                    bytes += size;
                }
                Err(e) => errors.push(format!("{en}: {e}")),
            }
        }
    }
    (removed, bytes, errors)
}

/// 主日志体积治理：超过 max_bytes 时 rename 成 `.bak-auto-<unix>` 留现场。
/// Ok(true) = 已轮转；Ok(false) = 未超限；Err = rename 失败（文件被运行中
/// 进程锁定等）——调用方记日志下轮再试，绝不 truncate 运行中的文件。
pub fn rotate_if_over(path: &Path, max_bytes: u64) -> Result<bool, String> {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size == 0 || size < max_bytes {
        return Ok(false);
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "无法取得文件名".to_string())?;
    let target = path.with_file_name(format!("{file_name}.bak-auto-{ts}"));
    if target.exists() {
        return Err(format!(
            "轮转目标 {} 已存在（同秒重复轮转？）",
            target.display()
        ));
    }
    std::fs::rename(path, &target).map_err(|e| e.to_string())?;
    Ok(true)
}

/// 把单个日志留档压成同名 .zip（Windows 资源管理器可直接打开核对内容），
/// 成功后删除原文件，返回压缩后字节。目标已存在（重名）报错不覆盖。
/// 会话轮转的 debug.log.<时间戳>、轮转的 .bak-auto-*、logback 未压的 .1/.2
/// 都走这里；已是 .zip/.gz 的归档由调用方跳过，绝不二次压缩。
pub fn compress_archive(path: &Path) -> Result<u64, String> {
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .ok_or_else(|| "无法取得文件名".to_string())?;
    let target = path.with_file_name(format!("{file_name}.zip"));
    if target.exists() {
        return Err(format!("压缩目标 {} 已存在", target.display()));
    }
    let f = std::fs::File::create(&target).map_err(|e| e.to_string())?;
    let mut zw = zip::ZipWriter::new(f);
    let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zw.start_file(file_name.as_str(), opts)
        .map_err(|e| e.to_string())?;
    std::io::copy(&mut data.as_slice(), &mut zw).map_err(|e| e.to_string())?;
    zw.finish().map_err(|e| e.to_string())?;
    std::fs::remove_file(path).map_err(|e| e.to_string())?;
    Ok(std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0))
}

/// 扫描各声明日志的同目录，把**未压缩**的衍生留档（`<主名>.` 开头、非
/// .pid/.zip/.gz——包括 debug.log 的会话轮转留档）压成 .zip 后删原文件。
/// 返回 (压缩数, 压缩后总字节, 失败明细)。与 cleanup_archives 同目录同前缀
/// 规则，先压后清：zip 留档同样走 14 天回收。
pub fn compress_uncompressed_archives(log_paths: &[String]) -> (u64, u64, Vec<String>) {
    let mut compressed = 0u64;
    let mut bytes = 0u64;
    let mut errors: Vec<String> = Vec::new();
    for lp in log_paths {
        let lpb = Path::new(lp);
        if lpb.is_dir() {
            continue;
        }
        let (dir, name) = match (lpb.parent(), lpb.file_name()) {
            (Some(d), Some(n)) => (d.to_path_buf(), n.to_string_lossy().to_string()),
            _ => continue,
        };
        let prefix = format!("{name}.");
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let ep = e.path();
            if !ep.is_file() {
                continue;
            }
            let en = e.file_name().to_string_lossy().to_string();
            if !en.starts_with(&prefix)
                || en.ends_with(".pid")
                || en.ends_with(".zip")
                || en.ends_with(".gz")
            {
                continue;
            }
            match compress_archive(&ep) {
                Ok(zb) => {
                    compressed += 1;
                    bytes += zb;
                }
                Err(e) => errors.push(format!("{en}: {e}")),
            }
        }
    }
    (compressed, bytes, errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("dfy-janitor-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn cleanup_removes_old_archives_keeps_fresh_and_main_log() {
        let dir = tmp_dir("arch");
        let main = dir.join("app.log");
        fs::write(&main, b"main").unwrap();
        // 旧归档：mtime 设为 20 天前
        let old = dir.join("app.log.2020-01-01.0.gz");
        fs::write(&old, b"old-archive").unwrap();
        let old_ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 20 * 86400;
        set_mtime(&old, old_ts);
        // 新归档：现在
        let fresh = dir.join("app.log.bak-123");
        fs::write(&fresh, b"fresh").unwrap();
        // .pid 永不删
        let pid = dir.join("app.log.pid");
        fs::write(&pid, b"123").unwrap();

        let lp = vec![main.to_string_lossy().to_string()];
        let (removed, _bytes, errors) = cleanup_archives(&lp, 14);
        assert!(errors.is_empty());
        assert_eq!(removed, 1, "只删超期的旧归档");
        assert!(!old.exists());
        assert!(fresh.exists(), "保留期内的归档不动");
        assert!(main.exists(), "主日志永不删");
        assert!(pid.exists(), ".pid 永不删");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_keep_days_zero_clears_all_derived() {
        let dir = tmp_dir("arch0");
        let main = dir.join("app.log");
        fs::write(&main, b"main").unwrap();
        fs::write(dir.join("app.log.1"), b"a").unwrap();
        fs::write(dir.join("app.log.2"), b"b").unwrap();
        let lp = vec![main.to_string_lossy().to_string()];
        let (removed, _, _) = cleanup_archives(&lp, 0);
        assert_eq!(removed, 2);
        assert!(main.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_only_when_over_limit_and_keeps_site_copy() {
        let dir = tmp_dir("rot");
        let main = dir.join("spawn.log");
        fs::write(&main, b"tiny").unwrap();
        assert!(!rotate_if_over(&main, 100).unwrap(), "未超限不轮转");
        assert!(main.exists());

        fs::write(&main, vec![b'x'; 200]).unwrap();
        assert!(rotate_if_over(&main, 100).unwrap(), "超限应轮转");
        assert!(!main.exists(), "主日志改名腾位");
        let rotated = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("spawn.log.bak-auto-")
            })
            .expect("轮转现场应存在");
        assert_eq!(fs::metadata(rotated.path()).unwrap().len(), 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotate_missing_file_is_noop() {
        let dir = tmp_dir("rot2");
        let missing = dir.join("nope.log");
        assert!(!rotate_if_over(&missing, 10).unwrap(), "文件不存在=未超限");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compress_archive_zips_and_removes_source() {
        let dir = tmp_dir("zip");
        let src = dir.join("debug.log.20261212-101500");
        fs::write(&src, b"session log body").unwrap();
        let zb = compress_archive(&src).expect("压缩成功");
        assert!(!src.exists(), "原文件删除");
        let zp = dir.join("debug.log.20261212-101500.zip");
        assert!(zp.exists());
        assert_eq!(fs::metadata(&zp).unwrap().len(), zb);
        // zip 内容可读回
        let mut f = fs::File::open(&zp).unwrap();
        let mut ar = zip::ZipArchive::new(&mut f).unwrap();
        assert_eq!(ar.len(), 1);
        let mut out = String::new();
        std::io::Read::read_to_string(&mut ar.by_index(0).unwrap(), &mut out).unwrap();
        assert_eq!(out, "session log body");
        // 已压缩的不重复压：zip 前缀匹配但 .zip 后缀跳过
        let (n, _, errs) =
            compress_uncompressed_archives(&[dir.join("debug.log").to_string_lossy().to_string()]);
        assert!(errs.is_empty());
        assert_eq!(n, 0, "已是 .zip 的留档不二次压缩");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compress_uncompressed_archives_compresses_session_rotations() {
        let dir = tmp_dir("sess");
        let main = dir.join("debug.log");
        fs::write(&main, b"current").unwrap(); // 主日志本体永不压
        fs::write(dir.join("debug.log.20261212-090000"), b"old session").unwrap();
        let (n, _, errs) = compress_uncompressed_archives(&[main.to_string_lossy().to_string()]);
        assert!(errs.is_empty());
        assert_eq!(n, 1);
        assert!(main.exists(), "主日志本体不动");
        assert!(
            dir.join("debug.log.20261212-090000.zip").exists(),
            "会话留档压成 .zip（14 天后由 cleanup_archives 回收）"
        );
        assert!(!dir.join("debug.log.20261212-090000").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn set_mtime(p: &Path, secs: u64) {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        std::fs::File::options()
            .write(true)
            .open(p)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(t))
            .unwrap();
    }
}
