//! dfy-ops 会话级诊断日志。
//!
//! 独立于 tracing 管道（tracing 打 stdout 用于开发期），debug.log 是 plain-text、
//! 启动时截断的诊断文件——用户提交 bug 时要附这个文件。
//!
//! 参考 biosphere-terminal-app 的 infra/logging/debug_log.rs。
//!
//! 单文件写入（解析链在 lib.rs::resolve_debug_log_paths，运行期只有一个 debug.log）：
//!     %APPDATA%\dfy-ops\debug.log（Roaming，用户已知悉并检查的位置），
//!     兜底 %LOCALAPPDATA%\dfy-ops\debug.log → exe 同级 → cwd。
//!     历史曾是「多路径同时写」（LOCALAPPDATA/APPDATA/exe 同级各一份、内容相同），
//!     2026-12-09 按用户要求收敛为单文件，兜底只在解析期逐级退让。
//!     2026-12-12 起主路径定为 Roaming（用户线上一直在 %APPDATA%\dfy-ops 找日志，
//!     此前主路径在 LOCALAPPDATA 导致「目录空空如也」的误会），每次启动会话轮转。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

pub const DEBUG_LOG_MAX_SIZE: u64 = 5 * 1024 * 1024; // 5 MB 截断
const MAX_DETAIL_LEN: usize = 4096;

pub type DebugLogPaths = Arc<Vec<PathBuf>>;

static PATHS: OnceLock<DebugLogPaths> = OnceLock::new();
static SEQ: AtomicU64 = AtomicU64::new(0);

/// 注册所有 debug.log 写入路径，进程启动时调用一次。后续调用忽略。
pub fn init_paths(paths: DebugLogPaths) {
    let _ = PATHS.set(paths);
}

/// 返回已注册路径的副本；init_paths 之前调用返回空。
/// 供 /api/diagnostics 上报给前端——应用自己报告日志写在哪，用户不用猜。
pub fn registered_paths() -> Vec<PathBuf> {
    PATHS.get().map(|p| p.as_ref().clone()).unwrap_or_default()
}

/// 启动会话轮转：上一会话的 debug.log 改名留档（`debug.log.<时间戳>`），
/// 本次会话从空白开始。留档名以主日志名加「.」开头——日志保洁把它当衍生
/// 文件管理：先压缩成 .zip，14 天后回收。空文件/改名失败（被占用等）都
/// 不算错误，直接复用原文件接着写。返回留档文件名（无需留档返回 None）。
pub fn rotate_session(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        return None;
    }
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let target = path.with_file_name(format!("debug.log.{ts}"));
    if std::fs::rename(path, &target).is_ok() {
        Some(
            target
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        )
    } else {
        None
    }
}

/// 单个 debug.log 路径的实时探测结果（诊断自检用）。
pub struct PathProbe {
    pub path: PathBuf,
    pub exists: bool,
    pub size: u64,
    pub modified: u64,
    pub write_ok: bool,
    pub error: Option<String>,
}

/// 诊断自检：向所有已注册路径**实际写入一行**探测日志，并带回写入后的文件元数据。
/// 「日志没在被记录」不再靠打开文件夹对着一个不增长的旧文件发呆——
/// 设置页当场可见：路径、大小、最近写入时间、本次探测写入成败与原因。
/// 探测行本身也是正常日志（[App] INFO phase=diagnostics）。
pub fn probe_write() -> Vec<PathProbe> {
    let msg = "[App] INFO phase=diagnostics evt=probe | 诊断自检：debug.log 实时写入探测";
    PATHS
        .get()
        .map(|paths| {
            paths
                .iter()
                .map(|path| {
                    let (mut write_ok, mut error) = (true, None);
                    if let Err(e) = write_line(path, msg) {
                        write_ok = false;
                        error = Some(e.to_string());
                    }
                    let (exists, size, modified) = match std::fs::metadata(path) {
                        Ok(m) => (
                            true,
                            m.len(),
                            m.modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_secs())
                                .unwrap_or(0),
                        ),
                        Err(_) => (false, 0, 0),
                    };
                    PathProbe {
                        path: path.clone(),
                        exists,
                        size,
                        modified,
                        write_ok,
                        error,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 读取 debug.log 尾部 n 行（取第一个读得到的已注册路径）。
/// 供诊断快照回显——用户把快照贴给维护方时，最近的日志现场一起带上，
/// 省一次打开文件的来回。未初始化/读不到时返回空（快照照常生成）。
pub fn tail_lines(n: usize) -> Vec<String> {
    let Some(paths) = PATHS.get() else {
        return Vec::new();
    };
    for path in paths.iter() {
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        let start = lines.len().saturating_sub(n);
        return lines[start..]
            .iter()
            .map(|l| {
                // entry 已限 4096 字符，但 write_line 直写不限——防个别长行撑爆快照
                if l.chars().count() > 500 {
                    let head: String = l.chars().take(500).collect();
                    format!("{head}…")
                } else {
                    (*l).to_string()
                }
            })
            .collect();
    }
    Vec::new()
}

/// 追加一行到单个 debug.log 文件。
/// Best-effort：返回 Result 但调用方可以 `.ok()` 忽略——debug.log 挂了不能拖垮主流程。
/// 文件超过 5MB 时先截断再写。
pub fn write_line(path: &Path, message: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // 超 5MB 先截断
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.len() >= DEBUG_LOG_MAX_SIZE {
            let _ = std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(path);
        }
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let time_ms = chrono::Local::now().format("%H:%M:%S%.3f");
    // 整行先拼内存、再一次 write_all 落盘：`writeln!` 会按格式分段发起多个
    // write syscall，API 线程与看门狗/启停操作并发写时行会互相穿插撕裂，
    // 排障时看到半截日志等于没看到。O_APPEND + 单次写 = 行级原子。
    let line = format!("[{unix}] #{seq:06} {time_ms} {message}\n");
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// 追加到**所有**已注册路径。内部逐条写，错了不影响其他路径。
pub fn write_to(paths: &DebugLogPaths, message: &str) {
    for path in paths.iter() {
        if let Err(e) = write_line(path, message) {
            // Windows GUI 子系统下 stderr 无效，eprintln 会 panic——只在 debug 构建打；
            // release 构建不用 e，加 _ 前缀消 unused 警告（CI 声音要干净）
            #[cfg(debug_assertions)]
            eprintln!("[debug_log] 写入失败 {}: {e}", path.display());
            #[cfg(not(debug_assertions))]
            let _ = e;
        }
    }
}

/// 追加到进程全局 debug.log 位置。init_paths 之前调用会静默丢弃。
pub fn write(message: &str) {
    match PATHS.get() {
        Some(paths) => write_to(paths, message),
        None => {
            #[cfg(debug_assertions)]
            eprintln!("[debug_log:uninit] {message}");
        }
    }
}

// ── 结构化 entry（仿 biosphere 的 structured，但简化成我们需要的 scope）───

pub const MQTT_SCOPE: &str = "MQTT";
#[allow(dead_code)]
pub const REDIS_SCOPE: &str = "Redis";
pub const HTTP_SCOPE: &str = "HTTP";
#[allow(dead_code)]
pub const APP_SCOPE: &str = "App";

/// 结构化 entry：scope + level + phase + evt + detail
/// 格式：
///     [MQTT] #000042 12:34:56.789 INFO  phase=connect evt=enter | host=192.168.56.1 port=18830 ...
pub fn entry(scope: &str, level: &str, phase: &str, evt: &str, detail: &str) {
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let time_ms = chrono::Local::now().format("%H:%M:%S%.3f");
    let line = format!(
        "[{scope}] #{seq:06} {time_ms} {level:<5} phase={phase} evt={evt} | {}",
        clamp(&one_line(detail), MAX_DETAIL_LEN)
    );
    write(&line);
}

// ── tracing → debug.log 桥 ────────────────────────────────────────
//
// 背景：tracing 此前只打 stdout。Windows 发布态是 GUI 子系统（没有控制台），
// 端口绑定失败、运维 API 异常退出这类启动期关键错误一个字都留不下——
// 用户拿 debug.log 排障时完全看不到，正是「出错时日志里定位不到」的元凶之一。
//
// 本 writer 让所有 tracing 事件双写：stdout（开发态终端，保留颜色）+
// debug.log（发布态唯一可达落点，剥掉 ANSI 后按 debug.log 前缀落盘）。
// 用法（lib.rs）：tracing_subscriber::fmt().with_writer(TraceMakeWriter)

pub struct TraceMakeWriter;

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TraceMakeWriter {
    type Writer = TraceWriter;
    fn make_writer(&'a self) -> TraceWriter {
        TraceWriter { buf: String::new() }
    }
}

pub struct TraceWriter {
    buf: String,
}

impl std::io::Write for TraceWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // stdout 镜像：Windows GUI 子系统下句柄无效——错误忽略，绝不能 panic
        let _ = std::io::stdout().write_all(buf);
        self.buf.push_str(&String::from_utf8_lossy(buf));
        // fmt 先写事件内容、再单独补一个换行——攒到完整行才落盘
        while let Some(pos) = self.buf.find('\n') {
            let line: String = self.buf.drain(..=pos).collect();
            emit_trace(&line);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            emit_trace(&line);
        }
        Ok(())
    }
}

impl Drop for TraceWriter {
    fn drop(&mut self) {
        let _ = std::io::Write::flush(self);
    }
}

/// 一行 tracing 输出落盘：剥 ANSI、去尾部换行，空行不写。
fn emit_trace(line: &str) {
    let clean = strip_ansi(line);
    let clean = clean.trim_end();
    if !clean.is_empty() {
        write(clean);
    }
}

/// 去 ANSI 转义序列：tracing 的彩色输出（ESC [ ... m 等 CSI 序列）落盘前清洗，
/// debug.log 保持纯文本——带转义码的行既难读也干扰检索。
fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if it.peek() == Some(&'[') {
            // CSI 序列：ESC [ ... 终止于 0x40..=0x7E（tracing 的颜色码都属此类）
            it.next();
            for c2 in it.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c2) {
                    break;
                }
            }
        } else {
            // 其他孤立 ESC 序列：连同后一个字符一起丢弃
            let _ = it.next();
        }
    }
    out
}

// ── 工具函数 ────────────────────────────────────────────────────

fn one_line(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn clamp(value: &str, max: usize) -> String {
    let total = value.chars().count();
    if total <= max {
        return value.to_string();
    }
    let head: String = value.chars().take(max).collect();
    format!("{head}…<truncated, total {total} chars>")
}

// ── 秘密值脱敏 ───────────────────────────────────────────────────

#[allow(dead_code)]
pub fn redact(value: &str, secrets: &[&str]) -> String {
    let mut out = value.to_string();
    for secret in secrets {
        if secret.len() < 3 {
            continue;
        }
        if out.contains(secret) {
            out = out.replace(secret, "***REDACTED***");
        }
    }
    out
}

pub fn secret_shape(s: Option<&str>) -> String {
    match s {
        Some(v) if !v.is_empty() => format!("set(len={})", v.chars().count()),
        Some(_) => "empty".into(),
        None => "none".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_session_archives_nonempty_log() {
        let dir = std::env::temp_dir().join(format!("dfy-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("debug.log");
        // 空文件不留档
        std::fs::write(&log, b"").unwrap();
        assert!(rotate_session(&log).is_none(), "空 debug.log 无需轮转");
        assert!(log.exists());
        // 非空改名留档，名字保持「主名.」前缀（保洁按衍生文件压缩回收）
        std::fs::write(&log, b"previous session").unwrap();
        let archived = rotate_session(&log).expect("非空应留档");
        assert!(archived.starts_with("debug.log."));
        assert!(!log.exists(), "原文件改名腾位，本次会话从空白开始");
        assert!(dir.join(&archived).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_line_escapes_newlines() {
        assert_eq!(one_line("a\nb\tc"), "a\\nb\\tc");
    }

    #[test]
    fn clamp_keeps_multibyte_boundaries() {
        let s = "中文输出";
        assert!(clamp(s, 2).starts_with("中文"));
    }

    #[test]
    fn clamp_marks_truncation() {
        let s = "x".repeat(MAX_DETAIL_LEN + 5);
        let out = clamp(&s, MAX_DETAIL_LEN);
        assert!(out.contains("truncated"));
        assert!(out.contains(&(MAX_DETAIL_LEN + 5).to_string()));
    }

    #[test]
    fn strip_ansi_removes_color_codes() {
        // tracing 彩色输出的典型 CSI 颜色码 + 普通文本
        assert_eq!(strip_ansi("\u{1b}[32mINFO\u{1b}[0m hello"), "INFO hello");
        // 多段颜色码混合
        assert_eq!(strip_ansi("\u{1b}[1m\u{1b}[31merr\u{1b}[0m"), "err");
        // 无转义的纯文本原样保留
        assert_eq!(strip_ansi("plain 中文"), "plain 中文");
    }

    #[test]
    fn redact_masks_password() {
        assert!(redact("password=secret123", &["secret123"]).contains("***REDACTED***"));
        assert!(!redact("password=secret123", &["secret123"]).contains("secret123"));
    }

    #[test]
    fn redact_ignores_short_secrets() {
        assert_eq!(redact("ls -la", &["la"]), "ls -la");
    }

    #[test]
    fn secret_shape_never_leaks_value() {
        assert_eq!(secret_shape(Some("hunter2")), "set(len=7)");
        assert_eq!(secret_shape(Some("")), "empty");
        assert_eq!(secret_shape(None), "none");
    }
}
