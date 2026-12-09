//! 运维操作事件留痕（启停 / 安装 / 卸载的审计日志）。
//!
//! 与 debug.log 的分工：debug.log 是开发者诊断用（杂、每次启动截断）；
//! ops-events.jsonl 是运维审计用（只记关键操作、跨会话持久、界面可查）。
//! 用户诉求：80 端口常驻服务必须有「启停事件」控制——谁在什么时候
//! 对哪个组件做了什么操作、结果如何，维护时要能回看。
//!
//! 存储位置：与 debug.log 同目录（%LOCALAPPDATA%\identifier\ops-events.jsonl，
//! macOS = ~/Library/Application Support/identifier/）。
//! 格式：每行一条 JSON，超过 512KB 截断（审计不需要无限历史）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

static EVENTS_PATH: OnceLock<PathBuf> = OnceLock::new();
static SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_FILE_SIZE: u64 = 512 * 1024;
/// 读接口最多返回的事件条数（界面时间轴 + 展开都用它封顶）
pub const RECENT_LIMIT: usize = 100;

/// 注册事件文件路径（进程启动时调用，与 debug_log::init_paths 同源目录）。
pub fn init_path(dir: PathBuf) {
    let _ = EVENTS_PATH.set(dir.join("ops-events.jsonl"));
}

fn path() -> Option<&'static PathBuf> {
    EVENTS_PATH.get()
}

/// 记录一条运维事件。best-effort：写失败不拖垮主流程。
/// - `actor`：操作发起者（user=界面操作 / installer=安装管线 / watchdog=看门狗）
/// - `target`：组件 id（nginx / mysql / dfy-backend…）
/// - `action`：start / stop / install / uninstall / autostart…
/// - `ok`：是否成功
/// - `detail`：一句话结果说明（含失败原因）
pub fn record(actor: &str, target: &str, action: &str, ok: bool, detail: &str) {
    let Some(p) = path() else { return };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(p) {
        if meta.len() >= MAX_FILE_SIZE {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(p);
        }
    }
    let ts = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    // id：毫秒时间戳 + 进程内序号，唯一且单调——前端单条删除按它定位
    let id = format!(
        "{}-{:06}",
        chrono::Local::now().timestamp_millis(),
        SEQ.fetch_add(1, Ordering::Relaxed) % 1_000_000
    );
    let line = serde_json::json!({
        "id": id,
        "ts": ts.to_string(),
        "actor": actor,
        "target": target,
        "action": action,
        "ok": ok,
        "detail": detail,
    });
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
    {
        use std::io::Write;
        // 整行拼好再一次 write_all（同 debug_log::write_line）：
        // writeln! 分段写会与并发写入穿插，事件行被撕裂就没法回看了
        let mut s = line.to_string();
        s.push('\n');
        let _ = f.write_all(s.as_bytes());
    }
}

/// 事件条目（API 返回给前端的形态）。
#[derive(serde::Serialize, Clone)]
pub struct OpsEvent {
    pub id: String,
    pub ts: String,
    pub actor: String,
    pub target: String,
    pub action: String,
    pub ok: bool,
    pub detail: String,
}

/// 最近一次安装任务的结论（环境检测用，与修复状态同一事实源）。
#[derive(Debug, Clone, PartialEq)]
pub enum LastInstall {
    /// 最近一次 install 成功
    Success { ts: String },
    /// 最近一次 install 失败（携带时间与原因）
    Failed { ts: String, detail: String },
    /// 安装之后又成功卸载（环境缺失由 requires/端口检查项如实表达）
    Uninstalled { ts: String },
}

/// 最近安装任务结论——检测与修复状态完全对应的强制入口
///（2026-12-09 用户定案：安装失败绝不允许被端口/旧安装残留掩盖成「满足」，
/// dfy-ui 生产实测：解压失败但旧 index.html + nginx:80 都在，报告却全绿）。
pub fn last_install_state(target: &str) -> Option<LastInstall> {
    let p = path()?;
    last_install_state_in(p, target)
}

/// 同 `last_install_state`，路径显式传入（单元测试用临时文件，不碰全局 OnceLock）。
fn last_install_state_in(p: &std::path::Path, target: &str) -> Option<LastInstall> {
    let text = std::fs::read_to_string(p).ok()?;
    let mut install: Option<(String, bool, String)> = None; // (ts, ok, detail)
    let mut uninstall: Option<String> = None; // ts
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v["target"].as_str() != Some(target) {
            continue;
        }
        match v["action"].as_str() {
            Some("install") => {
                install = Some((
                    v["ts"].as_str().unwrap_or_default().to_string(),
                    v["ok"].as_bool().unwrap_or(false),
                    v["detail"].as_str().unwrap_or_default().to_string(),
                ));
            }
            Some("uninstall") if v["ok"].as_bool().unwrap_or(false) => {
                uninstall = Some(v["ts"].as_str().unwrap_or_default().to_string());
            }
            _ => {}
        }
    }
    let (ts, ok, detail) = install?;
    // 时间格式统一为 "%Y-%m-%d %H:%M:%S"，字符串比较即时间先后
    if uninstall.as_deref().is_some_and(|u| u > ts.as_str()) {
        return Some(LastInstall::Uninstalled {
            ts: uninstall.unwrap(),
        });
    }
    Some(if ok {
        LastInstall::Success { ts }
    } else {
        LastInstall::Failed { ts, detail }
    })
}

/// 读最近 `limit` 条事件（时间倒序：最新在前）。
pub fn recent(limit: usize) -> Vec<OpsEvent> {
    let Some(p) = path() else { return Vec::new() };
    let Ok(text) = std::fs::read_to_string(p) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(limit.max(1));
    lines[start..]
        .iter()
        .filter_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            Some(OpsEvent {
                id: v["id"].as_str().unwrap_or("").into(),
                ts: v["ts"].as_str().unwrap_or("").into(),
                actor: v["actor"].as_str().unwrap_or("").into(),
                target: v["target"].as_str().unwrap_or("").into(),
                action: v["action"].as_str().unwrap_or("").into(),
                ok: v["ok"].as_bool().unwrap_or(false),
                detail: v["detail"].as_str().unwrap_or("").into(),
            })
        })
        .rev()
        .collect()
}

/// 清空全部事件（用户在时间轴上点「清空」）。
pub fn clear() {
    let Some(p) = path() else { return };
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::File::create(p);
    crate::debug_log::entry(
        crate::ops::process::PROC_SCOPE,
        "INFO",
        "ops_events",
        "clear",
        "用户清空了运维事件时间轴",
    );
}

/// 删除单条事件（按 id 定位；旧格式无 id 的行保留不动）。
pub fn remove(id: &str) -> bool {
    let Some(p) = path() else { return false };
    let Ok(text) = std::fs::read_to_string(p) else {
        return false;
    };
    let kept: Vec<&str> = text
        .lines()
        .filter(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .and_then(|v| v["id"].as_str().map(|s| s.to_string()))
                .as_deref()
                != Some(id)
        })
        .collect();
    if kept.len() == text.lines().count() {
        return false; // 没找到目标行
    }
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(p, {
        let mut s = kept.join("\n");
        if !s.is_empty() {
            s.push('\n');
        }
        s
    }) {
        Ok(()) => {
            crate::debug_log::entry(
                crate::ops::process::PROC_SCOPE,
                "INFO",
                "ops_events",
                "remove",
                &format!("删除单条运维事件 id={id}"),
            );
            true
        }
        Err(e) => {
            crate::debug_log::entry(
                crate::ops::process::PROC_SCOPE,
                "ERROR",
                "ops_events",
                "remove_failed",
                &format!("删除事件 id={id} 失败：{e}"),
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_events(dir: &std::path::Path, lines: &[&str]) -> std::path::PathBuf {
        let p = dir.join("ops-events-test.jsonl");
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn ev(ts: &str, action: &str, ok: bool) -> String {
        serde_json::json!({
            "id": format!("{ts}-0"), "ts": ts, "actor": "installer",
            "target": "dfy-ui", "action": action, "ok": ok, "detail": "d"
        })
        .to_string()
    }

    /// 检测事实源时序：安装失败 → Failed；重装成功覆盖 → Success；
    /// 之后卸载成功 → Uninstalled（缺失交给 requires/端口表达）。
    #[test]
    fn last_install_state_follows_task_order() {
        let dir = std::env::temp_dir().join(format!("dfy-ops-events-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // 只有一次失败安装
        let p = write_events(&dir, &[&ev("2026-12-09 16:42:39", "install", false)]);
        assert!(
            matches!(
                last_install_state_in(&p, "dfy-ui"),
                Some(LastInstall::Failed { .. })
            ),
            "安装失败必须被检测到"
        );

        // 失败后重装成功 → 覆盖为成功
        let p = write_events(
            &dir,
            &[
                &ev("2026-12-09 16:42:39", "install", false),
                &ev("2026-12-09 17:05:00", "install", true),
            ],
        );
        assert!(
            matches!(
                last_install_state_in(&p, "dfy-ui"),
                Some(LastInstall::Success { .. })
            ),
            "重装成功后必须转绿"
        );

        // 成功安装后又卸载 → Uninstalled（不报「最近安装成功」误导）
        let p = write_events(
            &dir,
            &[
                &ev("2026-12-09 17:05:00", "install", true),
                &ev("2026-12-09 18:00:00", "uninstall", true),
            ],
        );
        assert!(
            matches!(
                last_install_state_in(&p, "dfy-ui"),
                Some(LastInstall::Uninstalled { .. })
            ),
            "卸载后不得再报安装成功"
        );

        // 卸载发起时落库的「影响提示」事件（action=notice）不是卸载结果——
        // 若被当成 uninstall(ok=true)，安装状态会被凭空吞掉（回归点）
        let p = write_events(
            &dir,
            &[
                &ev("2026-12-09 17:05:00", "install", true),
                &ev("2026-12-09 18:00:00", "notice", true),
            ],
        );
        assert!(
            matches!(
                last_install_state_in(&p, "dfy-ui"),
                Some(LastInstall::Success { .. })
            ),
            "notice 提示事件不得吞掉安装状态"
        );

        // 其他 target 的事件不串（gateway-console 的失败不影响 dfy-ui）
        let other = serde_json::json!({
            "id": "x", "ts": "2026-12-09 19:00:00", "actor": "installer",
            "target": "gateway-console", "action": "install", "ok": false, "detail": "d"
        })
        .to_string();
        let p = write_events(&dir, &[&ev("2026-12-09 17:05:00", "install", true), &other]);
        assert!(
            matches!(
                last_install_state_in(&p, "dfy-ui"),
                Some(LastInstall::Success { .. })
            ),
            "不同 target 的安装事件不得串台"
        );

        // 无事件 → None
        let p = write_events(&dir, &[]);
        assert!(last_install_state_in(&p, "dfy-ui").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
