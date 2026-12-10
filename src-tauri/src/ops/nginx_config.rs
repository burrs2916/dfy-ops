//! Nginx 反向代理配置可视化运维（conf/nginx.conf 指令级读写）。
//!
//! 背景：nginx.conf 是块嵌套结构，但运维关心的指令（listen / server_name / root /
//! proxy_pass / 日志）在整个文件中都是唯一的——逐行原地替换足够稳，不引入复杂解析器。
//!
//! 可运维字段（与 install.rs build_nginx_conf 模板一一对应）：
//!   - listen_port      监听端口（server 块 listen 指令）
//!   - server_name      主机名（server_name）
//!   - frontend_root    前端静态目录（root）
//!   - backend_host     后端 API 反代主机（proxy_pass 提取）
//!   - backend_port     后端 API 反代端口（proxy_pass 提取）
//!   - access_log       访问日志路径
//!   - error_log        错误日志路径

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 可运维的 nginx.conf 字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NginxConfig {
    pub listen_port: String,
    pub server_name: String,
    pub frontend_root: String,
    pub backend_host: String,
    pub backend_port: String,
    pub access_log: String,
    pub error_log: String,
}

/// nginx.conf 路径：`{install_dir}/conf/nginx.conf`。
pub fn config_path(install_dir: &Path) -> PathBuf {
    install_dir.join("conf").join("nginx.conf")
}

/// gateway-console 托管块 marker（install.rs 的模板用同一对常量追加/摘除）。
/// parse/apply 必须感知该块：它自带 listen 4200 与三条 proxy_pass、一个 root——
/// 不跳过的话，解析会把主站端口读成 4200（文件里它在主 server 之后，逐行覆盖
/// 取到最后一个 listen），保存一次会把块内 listen/proxy_pass/root 全部替换成
/// 主站值（两个 server 同端口 duplicate listen → nginx 拒载，改端口后前端全挂）。
pub const GW_CONSOLE_BLOCK_START: &str = "# >>> dfy-ops gateway-console (auto) >>>";
pub const GW_CONSOLE_BLOCK_END: &str = "# <<< dfy-ops gateway-console (auto) <<<";

/// 从一行指令中提取 (指令名, 原始分隔空格数, 值字符串)。
/// `"listen       80;"` → `("listen", 7, "80")`。
fn parse_directive_with_spacing(line: &str) -> Option<(&str, usize, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let space_pos = trimmed.find(' ')?;
    let name = &trimmed[..space_pos];
    let rest = &trimmed[space_pos..];
    let spacing = rest.chars().take_while(|c| *c == ' ').count();
    let val = rest[spacing..].trim().trim_end_matches(';').to_string();
    if val.is_empty() {
        return None;
    }
    Some((name, spacing, val))
}

/// 从一行指令中提取 "key value" 部分（指令名 + 空格 + 值，忽略末尾分号和多余空格）。
/// 返回 (指令名, 值字符串)。如 `"listen       80;"` → `("listen", "80")`。
fn parse_directive(line: &str) -> Option<(&str, String)> {
    parse_directive_with_spacing(line).map(|(n, _, v)| (n, v))
}

/// 从 proxy_pass URL 提取 host 和 port。
/// `proxy_pass http://127.0.0.1:48085/api/;` → ("127.0.0.1", "48085")
fn parse_proxy_pass(val: &str) -> (String, String) {
    // 去掉前缀 http:// https:// 和末尾路径
    let stripped = val
        .trim()
        .trim_start_matches("http://")
        .trim_start_matches("https://");
    let mut parts = stripped.splitn(2, '/');
    let hostport = parts.next().unwrap_or("");
    let mut hp = hostport.rsplitn(2, ':');
    let port = hp.next().unwrap_or("").to_string();
    let host = hp.next().unwrap_or("").to_string();
    (host, port)
}

/// 用 host/port 拼接回 proxy_pass 值：`http://{host}:{port}/admin-api/`（ruoyi-vue-pro 标准前缀）。
fn build_proxy_pass(host: &str, port: &str) -> String {
    if host.is_empty() || port.is_empty() {
        return String::new();
    }
    format!("http://{host}:{port}/admin-api/")
}

/// 从 nginx.conf 文本解析运维字段。
/// 只解析主站 server 块：gateway-console marker 块（listen 4200 / 三条反代 /
/// 自己的 root）整体跳过——否则「最后一个 listen/proxy_pass 胜出」会把主站
/// 端口读成 4200、反代目标读成 8085，检测/访问地址/面板全跟着错。
pub fn parse(text: &str) -> NginxConfig {
    let mut cfg = NginxConfig::default();
    let mut in_gw = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with(GW_CONSOLE_BLOCK_START) {
            in_gw = true;
            continue;
        }
        if t.starts_with(GW_CONSOLE_BLOCK_END) {
            in_gw = false;
            continue;
        }
        if in_gw {
            continue;
        }
        let Some((name, val)) = parse_directive(line) else {
            continue;
        };
        match name {
            "listen" => cfg.listen_port = val,
            "server_name" => cfg.server_name = val,
            "root" => cfg.frontend_root = val,
            "proxy_pass" => {
                let (h, p) = parse_proxy_pass(&val);
                cfg.backend_host = h;
                cfg.backend_port = p;
            }
            "access_log" => cfg.access_log = val,
            "error_log" => cfg.error_log = val,
            _ => {}
        }
    }
    cfg
}

/// 用 new_cfg 的值逐行替换 nginx.conf 中对应指令（保留原有缩进和格式）。
/// 字段为空字符串时不覆盖原值。
/// gateway-console marker 块内的行原样保留——它是「勿手动编辑」的自动托管块，
/// listen 4200 / 三条反代 / root 不属于主站运维字段，全局替换会把它改坏。
pub fn apply(text: &str, new_cfg: &NginxConfig) -> String {
    let mut out = Vec::with_capacity(text.lines().count());
    let mut in_gw = false;
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with(GW_CONSOLE_BLOCK_START) {
            in_gw = true;
            out.push(line.to_string());
            continue;
        }
        if t.starts_with(GW_CONSOLE_BLOCK_END) {
            in_gw = false;
            out.push(line.to_string());
            continue;
        }
        if in_gw {
            out.push(line.to_string());
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            out.push(line.to_string());
            continue;
        }
        let Some((name, spacing, _old_val)) = parse_directive_with_spacing(line) else {
            out.push(line.to_string());
            continue;
        };
        let new_val: Option<String> = match name {
            "listen" => {
                if !new_cfg.listen_port.is_empty() {
                    Some(new_cfg.listen_port.clone())
                } else {
                    None
                }
            }
            "server_name" => {
                if !new_cfg.server_name.is_empty() {
                    Some(new_cfg.server_name.clone())
                } else {
                    None
                }
            }
            "root" => {
                if !new_cfg.frontend_root.is_empty() {
                    Some(new_cfg.frontend_root.clone())
                } else {
                    None
                }
            }
            "proxy_pass" => {
                let v = build_proxy_pass(&new_cfg.backend_host, &new_cfg.backend_port);
                if !v.is_empty() {
                    Some(v)
                } else {
                    None
                }
            }
            "access_log" => {
                if !new_cfg.access_log.is_empty() {
                    Some(new_cfg.access_log.clone())
                } else {
                    None
                }
            }
            "error_log" => {
                if !new_cfg.error_log.is_empty() {
                    Some(new_cfg.error_log.clone())
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(v) = new_val {
            let indent = &line[..line.len() - line.trim_start().len()];
            let spaces = " ".repeat(spacing);
            out.push(format!("{indent}{name}{spaces}{v};"));
        } else {
            out.push(line.to_string());
        }
    }
    let mut result = out.join("\n");
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result
}

/// 读取 nginx.conf；文件不存在返回 None。
pub fn read(install_dir: &Path) -> Result<Option<NginxConfig>, String> {
    let path = config_path(install_dir);
    if !path.exists() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    Ok(Some(parse(&text)))
}

/// 有效监听端口（单一事实源 = nginx.conf 的 listen）：conf 缺失/解析失败回退 80。
/// 检测端口、健康探测、端口占用检查、访问地址全部经此取值——用户在配置中心
/// 改过端口、或安装时因 80 被保留区间占用自动换过端口，全链路自动跟随。
pub fn effective_port(install_dir: &Path) -> u16 {
    read(install_dir)
        .ok()
        .flatten()
        .and_then(|c| c.listen_port.trim().parse::<u16>().ok())
        .unwrap_or(80)
}

/// 平台站点入口端口（nginx 的有效监听端口，从注册表定位 nginx 安装目录）。
/// nginx 与 dfy-ui（静态站，页面由 nginx 直出）的检测/健康/占用检查统一用它——
/// 80 被 Windows 保留区间占用自动换端口后，全链路无需各自特判。
pub fn site_port() -> u16 {
    let dir = crate::ops::registry::services()
        .into_iter()
        .find(|s| s.id == "nginx")
        .map(|s| s.install_dir)
        .unwrap_or_else(|| "C:/services/nginx".into());
    effective_port(Path::new(&dir))
}

/// 安装期端口预检：**80 是站点标准端口，优先坚持用它**。
///
/// 80 不可绑时先强杀占用进程（应用已 requireAdministrator，有权杀）再重测——
/// 普通服务占 80（IIS/Apache/别的 nginx 等）杀掉即恢复 80，不再一冲突就换端口
/// （换端口曾导致访问地址全链路跟着变，用户以为前端坏了）。
/// 杀完仍不可绑才降级换端口：Hyper-V/WSL excluded port range、http.sys（pid 4）
/// 这类系统持有者杀不掉（无 LISTENING 进程或内核保留），只能换。
/// 返回 (选定端口, 是否从 80 换出)。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn pick_listen_port() -> (u16, bool) {
    const CANDIDATES: [u16; 5] = [8080, 8081, 8088, 8888, 18080];
    if !port_bindable(80) {
        let killed = crate::ops::process::kill_port_occupants(80);
        if !killed.is_empty() {
            crate::debug_log::entry(
                crate::debug_log::APP_SCOPE,
                "INFO",
                "install_prepare",
                "kill_port_80",
                &format!("80 被占用，已强杀占用进程 {killed:?}，坚持使用 80"),
            );
        }
        // kill 返回到 TCP 表释放有短暂延迟：轮询等一小段时间再判
        for _ in 0..30 {
            if port_bindable(80) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if port_bindable(80) {
        return (80, false);
    }
    // 80 杀完仍不可绑（系统保留区间/内核持有）：降级候选端口
    for p in CANDIDATES {
        if port_bindable(p) {
            crate::debug_log::entry(
                crate::debug_log::APP_SCOPE,
                "WARN",
                "install_prepare",
                "port_80_unusable",
                &format!("80 无法绑定（系统保留/占用且杀不掉），改用 {p}"),
            );
            return (p, true);
        }
    }
    // 全候选被占（极端）：仍回 80——如实让启动失败带回原因，不静默乱选
    (80, false)
}

/// 端口当前能否绑定（bind 即测即放；被保留区间/被占用/权限不足都会失败）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn port_bindable(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// 原子写回 nginx.conf：临时文件 + rename。
/// 写回前执行 [`sanitize_pid`]：v0.2.29 之前生成的模板把 `pid` 写进了
/// server 块，nginx 启动直接 [emerg] 拒载。保存任意配置都会顺带修复旧布局，
/// 已装机器无需重装。
pub fn write(install_dir: &Path, cfg: &NginxConfig) -> Result<PathBuf, String> {
    let path = config_path(install_dir);
    if !path.exists() {
        return Err(format!(
            "nginx.conf 不存在：{}。请先安装 Nginx（资源目录 nginx 包）",
            path.display()
        ));
    }
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let new_text = sanitize_pid(&apply(&text, cfg), install_dir);
    let tmp = path.with_extension("conf.tmp");
    std::fs::write(&tmp, &new_text).map_err(|e| format!("写入临时文件失败：{e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("替换 nginx.conf 失败：{e}"))?;
    Ok(path)
}

/// 修复历史模板的 `pid` 位置：pid 指令只允许出现在 main 上下文（文件顶部），
/// 出现在 http{}/server{} 内会导致 nginx 拒绝启动。步骤：
/// 1. 删除所有 `pid ...;` 行（含注释行内的误植）
/// 2. 在首个 `worker_processes` 行后插入正确的 pid 行（找不到就插在 events 之前）
pub fn sanitize_pid(text: &str, install_dir: &Path) -> String {
    let home = install_dir.to_string_lossy().replace('\\', "/");
    let correct = format!("pid        {home}/logs/nginx.pid;");
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let t = line.trim_start();
        if t.starts_with("pid ") || t.starts_with("pid\t") {
            continue; // 丢弃所有旧 pid 行（任何上下文）
        }
        out.push(line.to_string());
        // main 上下文插入点：worker_processes 行之后（此时还没进任何块）
        if t.starts_with("worker_processes") {
            out.push(correct.clone());
        }
    }
    // 模板异常（没有 worker_processes）也要保证 pid 在 main 区：插到最前
    let joined = out.join("\n");
    if !joined.contains(&correct) {
        let mut lines = vec![correct];
        lines.extend(out);
        return lines.join("\n");
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"worker_processes  1;

events {
    worker_connections  1024;
}

http {
    include       mime.types;
    default_type  application/octet-stream;

    sendfile        on;
    keepalive_timeout  65;

    server {
        listen       80;
        server_name  localhost;

        root  C:/services/dfy-ui-admin-vue3-master;
        index index.html index.htm;

        location / {
            try_files $uri $uri/ /index.html;
        }

        location /admin-api/ {
            proxy_pass http://127.0.0.1:48085/admin-api/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
        }

        # 积木报表/大屏页面与静态资源（此前缺这组转发，经 nginx 域名打开报表 404）。
        # nginx 前缀 location 按最长匹配优先，/jmreport/ 等长前缀天然赢过 location /，
        # 不会被 SPA 的 try_files 兜底吞掉；proxy_pass 带同路径，URI 原样透传。
        location /jmreport/ {
            proxy_pass http://127.0.0.1:48085/jmreport/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
        }

        location /drag/ {
            proxy_pass http://127.0.0.1:48085/drag/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
        }

        location /jimubi/ {
            proxy_pass http://127.0.0.1:48085/jimubi/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
        }

        error_log  C:/services/nginx/logs/error.log;
        access_log C:/services/nginx/logs/access.log;
        pid        C:/services/nginx/logs/nginx.pid;
    }
}
"#;

    #[test]
    fn parse_extracts_all_directives() {
        let c = parse(SAMPLE);
        assert_eq!(c.listen_port, "80");
        assert_eq!(c.server_name, "localhost");
        assert_eq!(c.frontend_root, "C:/services/dfy-ui-admin-vue3-master");
        assert_eq!(c.backend_host, "127.0.0.1");
        assert_eq!(c.backend_port, "48085");
        assert_eq!(c.access_log, "C:/services/nginx/logs/access.log");
        assert_eq!(c.error_log, "C:/services/nginx/logs/error.log");
    }

    #[test]
    fn apply_replaces_and_preserves_format() {
        let new = NginxConfig {
            listen_port: "8080".into(),
            server_name: "dfy.example.com".into(),
            backend_host: "192.168.56.101".into(),
            backend_port: "48085".into(),
            ..Default::default()
        };
        let out = apply(SAMPLE, &new);
        // 修改的指令原地替换
        assert!(out.contains("listen       8080;"), "缩进应保留: {out}");
        assert!(out.contains("server_name  dfy.example.com;"), "{out}");
        assert!(
            out.contains("proxy_pass http://192.168.56.101:48085/admin-api/;"),
            "{out}"
        );
        // 未改的指令保持原值
        assert!(out.contains("listen       8080;"));
        assert!(out.contains("root  C:/services/dfy-ui-admin-vue3-master;"));
        assert!(out.contains("access_log C:/services/nginx/logs/access.log;"));
        // 块结构、其他指令完全不动
        assert!(out.contains("try_files $uri $uri/ /index.html;"));
        assert!(out.contains("worker_connections  1024;"));
    }

    #[test]
    fn apply_roundtrip_parse() {
        let new = NginxConfig {
            listen_port: "9090".into(),
            backend_host: "10.0.0.5".into(),
            backend_port: "48086".into(),
            ..Default::default()
        };
        let out = apply(SAMPLE, &new);
        let c = parse(&out);
        assert_eq!(c.listen_port, "9090");
        assert_eq!(c.backend_host, "10.0.0.5");
        assert_eq!(c.backend_port, "48086");
        // 未改字段保持原值
        assert_eq!(c.server_name, "localhost");
    }

    /// v0.2.29 之前的模板把 pid 写进 server 块（nginx [emerg] 拒载）——
    /// sanitize 必须把它挪到 main 上下文顶部，其余内容原样保留。
    #[test]
    fn sanitize_pid_repairs_legacy_layout() {
        let home = std::path::Path::new("C:/services/nginx");
        let out = sanitize_pid(SAMPLE, home);
        // 旧位置的 pid 行消失
        assert!(!out.contains("pid        C:/services/nginx/logs/nginx.pid; }"));
        let pid_lines: Vec<&str> = out
            .lines()
            .filter(|l| l.trim_start().starts_with("pid "))
            .collect();
        assert_eq!(pid_lines.len(), 1, "pid 应恰好出现一次: {out}");
        // 唯一的 pid 行必须在 events { 之前（main 上下文）
        let pid_idx = out.lines().position(|l| l.starts_with("pid ")).unwrap();
        let events_idx = out
            .lines()
            .position(|l| l.trim_start().starts_with("events"))
            .unwrap();
        assert!(pid_idx < events_idx, "pid 必须在 main 区: {out}");
        // 其余指令原样
        assert!(out.contains("worker_connections  1024;"));
        assert!(out.contains("try_files $uri $uri/ /index.html;"));
        assert!(out.contains("proxy_pass http://127.0.0.1:48085/admin-api/;"));
    }

    /// 新布局（pid 已在 main 区）sanitize 必须幂等——内容零变化。
    #[test]
    fn sanitize_pid_is_idempotent() {
        let home = std::path::Path::new("C:/services/nginx");
        let once = sanitize_pid(SAMPLE, home);
        let twice = sanitize_pid(&once, home);
        assert_eq!(once, twice, "二次修复应零变化");
    }

    #[test]
    fn empty_field_preserves_original() {
        let new = NginxConfig::default(); // 全部空
        let out = apply(SAMPLE, &new);
        // 所有指令保持不变
        let c = parse(&out);
        assert_eq!(c.listen_port, "80");
        assert_eq!(c.backend_host, "127.0.0.1");
        assert_eq!(c.server_name, "localhost");
    }

    /// 带 gateway-console 托管块的真实布局（主 server 在前、marker 块在 http 末尾）。
    const SAMPLE_WITH_GW: &str = r#"worker_processes  1;

events {
    worker_connections  1024;
}

http {
    server {
        listen       8080;
        server_name  localhost;

        root  C:/services/dfy-ui-admin-vue3-master;

        location /admin-api/ {
            proxy_pass http://127.0.0.1:48085/admin-api/;
        }
    }

# >>> dfy-ops gateway-console (auto) >>> 静态托管，勿手动编辑
server {
    listen 4200;
    server_name localhost;

    root "C:/services/gateway-console/dist";

    location /api/ {
        proxy_pass http://127.0.0.1:8084;
    }

    location /admin-api/ {
        proxy_pass http://127.0.0.1:48085;
    }

    location /ws {
        proxy_pass http://127.0.0.1:8085;
    }
}
# <<< dfy-ops gateway-console (auto) <<<
}
"#;

    /// 解析必须只认主站块：gateway 块在文件末尾，逐行覆盖会把主站端口读成
    /// 4200、反代读成 8085、root 读成 gateway 的 dist——检测/面板/访问地址全错。
    #[test]
    fn parse_skips_gateway_block() {
        let c = parse(SAMPLE_WITH_GW);
        assert_eq!(c.listen_port, "8080", "主站 listen，不是 gateway 的 4200");
        assert_eq!(c.backend_port, "48085", "主站反代，不是 gateway 的 8085");
        assert_eq!(c.backend_host, "127.0.0.1");
        assert_eq!(
            c.frontend_root, "C:/services/dfy-ui-admin-vue3-master",
            "主站 root，不是 gateway 的 dist"
        );
    }

    /// 保存主站配置绝不能碰 gateway 块：块内 listen/proxy_pass/root 逐字保留
    /// （否则两个 server 同端口 duplicate listen → nginx 拒载，前端全挂）。
    #[test]
    fn apply_preserves_gateway_block_verbatim() {
        let new = NginxConfig {
            listen_port: "88".into(),
            backend_host: "192.168.56.101".into(),
            backend_port: "48085".into(),
            ..Default::default()
        };
        let out = apply(SAMPLE_WITH_GW, &new);
        // 主站已改
        assert!(out.contains("listen       88;"), "{out}");
        assert!(
            out.contains("proxy_pass http://192.168.56.101:48085/admin-api/;"),
            "{out}"
        );
        // gateway 块逐字保留
        let gw_start = out.find(GW_CONSOLE_BLOCK_START).unwrap();
        let gw_end = out.find(GW_CONSOLE_BLOCK_END).unwrap();
        let orig_start = SAMPLE_WITH_GW.find(GW_CONSOLE_BLOCK_START).unwrap();
        let orig_end = SAMPLE_WITH_GW.find(GW_CONSOLE_BLOCK_END).unwrap();
        assert_eq!(
            &out[gw_start..gw_end + GW_CONSOLE_BLOCK_END.len()],
            &SAMPLE_WITH_GW[orig_start..orig_end + GW_CONSOLE_BLOCK_END.len()],
            "gateway 块必须逐字不变"
        );
        assert!(out.contains("listen 4200;"), "gateway 监听不能被改: {out}");
        assert!(
            out.contains("proxy_pass http://127.0.0.1:8085;"),
            "gateway WS 反代不能被改: {out}"
        );
        // 改完再解析仍是主站字段（roundtrip 稳定）
        let c = parse(&out);
        assert_eq!(c.listen_port, "88");
        assert_eq!(c.backend_port, "48085");
    }
}
