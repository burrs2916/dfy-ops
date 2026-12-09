//! 环境检测结果持久化（`env-report-cache.json`，与 ops-events.jsonl 同源目录）。
//!
//! 触发策略（2026-12-09 定案，用户要求）：
//! - 进页面 / 应用重启：直接读持久缓存，**不重探**（全量探测含多次子进程调用，
//!   Windows 上一次十几秒，每次进页面都探会严重影响性能与体验）
//! - 只有「状态更新」才 force 重探一次：安装/卸载完成、服务启停、手动「重新检查」
//! - 重探结果回写本文件，下次启动接着用
//!
//! 写入为 best-effort（temp + rename 原子替换）：缓存损坏或写失败都不影响主流程
//!——下次 force 重探自然重建。

use std::path::PathBuf;
use std::sync::OnceLock;

use crate::ops::environment::ServiceEnvReport;

static PATH: OnceLock<PathBuf> = OnceLock::new();

/// 注册持久化文件路径（进程启动时调用，与 ops_events::init_path 同源目录）。
pub fn init_path(dir: PathBuf) {
    let _ = PATH.set(dir.join("env-report-cache.json"));
}

fn path() -> Option<&'static PathBuf> {
    PATH.get()
}

/// 读取上次持久化的全量检测结果。文件不存在 / 损坏 / 未初始化 → None
///（调用方退化为「无缓存 → 检测一次」）。
pub fn load() -> Option<Vec<ServiceEnvReport>> {
    let p = path()?;
    let text = std::fs::read_to_string(p).ok()?;
    let reports: Vec<ServiceEnvReport> = serde_json::from_str(&text).ok()?;
    if reports.is_empty() {
        return None;
    }
    Some(reports)
}

/// 原子写入全量检测结果（写临时文件后 rename，避免半截文件被下次启动读到）。
/// best-effort：任何失败只留 debug 痕迹，不打断检测主流程。
pub fn save(reports: &[ServiceEnvReport]) {
    let Some(p) = path() else { return };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(text) = serde_json::to_string(reports) else {
        return;
    };
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, text).is_ok() {
        let _ = std::fs::rename(&tmp, p);
    }
}
