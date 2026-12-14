//! 安装管线：JDK 解压安装 / MSI 静默安装 / ZIP 通用安装（MySQL/Redis）。

use std::io::Read;
use std::sync::Arc;

#[cfg(target_os = "windows")]
use super::jdk::{ensure_user_path_entry, find_compatible, probe_home_version, set_user_java_home};
#[cfg(target_os = "windows")]
use super::uninstall::mysql_data_initialized;
#[cfg(target_os = "windows")]
use super::{finish, JDK_DEFAULT_MAJOR};
use super::{EnvCache, RepairState};
#[cfg(target_os = "windows")]
use crate::debug_log;

/// java 免安装版验证：主目录可探出版本且达到最低大版本要求。
#[cfg(target_os = "windows")]
fn verify_java_home(home: &str, min_major: u32) -> Result<(u32, u32, u32), String> {
    let (maj, min, pat) = probe_home_version(home).ok_or_else(|| {
        format!("解压完成但 {home}\\bin\\java.exe 无法运行或无法识别版本，请确认安装包完整")
    })?;
    if maj < min_major {
        return Err(format!(
            "JDK 版本 {maj}.{min}.{pat} 低于要求的 {min_major}+，请更换安装包"
        ));
    }
    Ok((maj, min, pat))
}

/// 通用修复任务：本地资源目录里的 MSI 静默安装（java/mysql/redis/vernemq）。
/// 安装命令由 resource::msi_install_command 按目标软件生成（java 带
/// FeatureJavaHome/FeatureEnvironment 自动写 JAVA_HOME 与 PATH，其余 /quiet）。
/// 返回 Err 表示无法启动（已有任务在跑 / 平台不支持 / 无预置安装链路）。
#[cfg(target_os = "windows")]
pub fn start_resource_install(
    target: &'static str,
    msi_path: String,
    env_cache: EnvCache,
    state: Arc<RepairState>,
) -> Result<(), String> {
    // zip 兜底（dfy-spatial）：命令要等解压提取出安装程序才建得出来，此处先放行
    let pkg_lower = msi_path.to_lowercase();
    let zip_exed = target == "dfy-spatial" && pkg_lower.ends_with(".zip");
    if !zip_exed && crate::ops::resource::installer_command(target, &msi_path).is_none() {
        return Err(format!(
            "{} 没有预置的静默安装链路，请使用 AI 方案或手动安装",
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
        job.op = "install".into();
        job.stage = "install".into();
        job.ok = None;
        job.error = None;
        job.logs.clear();
    }
    tokio::spawn(async move {
        run_resource_install(state, target, msi_path, env_cache).await;
    });
    Ok(())
}

/// 非 Windows 平台：dev 机不提供本地安装包安装（交付平台是 Windows）。
#[cfg(not(target_os = "windows"))]
pub fn start_resource_install(
    target: &'static str,
    _msi_path: String,
    _env_cache: EnvCache,
    _state: Arc<RepairState>,
) -> Result<(), String> {
    Err(format!(
        "本地安装包安装仅支持 Windows 目标机，{} 请手动安装",
        crate::ops::resource::target_label(target)
    ))
}

// 在线下载安装链路已整体移除（2026-12-09 定案：交付机无外网，一切安装包
// 只从「设置 → 本地资源目录」取）。java 无本地包时由调用方给出放置指引。

/// 把预置安装命令拆成 (程序, 参数串)：双引号开头取到闭合引号为程序（不含引号），
/// 否则取首个空白前的 token。命令由 resource::installer_command 生成（非用户输入），
/// 无解析注入面；程序段与参数段随后各自做 PowerShell 单引号转义。
/// 安装与卸载（NSIS 卸载器）链路共用。
#[cfg(target_os = "windows")]
pub(crate) fn split_program_args(cmd: &str) -> (&str, &str) {
    let t = cmd.trim();
    if let Some(rest) = t.strip_prefix('"') {
        match rest.find('"') {
            Some(end) => (&rest[..end], rest[end + 1..].trim()),
            None => (t, ""),
        }
    } else {
        match t.find(' ') {
            Some(i) => (&t[..i], t[i + 1..].trim()),
            None => (t, ""),
        }
    }
}

/// 本地资源包安装流水线（Windows）：UAC 提权静默安装（MSI 走 msiexec / EXE 走
/// NSIS /S）→ 复探验证。安装包只来自资源目录（全本地交付，无在线下载）；
/// 验证仅 java 有可靠的注册表/目录扫描口径，其余目标以安装器退出码为准并提示重新检测。
#[cfg(target_os = "windows")]
async fn run_resource_install(
    state: Arc<RepairState>,
    target: &'static str,
    msi_path: String,
    env_cache: EnvCache,
) {
    state.log(format!(
        "开始修复：{}（本地安装包 {}）",
        crate::ops::resource::target_label(target),
        msi_path
    ));

    state.patch(|j| j.stage = "install".into());
    // zip 包裹的安装程序（dfy-spatial）：先解压提取 *.exe（排除卸载器，优先
    // setup/产品名命中的安装程序），提取出的路径接管后续 NSIS /S 静默安装。
    let msi_path = if target == "dfy-spatial" && msi_path.to_lowercase().ends_with(".zip") {
        state.log("检测到 ZIP 安装包：正在解压提取 NSIS 安装程序…");
        let dest = std::env::temp_dir().join("dfy-ops-spatial-extract");
        let _ = std::fs::remove_dir_all(&dest);
        let (zip_src, dest_s) = (msi_path.clone(), dest.to_string_lossy().to_string());
        let extracted =
            tokio::task::spawn_blocking(move || -> Result<Option<std::path::PathBuf>, String> {
                extract_zip(&zip_src, &dest_s)?;
                Ok(find_install_exe(&dest))
            })
            .await;
        match extracted {
            Ok(Ok(Some(exe))) => {
                state.log(format!("已提取安装程序：{}", exe.display()));
                exe.to_string_lossy().to_string()
            }
            Ok(Ok(None)) => {
                finish(
                    state,
                    env_cache,
                    false,
                    "ZIP 中未找到安装程序（*.exe），请检查安装包内容".into(),
                )
                .await;
                return;
            }
            Ok(Err(e)) => {
                finish(state, env_cache, false, format!("解压安装包失败：{e}")).await;
                return;
            }
            Err(e) => {
                finish(state, env_cache, false, format!("解压任务异常：{e}")).await;
                return;
            }
        }
    } else {
        msi_path
    };
    // installer_command 返回预置命令（"msiexec /i …" 或 "\"…\setup.exe" /S"），
    // 按首 token 拆 (程序, 参数串) 直接执行——应用整体 requireAdministrator，
    // 子进程继承管理员 token，无需 Start-Process/UAC 提权脚本。
    let Some(cmd) = crate::ops::resource::installer_command(target, &msi_path) else {
        finish(
            state,
            env_cache,
            false,
            "该目标没有预置的静默安装链路".into(),
        )
        .await;
        return;
    };
    let (program, args_part) = split_program_args(&cmd);
    let program = program.to_string();
    let args_part = args_part.to_string();
    let pkg_name = std::path::Path::new(&msi_path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| msi_path.clone());
    state.log(format!(
        "正在静默安装 {pkg_name}…（管理员上下文，无需确认框）"
    ));
    let install = tokio::task::spawn_blocking(move || {
        use std::os::windows::process::CommandExt;
        let mut c = crate::win_cmd::std_cmd(&program);
        // 参数串整体交给 CreateProcess（raw_arg，不经过 argv 重拼装），
        // 与原 Start-Process -ArgumentList 的字符串语义一致
        if !args_part.is_empty() {
            c.raw_arg(&args_part);
        }
        c.output()
    })
    .await;
    match install {
        Ok(Ok(out)) if out.status.success() => {
            state.log(format!("安装包执行完成：{pkg_name}"));
        }
        Ok(Ok(out)) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout_tail = {
                let s = String::from_utf8_lossy(&out.stdout);
                s.lines().rev().take(3).collect::<Vec<_>>().join(" | ")
            };
            finish(
                state,
                env_cache,
                false,
                format!(
                    "安装执行失败（退出码 {:?}）：{stderr} {stdout_tail}",
                    out.status.code()
                ),
            )
            .await;
            return;
        }
        Ok(Err(e)) => {
            finish(state, env_cache, false, format!("无法启动安装器：{e}")).await;
            return;
        }
        Err(e) => {
            finish(state, env_cache, false, format!("安装任务异常：{e}")).await;
            return;
        }
    }

    // ===== 复探验证 =====
    state.patch(|j| j.stage = "verify".into());
    if target == "java" {
        // java：注册表/目录扫描 + 绝对路径探测（新 PATH 对本进程不可见，不能靠 `java -version`）
        let found = tokio::task::spawn_blocking(move || find_compatible(8))
            .await
            .ok()
            .flatten();
        match found {
            Some(j) => {
                state.log(format!(
                    "验证通过：检测到 JDK {}（{}）已安装并配置环境变量",
                    j.version_label(),
                    j.home
                ));
                finish(state, env_cache, true, String::new()).await;
            }
            None => {
                finish(
                    state,
                    env_cache,
                    false,
                    "安装流程已执行但未检测到达标 JDK，请查看安装日志或手动安装".into(),
                )
                .await;
            }
        }
    } else {
        // mysql/redis/vernemq/dfy-spatial：安装器返回成功即视为安装完成；服务注册/端口监听
        // 状态由「重新检查」重新实测（本进程看不到安装器写的新 PATH）
        state.log("安装流程已执行完成，请点击「重新检查」验证环境状态");
        finish(state, env_cache, true, String::new()).await;
    }
}

// ===== ZIP 免安装版多步流水线（mysql/redis） =====

/// 目标软件的 Windows 服务名与默认端口（zip 免安装版管线）。
/// 端口取服务注册表内置默认（registry::builtin 与之一致）。
pub fn service_spec(target: &str) -> Option<(&'static str, u16)> {
    match target {
        "mysql" => Some(("MySQL80", 3306)),
        "redis" => Some(("Redis", 6379)),
        "nginx" => Some(("nginx", 80)),
        _ => None,
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn mysql_ini_path(home: &str) -> String {
    format!("{home}\\my.ini")
}

/// my.ini 内容：路径统一用正斜杠（MySQL 兼容），datadir 指向 home/data。
/// log-error 固定为 data/mysql.err：文件名不再跟随主机名——监控中心日志
/// 入口稳定可枚举（2026-12-14 平台托管定案：平台进程管理器直接 spawn，
/// mysqld 不再以 Windows 服务运行，正式错误日志必须落在我们声明的路径）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_mysql_ini(home: &str) -> String {
    let h = home.replace('\\', "/");
    format!(
        "[mysqld]\nbasedir={h}\ndatadir={h}/data\nport=3306\nlog-error={h}/data/mysql.err\ncharacter-set-server=utf8mb4\ncollation-server=utf8mb4_unicode_ci\ndefault-storage-engine=INNODB\n"
    )
}

/// Redis 配置路径：zip 自带 redis.windows.conf 则用之，否则用平台最小配置。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn redis_conf_path(home: &str) -> String {
    let bundled = format!("{home}\\redis.windows.conf");
    if std::path::Path::new(&bundled).is_file() {
        bundled
    } else {
        format!("{home}\\redis-dfy.conf")
    }
}

/// Redis 最小配置（zip 不带 redis.windows.conf 时的兜底）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_redis_conf() -> String {
    "port 6379\nbind 0.0.0.0\n".to_string()
}

/// 把 locate_home 找到的程序目录内容整体搬平到 install_dir 根（同盘 rename，秒级完成），
/// 返回归一后的程序目录（= install_dir）。
///
/// 为什么必须搬平：nginx zip 顶层带 `nginx-x.y.z/` 版本目录、dfy-ui zip 顶层可能是
/// `dist/`，解压后关键文件落在 install_dir 的**子目录**里；而 registry requires、
/// 卸载探测（serviceInstalled）、nginx root 全部按 install_dir **根**解析。
/// 不搬平的后果：安装在子目录里验证通过、报「安装完成」，探测却查根目录查不到 →
/// 修复中心「待安装」永远不更新（装了等于白装）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn relocate_home_contents(install_dir: &str, home: &str) -> Result<(), String> {
    if std::path::Path::new(install_dir) == std::path::Path::new(home) {
        return Ok(());
    }
    let root = std::path::Path::new(install_dir);
    for item in std::fs::read_dir(home)
        .map_err(|e| format!("读取程序目录 {home} 失败：{e}"))?
        .flatten()
    {
        let target = root.join(item.file_name());
        // 覆盖语义 = 旧目标改名备份后新内容上位。绝不用 remove_dir_all 删除：
        // 2026-12-14 用户实证事故——旧目标可能是数据目录（mysql data），删除即
        // 丢库；被占用时 rename 失败也应干净中止而非销毁。备份残留 .bak-* 由
        // 用户自行处置，数据安全永远优先于目录整洁。
        if target.exists() {
            let bak = root.join(format!(
                ".bak-{}-{}",
                item.file_name().to_string_lossy(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            ));
            std::fs::rename(&target, &bak).map_err(|e| format!(
                "覆盖 {} 前备份旧目标失败（可能被运行中的程序占用）：{e}——已中止搬移，未删除任何内容",
                target.display()
            ))?;
            crate::debug_log::entry(
                crate::debug_log::APP_SCOPE,
                "INFO",
                "install",
                "relocate_backup",
                &format!("覆盖搬移：旧目标备份为 {}", bak.display()),
            );
        }
        std::fs::rename(item.path(), &target)
            .map_err(|e| format!("移动 {} 失败：{e}", item.path().display()))?;
    }
    std::fs::remove_dir_all(home).ok();
    Ok(())
}

/// 默认 nginx.conf：反代 /admin-api → 后端 48085，root 指向 dfy-ui 构建产物。
/// dfy-ui 路径从 registry 动态读取（避免硬编码，用户改过 installDir 也能跟上）。
/// root = dfy-ui install_dir 根（安装管线已把 dist 内容搬平到根，index.html 在根上）。
/// listen_port 由安装期预检给出（80 被 Windows 保留区间占用时自动换端口）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_nginx_conf(nginx_home: &str, listen_port: u16) -> String {
    let nginx_home = nginx_home.replace('\\', "/");
    let dfy_ui_dist = crate::ops::registry::services()
        .into_iter()
        .find(|s| s.id == "dfy-ui")
        .map(|s| s.install_dir.replace('\\', "/"))
        .unwrap_or_else(|| "C:/services/dfy-ui-admin-vue3-master".into());
    format!(
        r#"worker_processes  1;

# main 上下文：pid / error_log 只能放这里（放 server 块 nginx 会
# 报 [emerg] "pid" directive is not allowed here 直接拒绝启动）
error_log  {nginx_home}/logs/error.log;
pid        {nginx_home}/logs/nginx.pid;

events {{
    worker_connections  1024;
}}

http {{
    include       mime.types;
    default_type  application/octet-stream;

    sendfile        on;
    keepalive_timeout  65;

    access_log {nginx_home}/logs/access.log;

    gzip on;
    gzip_types text/plain text/css application/json application/javascript text/xml application/xml text/javascript image/svg+xml;

    server {{
        listen       {listen_port};
        server_name  localhost;

        root  {dfy_ui_dist};
        index index.html index.htm;

        # SPA 路由兜底
        location / {{
            try_files $uri $uri/ /index.html;
        }}

        # 后端 API 反代（ruoyi-vue-pro 标准前缀 /admin-api）
        location /admin-api/ {{
            proxy_pass http://127.0.0.1:48085/admin-api/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
            proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
            proxy_set_header X-Forwarded-Proto $scheme;
            proxy_read_timeout 120s;
        }}
    }}
}}
"#
    )
}

// ===== Gateway Console 静态托管：Nginx 4200 通道 =====
// 平台约定：nginx.conf 末尾（http 块内）追加一个 listen 4200 的独立 server 块，
// 直出 gateway-console/dist，并把 /api、/admin-api、/ws 反代到 edge-conductor
// (8084/8085) 与 dfy-backend (48085)（与源码工程的 proxy.conf.json 同口径）。
// 2026-11-10 定案：彻底取代 ng serve 方案——解压 + 接管即装完，无 Node/npm。
// marker 常量归一在 nginx_config（parse/apply 跳过该块时同源引用，防两边漂移）。
use crate::ops::nginx_config::{GW_CONSOLE_BLOCK_END, GW_CONSOLE_BLOCK_START};

/// 摘除 marker 包裹的整块（含 marker 行，块后补进的换行一并吃掉）；不存在则原样返回。
fn strip_marked_block(text: &str, start: &str, end: &str) -> String {
    let (Some(s), Some(e)) = (text.find(start), text.find(end)) else {
        return text.to_string();
    };
    if e < s {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..s]);
    let mut tail = &text[e + end.len()..];
    if let Some(rest) = tail.strip_prefix('\n') {
        tail = rest;
    }
    out.push_str(tail);
    out
}

/// gateway-console 托管 server 块（{{ROOT}} 占位 = 安装根；块内 root = 根/dist）。
/// 用占位替换而非 format!：nginx 配置里全是花括号，format! 会跟 Rust 语法打架。
fn gateway_console_server_block(home: &str) -> String {
    let root = home.replace('\\', "/");
    let tpl = r#"
# >>> dfy-ops gateway-console (auto) >>> 静态托管，勿手动编辑
server {
    listen 4200;
    server_name localhost;

    root "{{ROOT}}/dist";
    index index.html;

    # SPA 路由兜底
    location / {
        try_files $uri $uri/ /index.html;
    }

    # 控制台 API → edge-conductor
    location /api/ {
        proxy_pass http://127.0.0.1:8084;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }

    # 管理端 API → dfy-backend
    location /admin-api/ {
        proxy_pass http://127.0.0.1:48085;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    }

    # WebSocket → edge-conductor 8085
    location /ws {
        proxy_pass http://127.0.0.1:8085;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_read_timeout 3600s;
    }
}
# <<< dfy-ops gateway-console (auto) <<<
"#;
    tpl.replace("{{ROOT}}", &root)
}

/// 写入 conf 之后的校验与热加载（两处写入方共用）：
/// `nginx -t` 校验指定配置文件；nginx.exe 不存在时跳过（Ok——机器还没装
/// nginx，conf 待其安装/启动后生效）。Err = 校验失败详情（stderr 原文）。
pub fn nginx_test(nginx_dir: &str, conf_path: &str) -> Result<(), String> {
    let exe = format!("{nginx_dir}/nginx.exe");
    if !std::path::Path::new(&exe).is_file() {
        crate::debug_log::entry(
            crate::debug_log::APP_SCOPE,
            "WARN",
            "install",
            "nginx_conf_write",
            &format!(
                "nginx.exe 不存在（{exe}）：conf 已写入，待 Nginx 安装/启动后生效，跳过 -t 校验"
            ),
        );
        return Ok(());
    }
    let prefix = format!("{nginx_dir}/");
    let test = crate::win_cmd::std_cmd(&exe)
        .args(["-t", "-p", &prefix, "-c", conf_path])
        .current_dir(nginx_dir)
        .output();
    match &test {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => {
            let mut d = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if d.is_empty() {
                d = String::from_utf8_lossy(&o.stdout).trim().to_string();
            }
            Err(d)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// nginx.exe 在则 `nginx -t`——不过就还原 original 并 Err；
/// master 在跑则 `-s reload`——失败只落日志不阻断（重启后生效）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn validate_and_reload(
    nginx_dir: &str,
    conf_path: &str,
    original: &str,
    conf: &std::path::Path,
) -> Result<(), String> {
    if let Err(detail) = nginx_test(nginx_dir, conf_path) {
        let _ = std::fs::write(conf, original);
        return Err(format!("nginx -t 校验失败，已回滚原配置：{detail}"));
    }
    let exe = format!("{nginx_dir}/nginx.exe");
    let prefix = format!("{nginx_dir}/");
    if crate::api::handlers_repair::image_running("nginx.exe") {
        let reload = crate::win_cmd::std_cmd(&exe)
            .args(["-s", "reload", "-p", &prefix, "-c", conf_path])
            .current_dir(nginx_dir)
            .output();
        let re_ok = matches!(&reload, Ok(o) if o.status.success());
        crate::debug_log::entry(
            crate::debug_log::APP_SCOPE,
            if re_ok { "INFO" } else { "WARN" },
            "install",
            "nginx_conf_reload",
            &format!(
                "Nginx 热加载（{conf_path}）：{}",
                if re_ok {
                    "成功".to_string()
                } else {
                    format!(
                        "未成功——重启 Nginx 后生效：{}",
                        reload
                            .as_ref()
                            .map(|o| String::from_utf8_lossy(&o.stderr).trim().to_string())
                            .unwrap_or_else(|e| e.to_string())
                    )
                }
            ),
        );
    }
    Ok(())
}

/// 写入/刷新 gateway-console 的 Nginx 4200 托管块（幂等：内容一致不落盘不热加载）。
/// conf 不存在 = Nginx 未装 → Err 并给出可执行指引——没有托管通道装完也打不开，
/// 宁可安装失败并把原因写清楚（错误会原样进 debug.log 的 dispatch_rejected / 任务失败）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn integrate_nginx_gateway_console(nginx_dir: &str, home: &str) -> Result<String, String> {
    let nginx_dir = nginx_dir.replace('\\', "/");
    let conf_path = format!("{nginx_dir}/conf/nginx.conf");
    let conf = std::path::Path::new(&conf_path);
    if !conf.is_file() {
        return Err(format!(
            "未找到 Nginx 配置（{conf_path}）：Gateway Console 由 Nginx 托管，请先在修复中心安装 Nginx"
        ));
    }
    let original =
        std::fs::read_to_string(conf).map_err(|e| format!("读取 nginx.conf 失败：{e}"))?;
    let stripped = strip_marked_block(&original, GW_CONSOLE_BLOCK_START, GW_CONSOLE_BLOCK_END);
    let idx = stripped
        .rfind('}')
        .ok_or_else(|| "nginx.conf 结构异常：找不到 http 块的闭合括号".to_string())?;
    let mut updated = String::with_capacity(stripped.len() + 1200);
    updated.push_str(&stripped[..idx]);
    // 块自带行尾换行，不再补 \n——摘除时按 marker 精确还原，留一个多余换行
    // 都会让「写入 → 摘除」往返后 nginx.conf 跟原文件对不上
    updated.push_str(gateway_console_server_block(home).trim_start_matches('\n'));
    updated.push_str(&stripped[idx..]);
    if updated == original {
        return Ok("Nginx 托管配置已就绪（listen 4200，无需变更）".to_string());
    }
    let backup = format!("{conf_path}.bak");
    let _ = std::fs::copy(conf, &backup);
    if let Err(e) = std::fs::write(conf, &updated) {
        return Err(format!("写入 nginx.conf 失败：{e}（原配置未变动）"));
    }
    validate_and_reload(&nginx_dir, &conf_path, &original, conf)?;
    Ok(format!(
        "已接入 Nginx 托管：http://127.0.0.1:4200/ → {home}/dist（/api→8084、/admin-api→48085、/ws→8085 反代）"
    ))
}

/// 卸载时摘除 gateway-console 托管块（其余站点不受影响）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn remove_nginx_gateway_console(nginx_dir: &str) -> Result<String, String> {
    let nginx_dir = nginx_dir.replace('\\', "/");
    let conf_path = format!("{nginx_dir}/conf/nginx.conf");
    let conf = std::path::Path::new(&conf_path);
    if !conf.is_file() {
        return Ok("Nginx 配置不存在，无需移除托管配置".to_string());
    }
    let original =
        std::fs::read_to_string(conf).map_err(|e| format!("读取 nginx.conf 失败：{e}"))?;
    let updated = strip_marked_block(&original, GW_CONSOLE_BLOCK_START, GW_CONSOLE_BLOCK_END);
    if updated == original {
        return Ok("无 Gateway Console 托管配置（无需移除）".to_string());
    }
    let backup = format!("{conf_path}.bak");
    let _ = std::fs::copy(conf, &backup);
    if let Err(e) = std::fs::write(conf, &updated) {
        return Err(format!("写入 nginx.conf 失败：{e}（原配置未变动）"));
    }
    validate_and_reload(&nginx_dir, &conf_path, &original, conf)?;
    Ok("已从 Nginx 摘除 4200 托管配置并热加载（Nginx 继续运行，不影响其他站点）".to_string())
}

/// 配置面板保存后的 gateway 托管块规范化（纯文本级，幂等）：
/// v0.3.23 之前的 apply 会把 marker 块内的 listen/proxy_pass/root 一并替换成
/// 主站值（两个 server 同端口 → nginx duplicate listen 拒载，改端口后前端全挂）。
/// marker 存在 → 按规范模板重贴（块本就标注「勿手动编辑」，规范值即真值）；
/// marker 不存在 → 原样返回（gateway 未接入的机器不主动加块）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn normalize_gateway_console_block(text: &str) -> String {
    if !text.contains(GW_CONSOLE_BLOCK_START) {
        return text.to_string();
    }
    let gw_home: String = crate::ops::registry::services()
        .into_iter()
        .find(|s| s.id == "gateway-console")
        .map(|s| s.install_dir)
        .unwrap_or_else(|| "C:/services/gateway-console".into());
    let stripped = strip_marked_block(text, GW_CONSOLE_BLOCK_START, GW_CONSOLE_BLOCK_END);
    let Some(idx) = stripped.rfind('}') else {
        return text.to_string(); // 结构异常不动，交给 nginx -t 如实报错
    };
    let mut out = String::with_capacity(stripped.len() + 1200);
    out.push_str(&stripped[..idx]);
    out.push_str(gateway_console_server_block(&gw_home).trim_start_matches('\n'));
    out.push_str(&stripped[idx..]);
    out
}

/// 通用修复任务：ZIP 免安装版离线安装（mysql/redis/java）——
/// mysql/redis = 解压 → 配置 → 注册服务（一次 UAC，
/// MySQL 官方 msi 多为 Installer 束静默装不上 Server，zip 才能完全离线装好）；
/// java = 解压 → 写用户级 JAVA_HOME → 版本验证（无服务、无 UAC）。
/// 流水线：解压定位 → 配置 → （服务注册）→ 验证。
/// install_dir 取服务注册表该服务的 installDir（如 C:/services/mysql），java 固定 JDK_MANAGED_HOME。
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn start_zip_install(
    target: &'static str,
    zip_path: String,
    install_dir: String,
    config_dir: String,
    env_cache: EnvCache,
    state: Arc<RepairState>,
    procs: Arc<crate::ops::process::ProcManager>,
    registry: Vec<crate::ops::registry::ServiceDef>,
) -> Result<(), String> {
    if service_spec(target).is_none()
        && target != "java"
        && target != "dfy-ui"
        && target != "edge-conductor"
        && target != "gateway-console"
    {
        return Err(format!(
            "{} 没有免安装版（zip）安装管线，请使用 MSI 安装包或 AI 方案",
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
        job.op = "install".into();
        job.stage = "extract".into();
        job.ok = None;
        job.error = None;
        job.logs.clear();
    }
    tokio::spawn(async move {
        run_zip_install(
            state,
            target,
            zip_path,
            install_dir,
            config_dir,
            env_cache,
            procs,
            registry,
        )
        .await;
    });
    Ok(())
}

/// 非 Windows：dev 机不提供免安装版管线（交付平台是 Windows）。
#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn start_zip_install(
    target: &'static str,
    _zip_path: String,
    _install_dir: String,
    _config_dir: String,
    _env_cache: EnvCache,
    _state: Arc<RepairState>,
    _procs: Arc<crate::ops::process::ProcManager>,
    _registry: Vec<crate::ops::registry::ServiceDef>,
) -> Result<(), String> {
    Err(format!(
        "免安装版（zip）安装仅支持 Windows 目标机，{} 请手动安装",
        crate::ops::resource::target_label(target)
    ))
}

// ===== edge-conductor 专用：greptimedb 整合 + 裸 exe/约定目录兜底管线 =====

/// 递归复制目录（跨盘安全：逐文件复制而非 rename），返回复制文件数。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) -> Result<u64, String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("创建目录 {} 失败：{e}", dst.display()))?;
    let mut n = 0u64;
    for e in std::fs::read_dir(src)
        .map_err(|e| format!("读取 {} 失败：{e}", src.display()))?
        .flatten()
    {
        let p = e.path();
        let t = dst.join(e.file_name());
        if p.is_dir() {
            n += copy_dir_recursive(&p, &t)?;
        } else {
            std::fs::copy(&p, &t).map_err(|e| format!("复制 {} 失败：{e}", p.display()))?;
            n += 1;
        }
    }
    Ok(n)
}

/// 平台内置默认配置模板（随二进制分发——CI 解压产物只有 exe 的场景，
/// 安装时自动生成，之后在配置中心可改）。内容与 edge-conductor 仓库的
/// config.example.toml / greptimedb/greptimedb.toml 保持同步，仓库模板
/// 更新时需同步拷贝。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const EDGE_CONFIG_TEMPLATE: &str = include_str!("../../../templates/edge-conductor-config.toml");
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const EDGE_GREPTIMEDB_TEMPLATE: &str = include_str!("../../../templates/edge-greptimedb.toml");

/// edge-conductor 部署即最新配置：config.toml 始终对齐平台最新模板。
/// 旧逻辑「文件已存在就保留」会让新版部署带着旧配置跑——2026-11-11 生产问题：
/// 模板已把 VerneMQ broker 改为 192.168.56.101，但重装后旧 config.toml 幸存
/// （zip 只有 exe 不带 config.toml → 命中「已就位」跳过写入），初始化仍连
/// 127.0.0.1:18830 被拒。现改为：缺失→生成；内容过期→备份旧配置
/// （config.toml.bak-<epoch>）并重置为最新模板；已是最新→不动（幂等）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn ensure_fresh_edge_config(cfg: &std::path::Path) -> Result<String, String> {
    if cfg.is_file() {
        let old = std::fs::read_to_string(cfg)
            .map_err(|e| format!("读取现有 config.toml 失败（{}）：{e}", cfg.display()))?;
        if old == EDGE_CONFIG_TEMPLATE {
            return Ok("config.toml 已是平台最新配置".into());
        }
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let bak = std::path::PathBuf::from(format!("{}.bak-{epoch}", cfg.display()));
        std::fs::write(&bak, &old).map_err(|e| format!("备份旧 config.toml 失败：{e}"))?;
        std::fs::write(cfg, EDGE_CONFIG_TEMPLATE)
            .map_err(|e| format!("重置 config.toml 失败（{}）：{e}", cfg.display()))?;
        let bak_name = bak
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(format!(
            "已按平台最新模板重置 config.toml（旧配置备份为 {bak_name}，回滚请手动改名覆盖）——部署即最新版，配置中心可改"
        ));
    }
    std::fs::write(cfg, EDGE_CONFIG_TEMPLATE)
        .map(|_| {
            "已生成平台最新默认 config.toml（VerneMQ=192.168.56.101:18830、端口 8084/8085，配置中心可改）"
                .to_string()
        })
        .map_err(|e| format!("生成默认 config.toml 失败（{}）：{e}", cfg.display()))
}

/// 在资源目录定位 greptimedb 目录：约定顶层 greptimedb/ 或 greptime/
/// （内含 greptime.exe 即视为就绪），一级子目录兜底（资源目录分层布局）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn find_greptimedb_dir(root: &std::path::Path) -> Option<std::path::PathBuf> {
    const DIRS: [&str; 2] = ["greptimedb", "greptime"];
    for name in DIRS {
        let d = root.join(name);
        if d.is_dir() && d.join("greptime.exe").is_file() {
            return Some(d);
        }
    }
    for e1 in std::fs::read_dir(root).ok()?.flatten() {
        let p1 = e1.path();
        if !p1.is_dir() {
            continue;
        }
        for name in DIRS {
            let d = p1.join(name);
            if d.is_dir() && d.join("greptime.exe").is_file() {
                return Some(d);
            }
        }
    }
    None
}

/// 把资源目录的 greptimedb 目录整合到 install_dir/greptimedb。
/// 程序 zip 自带（greptime.exe 已在）时跳过；资源目录没有时明确报错——
/// edge-conductor 没有时序库起不来，宁可装一半失败也不装个残缺的。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn integrate_greptimedb(
    resource_root: Option<&std::path::Path>,
    install_dir: &std::path::Path,
) -> Result<String, String> {
    let dst = install_dir.join("greptimedb");
    if dst.join("greptime.exe").is_file() {
        // 程序包自带时序库：exe 在就跳过整合，但 greptimedb.toml 缺失仍要补
        // 生成内置模板（没它 greptime 起不来，与 exe-only 程序包补 config.toml 同理）
        let toml_msg = if !dst.join("greptimedb.toml").is_file() {
            std::fs::write(dst.join("greptimedb.toml"), EDGE_GREPTIMEDB_TEMPLATE)
                .map_err(|e| format!("写入默认 greptimedb.toml 失败：{e}"))?;
            "；资源未带配置，已生成默认 greptimedb.toml"
        } else {
            ""
        };
        return Ok(format!("greptimedb 已随程序包就位，无需整合{toml_msg}"));
    }
    let Some(root) = resource_root else {
        return Err("无法定位资源目录（安装包路径无父目录），greptimedb 整合失败".into());
    };
    let Some(src) = find_greptimedb_dir(root) else {
        return Err(
            "资源目录中没有 greptimedb 目录（需含 greptime.exe + greptimedb.toml）。请把 Windows 版 greptimedb 文件夹放入资源目录后重试".to_string(),
        );
    };
    let n = copy_dir_recursive(&src, &dst)?;
    // 资源里只有 exe 没带 toml：生成平台内置默认模板（greptimedb.toml
    // 含端口拓扑 HTTP 4000/gRPC 4001/MySQL 4002/Postgres 4003——改错端口
    // edge-conductor 连不上时序库，所以模板默认值与 edge-conductor 一致）
    let toml_msg = if !dst.join("greptimedb.toml").is_file() {
        std::fs::write(dst.join("greptimedb.toml"), EDGE_GREPTIMEDB_TEMPLATE)
            .map_err(|e| format!("写入默认 greptimedb.toml 失败：{e}"))?;
        "，资源未带配置，已生成默认 greptimedb.toml"
    } else {
        ""
    };
    Ok(format!(
        "已整合 GreptimeDB 时序库：{} → {}（{n} 个文件）{toml_msg}",
        src.display(),
        dst.display()
    ))
}

/// dfy-ui 地图数据部署：按约定文件名 geo*.zip 在资源目录查找并解压到安装根。
/// 约定：geo-data.zip 放资源目录 dfy-ui/ 下（或其子目录），zip 顶层即 geo/ 目录
/// （解压后 {install_dir}/geo/ 与 index.html 同级，前端地图功能直接可用）。
/// 查找范围：安装包所在目录（dfy-ui/）优先，其父目录（资源根）两层内兜底；
/// 文件名以 geo 开头且不含 dfy-ui（dfy-ui*.zip 是前端安装包，绝不误拿）。
/// 返回 Some(日志) = 已部署；None = 资源目录没有地图包（前端本体照常安装）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn deploy_geo_data(
    ui_zip_dir: Option<&std::path::Path>,
    install_dir: &std::path::Path,
) -> Result<Option<String>, String> {
    fn collect_geo_zips(dir: &std::path::Path, depth: u8, out: &mut Vec<std::path::PathBuf>) {
        if depth > 1 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                collect_geo_zips(&p, depth + 1, out);
            } else if p
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
            {
                if let Some(n) = p.file_name().and_then(|s| s.to_str()) {
                    let lower = n.to_ascii_lowercase();
                    if lower.starts_with("geo") && !lower.contains("dfy-ui") {
                        out.push(p);
                    }
                }
            }
        }
    }

    // 查找基准：dfy-ui/ 目录优先，资源根（其父目录）兜底
    let mut geo_zip: Option<std::path::PathBuf> = None;
    if let Some(d) = ui_zip_dir {
        let mut found = Vec::new();
        collect_geo_zips(d, 0, &mut found);
        if let Some(z) = found.first() {
            geo_zip = Some(z.clone());
        } else if let Some(root) = d.parent() {
            let mut found_root = Vec::new();
            collect_geo_zips(root, 0, &mut found_root);
            geo_zip = found_root.first().cloned();
        }
    }
    let Some(z) = geo_zip else {
        return Ok(None);
    };
    let name = z
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    // 已部署过（重装/重试）：旧 geo 目录先清掉，保证版本干净替换
    let dst_geo = install_dir.join("geo");
    if dst_geo.is_dir() {
        std::fs::remove_dir_all(&dst_geo)
            .map_err(|e| format!("清理旧地图目录 {} 失败：{e}", dst_geo.display()))?;
    }
    let files = extract_zip(&z.to_string_lossy(), &install_dir.to_string_lossy())?;
    Ok(Some(format!(
        "已部署地图数据 {name}：{} 个文件 → {}（前端地图功能可用）",
        files.len(),
        dst_geo.display()
    )))
}

/// edge-conductor 程序源：zip 之外的兜底形态。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
enum EdgeSource {
    /// 约定目录 edge-conductor/（整个目录内容 = 安装内容）
    Dir(std::path::PathBuf),
    /// 裸 exe（CI 产物散件），复制为 install_dir/edgecd-daemon.exe
    Exe(std::path::PathBuf),
}

/// 定位 edge-conductor 程序源：约定目录优先，其次顶层/一级子目录里的裸 exe。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn find_edge_source(resource_dir: &std::path::Path) -> Option<EdgeSource> {
    let d = resource_dir.join("edge-conductor");
    if d.is_dir() && d.join("edgecd-daemon.exe").is_file() {
        return Some(EdgeSource::Dir(d));
    }
    let mut roots = vec![resource_dir.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(resource_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                roots.push(p);
            }
        }
    }
    for r in roots {
        if let Ok(rd) = std::fs::read_dir(&r) {
            for e in rd.flatten() {
                let p = e.path();
                if let Some(name) = p.file_name().map(|n| n.to_string_lossy().to_lowercase()) {
                    if p.is_file()
                        && name.ends_with(".exe")
                        && (name.contains("edgecd") || name.contains("edge-conductor"))
                    {
                        return Some(EdgeSource::Exe(p));
                    }
                }
            }
        }
    }
    None
}

/// 裸 exe/约定目录兜底管线：zip 之外的 edge-conductor 安装路径。
/// 流程：发现源 → 复制到 install_dir 根 → 整合 greptimedb → 校验。
#[cfg(target_os = "windows")]
pub fn start_edge_dir_install(
    resource_dir: String,
    install_dir: String,
    env_cache: EnvCache,
    state: Arc<RepairState>,
) -> Result<(), String> {
    {
        let mut job = state.job.lock().unwrap();
        if job.running {
            return Err("已有修复任务在执行，请等待其完成".into());
        }
        job.running = true;
        job.target = Some("edge-conductor".into());
        job.op = "install".into();
        job.stage = "copy".into();
        job.ok = None;
        job.error = None;
        job.logs.clear();
    }
    tokio::spawn(async move {
        run_edge_dir_install(state, resource_dir, install_dir, env_cache).await;
    });
    Ok(())
}

/// 非 Windows：dev 机不提供（交付平台是 Windows）。
#[cfg(not(target_os = "windows"))]
pub fn start_edge_dir_install(
    _resource_dir: String,
    _install_dir: String,
    _env_cache: EnvCache,
    _state: Arc<RepairState>,
) -> Result<(), String> {
    Err("边缘计算安装仅支持 Windows 目标机，请手动部署".into())
}

#[cfg(target_os = "windows")]
async fn run_edge_dir_install(
    state: Arc<RepairState>,
    resource_dir: String,
    install_dir: String,
    env_cache: EnvCache,
) {
    let label = crate::ops::resource::target_label("edge-conductor");
    state.log(format!(
        "开始安装 {label}（程序目录/exe）：{resource_dir} → {install_dir}"
    ));
    let Some(src) = find_edge_source(std::path::Path::new(&resource_dir)) else {
        finish(
            state,
            env_cache,
            false,
            format!(
                "资源目录 {resource_dir} 中没有 {label} 的程序（需 zip 包、edge-conductor/ 目录或 edgecd*.exe）"
            ),
        )
        .await;
        return;
    };
    // edge-conductor：部署即全新安装（2026-11-11 定案）——复制前清空旧安装目录
    //（旧程序、旧数据、旧配置一并清除），杜绝旧 config.toml 幸存带旧地址跑
    // 护源防护：源就在安装目录内（资源目录与安装目录配成同一处的极端配置）时
    // 跳过清空——否则安装源连同旧数据一起被销毁，复制必然失败且用户资源丢失
    let src_inside_install = match &src {
        EdgeSource::Dir(d) => {
            let d = d.canonicalize().ok();
            let t = std::path::Path::new(&install_dir).canonicalize().ok();
            matches!((d, t), (Some(d), Some(t)) if d == t || d.starts_with(&t))
        }
        EdgeSource::Exe(p) => p
            .canonicalize()
            .ok()
            .zip(std::path::Path::new(&install_dir).canonicalize().ok())
            .map(|(p, t)| p.starts_with(&t))
            .unwrap_or(false),
    };
    let old_dir = std::path::Path::new(&install_dir);
    if src_inside_install {
        state.log("安装源位于安装目录内，跳过清空（防止销毁安装源），按覆盖更新处理");
    } else if old_dir.is_dir() && std::fs::read_dir(old_dir).map(|d| d.count()).unwrap_or(0) > 0 {
        state.log(format!(
            "检测到旧版 {label} 安装目录，先清空（部署即全新安装：旧程序/旧数据/旧配置一并清除）"
        ));
        let clear_dir = install_dir.clone();
        let cleared = tokio::task::spawn_blocking(move || {
            std::fs::remove_dir_all(&clear_dir).map_err(|e| format!("清除旧安装目录失败：{e}"))
        })
        .await;
        match cleared {
            Ok(Ok(())) => state.log("旧安装目录已清空（将按平台最新模板全新安装）"),
            Ok(Err(e)) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("{e}——请先在「服务总览」停止边缘计算，关闭占用后重试"),
                )
                .await;
                return;
            }
            Err(e) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("清除旧安装目录任务异常：{e}"),
                )
                .await;
                return;
            }
        }
    }
    // ===== 复制程序 =====
    state.patch(|j| j.stage = "copy".into());
    // install_dir 后续 greptimedb 整合还要用（L782）——闭包 move 前先克隆
    let install_dir_for_copy = install_dir.clone();
    let copied = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let idp = std::path::Path::new(&install_dir_for_copy);
        std::fs::create_dir_all(idp).map_err(|e| format!("创建安装目录失败：{e}"))?;
        match src {
            EdgeSource::Dir(d) => {
                let mut n = 0u64;
                for e in std::fs::read_dir(&d)
                    .map_err(|e| format!("读取 {} 失败：{e}", d.display()))?
                    .flatten()
                {
                    let p = e.path();
                    let t = idp.join(e.file_name());
                    if p.is_dir() {
                        n += copy_dir_recursive(&p, &t)?;
                    } else {
                        std::fs::copy(&p, &t)
                            .map_err(|e| format!("复制 {} 失败：{e}", p.display()))?;
                        n += 1;
                    }
                }
                Ok(format!("已复制程序目录内容到安装根（{n} 个文件）"))
            }
            EdgeSource::Exe(p) => {
                std::fs::copy(&p, idp.join("edgecd-daemon.exe"))
                    .map_err(|e| format!("复制 {} 失败：{e}", p.display()))?;
                Ok(format!("已复制 {} → edgecd-daemon.exe", p.display()))
            }
        }
    })
    .await;
    match copied {
        Ok(Ok(msg)) => state.log(msg),
        Ok(Err(e)) => {
            finish(state, env_cache, false, e).await;
            return;
        }
        Err(e) => {
            finish(state, env_cache, false, format!("复制任务异常：{e}")).await;
            return;
        }
    }
    // ===== 整合 greptimedb =====
    state.patch(|j| j.stage = "greptimedb".into());
    // 专用克隆喂闭包（Windows-only 分支 mac 编译不到，E0382 只有 CI 能拦）
    let rdir_for_gt = resource_dir.clone();
    let idd_for_gt = install_dir.clone();
    let gt = tokio::task::spawn_blocking(move || {
        integrate_greptimedb(
            Some(std::path::Path::new(&rdir_for_gt)),
            std::path::Path::new(&idd_for_gt),
        )
    })
    .await;
    match gt {
        Ok(Ok(msg)) => state.log(msg),
        Ok(Err(e)) => {
            finish(state, env_cache, false, e).await;
            return;
        }
        Err(e) => {
            finish(
                state,
                env_cache,
                false,
                format!("GreptimeDB 整合任务异常：{e}"),
            )
            .await;
            return;
        }
    }
    // ===== 验证 =====
    state.patch(|j| j.stage = "verify".into());
    let exe = std::path::Path::new(&install_dir).join("edgecd-daemon.exe");
    if exe.is_file() {
        state.log("验证通过：edgecd-daemon.exe 就绪");
        // 部署即最新配置：缺失生成、过期重置（旧配置备份 .bak-<epoch>）——
        // 约定目录拷贝进来的 config.toml 可能是旧模板（如 VerneMQ 旧地址）
        let cfg_path = std::path::Path::new(&install_dir).join("config.toml");
        match ensure_fresh_edge_config(&cfg_path) {
            Ok(msg) => state.log(format!("{msg}——可在服务总览启动边缘计算")),
            Err(e) => {
                finish(state, env_cache, false, e).await;
                return;
            }
        }
        debug_log::entry(
            debug_log::APP_SCOPE,
            "INFO",
            "install_verify",
            "edge-conductor",
            &format!("基准 {install_dir}\\edgecd-daemon.exe（目录/exe 管线）"),
        );
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            format!("验证失败：未找到 {}", exe.display()),
        )
        .await;
    }
}

/// jar 快速拷贝管线：自研后端 dfy-boot-base 的 fat jar 直接拷贝到 install_dir 根，
/// 重命名为 dfy-server.jar（统一命名，registry run_cmd = `{java} -jar dfy-server.jar`）。
/// 无解压、无拍平、无 Windows 服务注册——jar 本身就是自包含部署形态。
/// `ext_cfg`：安装前配置确认弹窗回传的外部配置（Some 时拷完 jar 生成
/// config/application-local.yaml，Spring Boot 启动即用它覆盖 jar 内配置）。
/// 计算 SHA256（流式读取，jar 有几百 MB 不适合整体读进内存）
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn sha256_hex(path: &std::path::Path) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}

/// jar 包指纹：SHA256 前 16 位 + 大小 + 修改时间。安装日志里亮出来——
/// 交付机上「装的是不是新包」一眼可辨，不再靠猜（本次排查曾因
/// 新旧包混淆白白耗掉半天：日志里跑的还是旧包的报错）。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn jar_fingerprint(path: &std::path::Path) -> String {
    match (sha256_hex(path), std::fs::metadata(path)) {
        (Ok(sha), Ok(m)) => {
            let mtime = chrono::DateTime::<chrono::Local>::from(
                m.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            )
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
            format!(
                "SHA256={}（{:.1} MB，打包时间 {mtime}）",
                &sha[..16],
                m.len() as f64 / 1048576.0
            )
        }
        (Ok(sha), Err(e)) => format!("SHA256={}（{}：{e}）", &sha[..16], "无法读取元信息"),
        (Err(e), _) => format!("指纹计算失败：{e}"),
    }
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
pub fn start_jar_install(
    target: &'static str,
    jar_path: String,
    install_dir: String,
    env_cache: EnvCache,
    state: Arc<RepairState>,
    ext_cfg: Option<crate::ops::external_config::ExternalConfig>,
    procs: Arc<crate::ops::process::ProcManager>,
    registry: Vec<crate::ops::registry::ServiceDef>,
) -> Result<(), String> {
    if target != "dfy-backend" {
        return Err(format!(
            "{} 没有 jar 安装管线",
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
        job.op = "install".into();
        job.stage = "install".into();
        job.ok = None;
        job.error = None;
        job.logs.clear();
    }
    tokio::spawn(async move {
        run_jar_install(
            state,
            jar_path,
            install_dir,
            env_cache,
            ext_cfg,
            procs,
            registry,
        )
        .await;
    });
    Ok(())
}

/// 非 Windows：dev 机不提供 jar 管线（交付平台是 Windows）。
#[cfg(not(target_os = "windows"))]
#[allow(clippy::too_many_arguments)]
pub fn start_jar_install(
    target: &'static str,
    _jar_path: String,
    _install_dir: String,
    _env_cache: EnvCache,
    _state: Arc<RepairState>,
    _ext_cfg: Option<crate::ops::external_config::ExternalConfig>,
    _procs: Arc<crate::ops::process::ProcManager>,
    _registry: Vec<crate::ops::registry::ServiceDef>,
) -> Result<(), String> {
    Err(format!(
        "jar 安装仅支持 Windows 目标机，{} 请手动拷贝 jar",
        crate::ops::resource::target_label(target)
    ))
}

/// jar 管线主体：拷贝 → 写外部配置 → 验证 → 自动启动（与 nginx 同理念：安装即运行）。
#[cfg(target_os = "windows")]
async fn run_jar_install(
    state: Arc<RepairState>,
    jar_path: String,
    install_dir: String,
    env_cache: EnvCache,
    ext_cfg: Option<crate::ops::external_config::ExternalConfig>,
    procs: Arc<crate::ops::process::ProcManager>,
    registry: Vec<crate::ops::registry::ServiceDef>,
) {
    state.log(format!(
        "开始安装 DFY 后端：{} → {}\\dfy-server.jar",
        jar_path, install_dir
    ));
    // 源包指纹：日志里亮出 SHA256/大小/打包时间，交付机上是否新包一眼可辨；
    // sha 留给拷贝后校验对照
    let jp = jar_path.clone();
    let (src_sha, src_desc) = tokio::task::spawn_blocking(move || {
        let p = std::path::Path::new(&jp);
        (sha256_hex(p).ok(), jar_fingerprint(p))
    })
    .await
    .unwrap_or((None, "指纹计算任务异常".into()));
    state.log(format!("安装包指纹：{src_desc}"));

    state.patch(|j| j.stage = "install".into());
    let copy = {
        let jp = jar_path.clone();
        let id = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&id).map_err(|e| format!("创建目录失败：{e}"))?;
            let dest = std::path::Path::new(&id).join("dfy-server.jar");
            std::fs::copy(&jp, &dest).map_err(|e| format!("拷贝 jar 失败：{e}"))?;
            Ok(())
        })
        .await
    };
    match copy {
        Ok(Ok(())) => state.log("jar 已拷贝到目标目录"),
        Ok(Err(e)) => {
            finish(state, env_cache, false, e).await;
            return;
        }
        Err(e) => {
            finish(state, env_cache, false, format!("拷贝任务异常：{e}")).await;
            return;
        }
    }

    // ===== 外部配置：安装前配置确认弹窗回传的值 → config/application-local.yaml =====
    if let Some(cfg) = ext_cfg {
        state.patch(|j| j.stage = "config".into());
        let id = install_dir.clone();
        let w = tokio::task::spawn_blocking(move || {
            crate::ops::external_config::create(std::path::Path::new(&id), &cfg)
        })
        .await;
        match w {
            Ok(Ok(p)) => state.log(format!(
                "外部配置已写入：{}（Spring Boot 启动时覆盖 jar 内默认配置）",
                p.display()
            )),
            Ok(Err(e)) => {
                finish(state, env_cache, false, format!("写外部配置失败：{e}")).await;
                return;
            }
            Err(e) => {
                finish(state, env_cache, false, format!("配置写入任务异常：{e}")).await;
                return;
            }
        }
    } else {
        state.log("未提供外部配置：后端将使用 jar 内置默认配置（端口 48085 / dfy_base_db）");
    }

    // ===== 验证：jar 存在（大小一并落日志，拷贝完整性可对照） =====
    state.patch(|j| j.stage = "verify".into());
    let v = {
        let id = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            let p = std::path::Path::new(&id).join("dfy-server.jar");
            if p.is_file() {
                let len = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                let sha = sha256_hex(&p).ok();
                Ok((len, sha))
            } else {
                Err(format!("拷贝完成但未找到 dfy-server.jar：{}", p.display()))
            }
        })
        .await
    };
    match v {
        Ok(Ok((jar_len, dest_sha))) => {
            // 拷贝完整性对照：源/目的 SHA256 必须一致（几百 MB 拷贝曾出过
            // 静默截断的事故，单看字节数不够）
            if let (Some(src), Some(dest)) = (&src_sha, &dest_sha) {
                if src != dest {
                    finish(
                        state,
                        env_cache,
                        false,
                        format!(
                            "dfy-server.jar 拷贝校验失败：源 SHA256={} 与安装后 SHA256={} 不一致（磁盘/拷贝异常，请重试安装）",
                            &src[..16],
                            &dest[..16]
                        ),
                    )
                    .await;
                    return;
                }
                state.log(format!(
                    "验证通过：dfy-server.jar 已就位（{jar_len} 字节，SHA256 一致 {}）",
                    &dest[..16]
                ));
            } else {
                state.log(format!("验证通过：dfy-server.jar 已就位（{jar_len} 字节）"));
            }
            // ===== jar 内置配置体检：重复键会让 Spring 启动即退（DuplicateKeyException）=====
            // 交付方手改 jar 内 application-local.yaml 曾引入同层两个 password——在这里
            // 点名报出来，不等 90 秒就绪超时后再看满屏框架栈。
            {
                let id = install_dir.clone();
                let check = tokio::task::spawn_blocking(move || check_jar_yaml(&id)).await;
                match check {
                    Ok(Ok(dups)) if dups.is_empty() => {
                        state.log("jar 内置配置体检通过（无重复键）");
                    }
                    Ok(Ok(dups)) => {
                        finish(
                            state,
                            env_cache,
                            false,
                            format!(
                                "jar 内置配置存在重复键，Spring 启动必失败（请让交付方重新打包或更换安装包）：{}",
                                dups.join("；")
                            ),
                        )
                        .await;
                        return;
                    }
                    Ok(Err(e)) => state.log(format!("jar 内置配置体检跳过：{e}")),
                    Err(e) => state.log(format!("jar 内置配置体检任务异常：{e}")),
                }
            }
            // ===== 启动前预检：外部配置里的 MySQL/Redis/MQTT 先探连通性 =====
            // 依赖连不上时后端必然启动失败（用户只看到「未在超时内就绪」的猜谜）。
            // 预检不通过直接点名依赖与地址并跳过自动启动——安装本身仍算成功
            // （启动是启动、安装是安装，自动启动失败不影响安装结果）。
            state.patch(|j| j.stage = "preflight".into());
            // 先就地修复历史模板的 MySQL URL 缺陷（v0.2.44 前生成的配置缺
            // allowPublicKeyRetrieval，MySQL 8 非 SSL 连接必报 Public Key Retrieval
            // is not allowed → 启动即退）；幂等，新模板配置无改动
            let rep_dir = install_dir.clone();
            // 配置自修复是纯内部技术细节：不打扰用户，只落 debug.log
            match tokio::task::spawn_blocking(move || {
                crate::ops::env_repair::preflight::repair_legacy_mysql_urls(&rep_dir)
            })
            .await
            {
                Ok(Ok(list)) => {
                    if !list.is_empty() {
                        debug_log::entry(
                            debug_log::APP_SCOPE,
                            "INFO",
                            "install_autostart",
                            "dfy-backend",
                            &format!("启动前自动修复外部配置：{} 个 MySQL URL 补齐 allowPublicKeyRetrieval", list.len()),
                        );
                    }
                }
                Ok(Err(e)) => {
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "ERROR",
                        "install_autostart",
                        "dfy-backend",
                        &format!("外部配置自动修复失败：{e}"),
                    );
                }
                Err(e) => {
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "ERROR",
                        "install_autostart",
                        "dfy-backend",
                        &format!("外部配置修复任务异常：{e}"),
                    );
                }
            }
            let pre_dir = install_dir.clone();
            let pre = tokio::task::spawn_blocking(move || {
                crate::ops::env_repair::preflight::check_backend(&pre_dir)
            })
            .await
            .unwrap_or_default();
            if pre.is_empty() {
                state.log("未找到外部配置（config/application-local.yaml），跳过依赖预检");
            }
            for c in &pre {
                if c.ok {
                    state.log(format!("预检通过：{}（{}）", c.name, c.addr));
                } else {
                    state.log(format!("预检失败：{}（{}）——{}", c.name, c.addr, c.detail));
                }
            }
            if pre.iter().any(|c| !c.ok) {
                state.log("预检未通过：依赖连不上时后端必然启动失败，已跳过自动启动。请先启动对应依赖或修改外部配置（config/application-local.yaml），再到「已安装」页手动点「启动」".to_string());
                crate::ops_events::record(
                    "installer",
                    "dfy-backend",
                    "autostart",
                    false,
                    "启动前预检未通过，跳过自动启动",
                );
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    "WARN",
                    "install_autostart",
                    "preflight_failed",
                    &format!(
                        "dfy-backend 启动前预检未通过：{} 项依赖连不上",
                        pre.iter().filter(|c| !c.ok).count()
                    ),
                );
                finish(state, env_cache, true, String::new()).await;
                return;
            }
            // ===== 安装即运行：与 nginx 同理念。start_with_deps 自动带起
            // MySQL/Redis；Java 未就绪时如实提示（resolve {java} 失败会带原因），
            // 不再让用户拿着「到服务运维启动」的提示找不到按钮。
            state.log("正在自动启动 DFY 后端（会先带起 MySQL / Redis 依赖）…");
            let results =
                crate::ops::orchestrator::start_with_deps(&procs, &registry, "dfy-backend");
            for r in &results {
                if !r.ok {
                    state.log(format!(
                        "依赖启动失败：{} —— {}",
                        r.id,
                        r.error.clone().unwrap_or_default()
                    ));
                }
            }
            let backend_err = results
                .iter()
                .find(|r| r.id == "dfy-backend" && !r.ok)
                .and_then(|r| r.error.clone());
            if let Some(e) = backend_err {
                state.log(format!(
                    "DFY 后端自动启动失败：{e}——处理后到「已安装」页手动点「启动」"
                ));
                // 真实报错现场在外部配置指定的启动日志里（stdout 尾部常为空），
                // 把末尾原样带回任务日志，运维不用翻文件
                let tail_dir = install_dir.clone();
                let (log_path, tail) = tokio::task::spawn_blocking(move || {
                    crate::ops::env_repair::preflight::backend_log_tail(&tail_dir, 15)
                })
                .await
                .unwrap_or_default();
                if !tail.trim().is_empty() {
                    state.log(format!("启动日志（{log_path}）末尾："));
                    for l in tail.lines() {
                        state.log(l.to_string());
                    }
                }
                crate::ops_events::record(
                    "installer",
                    "dfy-backend",
                    "autostart",
                    false,
                    &format!("安装完成但自动启动失败：{e}"),
                );
            } else {
                // Spring Boot 启动 10~30s，这里只确认「命令已下发」；真正就绪看 48085。
                // 2s 后仍未监听：区分「还在启动」与「已经报错秒退」——把 spawn 日志
                // 尾部带回（nginx 自动启动同款口径），报错当场可见。
                tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
                let up = crate::api::handlers_repair::port_holder(48085).is_some();
                if up {
                    state.log("DFY 后端已自动启动（48085 已监听，可通过 Nginx 反代访问页面）");
                    crate::ops_events::record(
                        "installer",
                        "dfy-backend",
                        "autostart",
                        true,
                        "安装完成自动启动（48085 已监听）",
                    );
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "INFO",
                        "install_autostart",
                        "dfy-backend",
                        "自动启动成功（48085 已监听）",
                    );
                } else {
                    // Spring Boot 真实输出写在启动日志文件里（配置 logging.file.name
                    // 指定），stdout 尾部常为空——优先带回启动日志末尾（逐条时间线），
                    // 再兜底 spawn 日志
                    let tail_dir = install_dir.clone();
                    let (log_path, boot_tail) = tokio::task::spawn_blocking(move || {
                        crate::ops::env_repair::preflight::backend_log_tail(&tail_dir, 10)
                    })
                    .await
                    .unwrap_or_default();
                    if !boot_tail.trim().is_empty() {
                        state.log(format!("启动日志（{log_path}）末尾："));
                        for l in boot_tail.lines() {
                            state.log(l.to_string());
                        }
                    } else {
                        let spawn_tail = std::fs::read_to_string(format!(
                            "{}\\logs\\platform-spawn.log",
                            install_dir.trim_end_matches('\\')
                        ))
                        .map(|t| {
                            let ls: Vec<String> = t.lines().map(String::from).collect();
                            let start = ls.len().saturating_sub(5);
                            ls[start..].to_vec()
                        })
                        .unwrap_or_default();
                        if spawn_tail.is_empty() {
                            state.log("暂无启动日志输出（dfy-server.log 尚未生成）");
                        } else {
                            state.log("进程输出末尾：");
                            for l in spawn_tail {
                                state.log(l);
                            }
                        }
                    }
                    state.log(
                        "DFY 后端启动命令已下发，2 秒内未监听 48085（Spring Boot 正常需 10~30 秒；若一直未就绪说明启动报错，见上方日志）",
                    );
                    crate::ops_events::record(
                        "installer",
                        "dfy-backend",
                        "autostart",
                        true,
                        "自动启动已下发（2s 内 48085 未监听，Spring Boot 启动中或报错；启动日志末尾已贴任务日志）",
                    );
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "WARN",
                        "install_autostart",
                        "dfy-backend",
                        "启动已下发但 2s 内未监听 48085；启动日志末尾已贴任务日志",
                    );
                }
            }
            debug_log::entry(
                debug_log::APP_SCOPE,
                "INFO",
                "install_autostart",
                "dfy-backend",
                &format!(
                    "自动启动已执行（deps={}）",
                    results
                        .iter()
                        .map(|r| format!("{}:{}", r.id, if r.ok { "ok" } else { "失败" }))
                        .collect::<Vec<_>>()
                        .join(" ")
                ),
            );
            finish(state, env_cache, true, String::new()).await;
        }
        Ok(Err(e)) => finish(state, env_cache, false, e).await,
        Err(e) => finish(state, env_cache, false, format!("验证任务异常：{e}")).await,
    }
}

/// jar 体检（纯 Rust 读取，2026-12-09 与解压接管同批落地）：jar 即 zip，
/// 用 zip crate 直接读成员内容，不再调系统 tar 抽取落盘临时目录——
/// 读取失败（非标准 jar / 缺文件）只跳过不阻塞——体检是防线不是关卡。
// 调用方（jar 安装管线）仅 Windows 编译，macOS dev 侧放行 dead_code
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn check_jar_yaml(install_dir: &str) -> Result<Vec<String>, String> {
    let jar = std::path::Path::new(install_dir).join("dfy-server.jar");
    if !jar.is_file() {
        return Err(format!("jar 不存在：{}", jar.display()));
    }
    let file = std::fs::File::open(&jar).map_err(|e| format!("打开 jar 失败：{e}"))?;
    // 非标准 jar / 损坏 → 整个体检跳过（防线不是关卡），与旧 tar 失败同语义
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return Ok(Vec::new());
    };
    let mut problems = Vec::new();
    for member in [
        "BOOT-INF/classes/application-local.yaml",
        "BOOT-INF/classes/application.yaml",
    ] {
        // 成员不存在（老版本结构）→ 跳过该文件
        let Ok(mut f) = archive.by_name(member) else {
            continue;
        };
        let mut text = String::new();
        if f.read_to_string(&mut text).is_ok() {
            for p in crate::ops::external_config::find_duplicate_keys(&text) {
                problems.push(format!("[{member}] {p}"));
            }
        }
    }
    Ok(problems)
}

// 调用方（安装管线）仅 Windows 编译，macOS dev 侧放行 dead_code
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
/// 纯 Rust 解压（2026-12-09 起解压环节完全由本程序接管，不再调用系统
/// tar / PowerShell）：
/// - 生产实测：Windows 系统 tar / Expand-Archive 存在「返回成功但未写入
///   任何文件」的失败模式——目标目录只剩旧安装残留（assets/geo/logo.jpg），
///   报「未找到 index.html」却分不清是包坏还是解压没生效
/// - 逐条目解压，路径经 enclosed_name 校验（zip slip 防护，拒绝越界条目）
/// - 每个条目失败都聚合上报，不再只给一句笼统的「解压失败」
/// - 自检：清单有条目却 0 落盘 = 从未真正解压 → 当场报错并带包内顶层
/// - 返回 zip 顶层清单，安装失败时与目标目录顶层并排展示、一次定责
fn extract_zip(zip_path: &str, dest: &str) -> Result<Vec<String>, String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("创建目标目录失败：{e}"))?;
    let file = std::fs::File::open(zip_path).map_err(|e| format!("打开安装包失败：{e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("安装包无法读取（损坏或非 zip）：{e}"))?;

    let dest_root = std::path::Path::new(dest)
        .canonicalize()
        .map_err(|e| format!("目标目录不可用：{e}"))?;
    let total = archive.len();

    // zip 顶层清单（去重、排序）：安装失败时与目标目录顶层并排展示
    let mut top: Vec<String> = Vec::new();
    for i in 0..total {
        if let Ok(e) = archive.by_index(i) {
            let first = e
                .name()
                .split('/')
                .find(|s| !s.is_empty())
                .unwrap_or_default()
                .to_string();
            if !first.is_empty() && !top.contains(&first) {
                top.push(first);
            }
        }
    }
    top.sort();

    let mut done = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for i in 0..total {
        let mut entry = match archive.by_index(i) {
            Ok(e) => e,
            Err(e) => {
                failed.push(format!("#{}: {e}", i + 1));
                continue;
            }
        };
        // enclosed_name 拒绝绝对路径 / `..` 越界（zip slip），非法条目计入失败
        let Some(rel) = entry.enclosed_name() else {
            failed.push(format!("{}（非法路径）", entry.name()));
            continue;
        };
        let out = dest_root.join(rel);
        if entry.is_dir() {
            let _ = std::fs::create_dir_all(&out);
            done += 1;
            continue;
        }
        if let Some(parent) = out.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let write = std::fs::File::create(&out).and_then(|mut f| std::io::copy(&mut entry, &mut f));
        match write {
            Ok(_) => done += 1,
            Err(e) => failed.push(format!("{}: {e}", entry.name())),
        }
    }

    if !failed.is_empty() {
        let head: Vec<_> = failed.iter().take(5).cloned().collect();
        return Err(format!(
            "解压写入失败：{}/{} 个条目失败（{}）",
            failed.len(),
            total,
            head.join("；")
        ));
    }
    if total > 0 && done == 0 {
        return Err(format!(
            "解压自检失败：包内 {total} 个条目、实际落盘 0 个（从未真正解压）。包内顶层：{}",
            top.join(", ")
        ));
    }
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        "INFO",
        "install",
        "extract_zip",
        &format!(
            "纯Rust解压完成 条目={done}/{total} 目标={dest} 顶层=[{}]",
            top.join(",")
        ),
    );
    Ok(top)
}

/// 在解压目录里递归找 NSIS 安装程序：排除卸载器，按文件名打分
///（setup/install/安装 +4、含产品名 +2），同分取体积大的（主安装程序 vs 辅助工具）。
#[cfg(target_os = "windows")]
fn find_install_exe(root: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    let mut exes: Vec<std::path::PathBuf> = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .extension()
                .map(|x| x.eq_ignore_ascii_case("exe"))
                .unwrap_or(false)
            {
                exes.push(p);
            }
        }
    }
    let score = |p: &std::path::Path| -> i32 {
        let n = p
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if n.contains("uninstall") || n.contains("卸载") {
            return -1;
        }
        let mut s = 0;
        if n.contains("setup") || n.contains("install") || n.contains("安装") {
            s += 4;
        }
        if n.contains("鼎飞益") || n.contains("spatial") || n.contains("空间") {
            s += 2;
        }
        s
    };
    exes.into_iter().filter(|p| score(p) >= 0).max_by_key(|p| {
        let size = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        (score(p), size)
    })
}

/// gateway-console 安装版清理：静态托管运行时只需要 dist/（Nginx :4200 直出）
/// 与 package.json（「已安装」判定标记 + 目录定位标志），其余根条目——源码
/// src/、开发文档 doc/、public/、node_modules、锁文件、tsconfig/angular 配置、
/// 构建缓存——全是开发资产，zip 没过滤干净也不该落到安装目录。
///
/// 白名单制（比黑名单稳：以后打包混进任何新杂物都不用改代码）；安装包 zip
/// 本身若恰在安装目录内一并保护（不销毁资源文件）。返回（删除数, 失败项）。
/// 失败非致命：文件被占用时如实上报，由调用方留痕后继续（dist 已可用）。
#[cfg(any(target_os = "windows", test))]
fn prune_gateway_dev_files(root: &std::path::Path, zip_path: &str) -> (usize, Vec<String>) {
    let zip_name = std::path::Path::new(zip_path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned());
    let mut removed = 0usize;
    let mut failed = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) => return (0, vec![format!("读取安装目录失败：{e}")]),
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name == "dist" || name == "package.json" || Some(&name) == zip_name.as_ref() {
            continue;
        }
        let path = e.path();
        let r = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match r {
            Ok(()) => removed += 1,
            Err(err) => failed.push(format!("{name}: {err}")),
        }
    }
    (removed, failed)
}

/// 解压后在目标目录里递归定位「程序主目录」：zip 可能带任意深度的顶层目录
///（如 `dist-prod/dist/index.html`、`release/bundle/nsis/xxx.exe`）。
/// 广度优先取**最浅**命中（一层子目录优先于更深的嵌套），深度上限 6 层——
/// 2026-12-09 生产反馈：旧实现只搜两层，zip 多套一层目录就误报
/// 「解压完成但未找到标志文件，请确认安装包内容完整」，冤枉了完整的安装包。
#[cfg(target_os = "windows")]
fn locate_home(dest: &std::path::Path, marker: &str) -> Result<String, String> {
    const MAX_DEPTH: u8 = 6;
    // 真广度优先（FIFO）：按层下探，第一命中必是最浅层
    let mut queue: std::collections::VecDeque<(std::path::PathBuf, u8)> =
        std::collections::VecDeque::from([(dest.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if dir.join(marker).is_file() {
            return Ok(dir.to_string_lossy().to_string());
        }
        if depth >= MAX_DEPTH {
            continue;
        }
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                if e.path().is_dir() {
                    queue.push_back((e.path(), depth + 1));
                }
            }
        }
    }
    // 失败时把实际顶层结构带回错误信息——「包内容完整吗」当场可判，不用再猜
    let top = std::fs::read_dir(dest)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .take(8)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    Err(format!(
        "解压完成但未找到标志文件 {marker}（目标目录顶层：{top}）"
    ))
}

/// artifact 下载壳自动拆解：GitHub Actions 下载到本地的 artifact 自带一层外层
/// zip（外层里只装着真正的安装包 zip）。用户把 artifact 原样拖进资源目录时，
/// 解出的顶层全是 .zip 文件——不拆壳 locate_home 必报「未找到标志文件」。
/// 顶层**全部**是 .zip 文件时逐个解包进目标目录并删壳；出现任何真实内容
/// （目录/index.html 等）即停。最多拆 max_depth 层（防异常嵌套）。
#[cfg(target_os = "windows")]
fn unwrap_zip_shells(dest: &std::path::Path, max_depth: u8) -> Result<(), String> {
    let is_zip = |p: &std::path::Path| {
        p.is_file()
            && p.extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("zip"))
                .unwrap_or(false)
    };
    for _ in 0..max_depth {
        let entries: Vec<std::path::PathBuf> = match std::fs::read_dir(dest) {
            Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
            Err(e) => return Err(format!("读取解压目录失败：{e}")),
        };
        if entries.is_empty() || !entries.iter().all(|p| is_zip(p)) {
            break; // 顶层为空或已有真实内容：不是下载壳，原样安装
        }
        for zp in &entries {
            extract_zip(&zp.to_string_lossy(), &dest.to_string_lossy())?;
            let _ = std::fs::remove_file(zp); // 壳删掉：不残留、不再被扫出
        }
    }
    Ok(())
}

/// 目标目录顶层清单（错误消息用，最多 8 项）。
#[cfg(target_os = "windows")]
fn top_level_names(dest: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dest)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().to_string())
                .take(8)
                .collect()
        })
        .unwrap_or_default()
}

/// 写配置 + 初始化数据（mysql 初始化数据目录较慢，分钟级属正常）。
#[cfg(target_os = "windows")]
fn configure_zip_target(target: &str, home: &str) -> Result<String, String> {
    match target {
        "mysql" => {
            let ini = mysql_ini_path(home);
            std::fs::write(&ini, build_mysql_ini(home))
                .map_err(|e| format!("写入 my.ini 失败：{e}"))?;
            // 卸载保留数据 → 重装复用：datadir 已初始化（含系统库）直接跳过，
            // 再跑 --initialize-insecure 会因目录非空而失败
            if mysql_data_initialized(home) {
                return Ok(
                    "检测到已有数据目录——本次重装保留全部业务数据（不重新初始化，重启即可用原库）。\
                     如需清空重来：先卸载并勾选「同时删除程序与数据目录」"
                        .into(),
                );
            }
            let mysqld = format!("{home}\\bin\\mysqld.exe");
            let out = crate::win_cmd::std_cmd(&mysqld)
                // --defaults-file 必须是首个选项（mysqld 的解析要求）
                .args([
                    format!("--defaults-file={ini}").as_str(),
                    "--initialize-insecure",
                    "--console",
                ])
                .output()
                .map_err(|e| format!("无法运行 mysqld.exe：{e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                let tail: String = err
                    .lines()
                    .rev()
                    .take(5)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                return Err(format!("数据目录初始化失败：{tail}"));
            }
            Ok("已写入 my.ini 并初始化数据目录（root 空密码，装好后请尽快改密）".into())
        }
        "redis" => {
            if !std::path::Path::new(&redis_conf_path(home)).is_file() {
                std::fs::write(format!("{home}\\redis-dfy.conf"), build_redis_conf())
                    .map_err(|e| format!("写入 redis 配置失败：{e}"))?;
                Ok("已写入最小配置 redis-dfy.conf（端口 6379）".into())
            } else {
                Ok("使用安装包自带的 redis.windows.conf".into())
            }
        }
        "nginx" => {
            // 顶层版本目录已由解压后的搬平（relocate）归一到根，此处绝不能再拍一次：
            // 安装根恰好只有 conf/ 一个目录时会把 conf 内容错误上移，nginx 布局即毁
            // 运行时需要的 logs 目录（error.log/access.log 运行时创建，pid 也在这）
            std::fs::create_dir_all(format!("{home}\\logs"))
                .map_err(|e| format!("创建 logs 目录失败：{e}"))?;
            // 端口预检 + 自动换端口：80 被 Windows 保留区间/其他程序占用时
            // 换到可用端口写进 conf（检测、健康、访问地址全链路读 conf 跟随）
            let (listen, switched) = crate::ops::nginx_config::pick_listen_port();
            // 覆盖 zip 自带的默认 nginx.conf（它不包含我们的反代规则）
            let conf_path = format!("{home}\\conf\\nginx.conf");
            std::fs::write(&conf_path, build_nginx_conf(home, listen))
                .map_err(|e| format!("写入 nginx.conf 失败：{e}"))?;
            let switched_note = if switched {
                format!("；80 端口不可用（被系统保留/占用），已自动改用 {listen}")
            } else {
                String::new()
            };
            Ok(format!(
                "已拍平版本目录、创建 logs/、写入默认 nginx.conf（监听 {listen}，反代 /admin-api → 48085{switched_note}）"
            ))
        }
        "dfy-ui" => {
            // 顶层 dist/ 包裹已由解压后的搬平（relocate）归一到根——此处绝不能再拍：
            // 安装根只有 assets/ 一个目录时（Vite 构建常见布局）会把 assets 内容
            // 错误上移，index.html 的 /assets/ 引用全部 404（2026-12-09 修复）
            // 只清理搬平后仍残留的嵌套 dist/（zip 结构 dist/dist/ 这种）
            let dist_dir = std::path::Path::new(home).join("dist");
            if dist_dir.is_dir() {
                // 还有 dist/，把里面内容再拍一次
                for item in std::fs::read_dir(&dist_dir)
                    .map_err(|e| format!("读取 dist 目录失败：{e}"))?
                    .flatten()
                {
                    let target = std::path::Path::new(home).join(item.file_name());
                    std::fs::rename(item.path(), &target)
                        .map_err(|e| format!("移动 {} 失败：{e}", item.path().display()))?;
                }
                std::fs::remove_dir_all(&dist_dir).ok();
            }
            Ok("已解压 dfy-ui 构建产物，前端静态文件已就绪".into())
        }
        "java" => {
            // 平台直接指向：写用户级 JAVA_HOME + 把 {home}\bin 追加进用户 PATH。
            // PATH 必须配——否则 cmd 里 `java -version` 无法识别；注册表原始读写
            // 而非 setx（避免长 PATH 被截断），写完自动广播。
            // 卸载时删除该变量并从 PATH 移除条目即可完全清理，系统零残留
            #[cfg(target_os = "windows")]
            {
                set_user_java_home(home).map_err(|e| format!("配置 JAVA_HOME 失败：{e}"))?;
                let bin = format!("{home}\\bin");
                match ensure_user_path_entry(&bin) {
                    Ok(true) => {
                        Ok(format!(
                            "已写入用户级 JAVA_HOME={home}，并把 {bin} 加入用户 PATH（重开命令行窗口生效）"
                        ))
                    }
                    Ok(false) => {
                        Ok(format!("已写入用户级 JAVA_HOME={home}（PATH 中已存在 {bin}，未重复添加）"))
                    }
                    Err(e) => Err(format!("PATH 追加失败：{e}")),
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                let _ = home;
                Ok("非 Windows 平台无需配置".into())
            }
        }
        // edge-conductor：部署即最新配置——config.toml 缺失生成、过期重置
        //（旧配置备份 .bak-<epoch>），保证新程序永远配着平台最新模板
        "edge-conductor" => ensure_fresh_edge_config(std::path::Path::new(home)),
        // gateway-console：静态托管管线——zip 内置预构建 dist（ng build 产物），
        // 解压 + Nginx 接管即装完；本管线没有 npm install，目标机无需 Node.js
        "gateway-console" => {
            let dist = std::path::Path::new(home).join("dist").join("index.html");
            if dist.is_file() {
                Ok(format!(
                    "检测到预构建静态产物 {}（Nginx 托管方案，无需 Node.js/npm）",
                    dist.display()
                ))
            } else {
                Err(format!(
                    "安装包缺少预构建产物 {}——静态托管版 gateway-console.zip 需内置 dist/（打包机执行 npm run build:prod 生成后重新打包），目标机无需安装 Node.js",
                    dist.display()
                ))
            }
        }
        _ => Err("该目标没有配置步骤".into()),
    }
}

/// 注册并启动 Windows 服务（应用整体 requireAdministrator：SCM API 直接
/// 操作 + 平台进程管理器清残留——不再经 cmd 复合脚本/提权）。
/// 语义与原复合脚本一致：停旧服务 → 清进程 → 等端口释放 → 删旧注册 →
/// 安装服务 → 启动。
/// mysql 例外（2026-12-14 平台托管定案）：只做「从 Windows 接管」四步清理，
/// 不再 `mysqld --install`——启动走平台进程管理器（registry run_cmd），
/// mysqld 第一现场（stdout/stderr）由内存环捕获，不再被 SCM 吞掉。
#[cfg(target_os = "windows")]
fn register_and_start(target: &str, home: &str) -> Result<(), String> {
    let (svc, _port) = service_spec(target).unwrap();
    let (image, install_cmd, args): (&str, Vec<String>, Option<Vec<String>>) = match target {
        "mysql" => (
            "mysqld.exe",
            vec![],
            None, // 不注册 Windows 服务：清理到第 4 步即返回（平台进程管理器托管）
        ),
        "redis" => (
            "redis-server.exe",
            vec![
                format!("{home}\\redis-server.exe"),
                "--service-install".into(),
            ],
            Some(vec![
                redis_conf_path(home),
                "--service-name".into(),
                svc.into(),
            ]),
        ),
        "nginx" => return Ok(()), // nginx 不走 Windows 服务注册，由平台进程管理器直接托管启停
        _ => return Err("该目标没有服务注册管线".into()),
    };
    // 1. 停旧服务（不存在/已停止都忽略，成败以下一步复核为准）
    let _ = crate::win_api::service_stop(svc);
    // 2. 清残留进程（等价 taskkill /f /im）
    for _ in 0..20 {
        let alive = crate::win_api::all_image_pids()
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case(image) && !v.is_empty());
        if alive {
            crate::win_api::kill_image(image);
            std::thread::sleep(std::time::Duration::from_millis(200));
        } else {
            break;
        }
    }
    // 3. 等端口释放（原 ping -n 3 等价 3 秒）
    std::thread::sleep(std::time::Duration::from_secs(3));
    // 4. 删旧服务注册（原 sc delete；不存在忽略）
    let _ = crate::win_api::service_delete(svc);
    // mysql 到此为止：SCM 注册已清除，Windows 不再碰 mysqld——启动交给
    // 平台进程管理器（registry run_cmd，装完由调用方 start_with_deps 拉起）
    if target == "mysql" {
        crate::debug_log::entry(
            crate::debug_log::APP_SCOPE,
            "INFO",
            "install",
            "mysql_detach_scm",
            "MySQL 已从 Windows 服务注册脱钩（停旧服务+清进程+删注册），改由平台进程管理器托管",
        );
        return Ok(());
    }
    // 5. 安装服务（redis-server 自带 --service-install，必须执行程序本身）
    let program = install_cmd[0].clone();
    let mut c = crate::win_cmd::std_cmd(&program);
    c.args(&install_cmd[1..]);
    if let Some(extra) = args {
        c.args(extra);
    }
    let out = c
        .output()
        .map_err(|e| format!("服务安装命令执行失败：{e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let err = if err.is_empty() {
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            err
        };
        return Err(format!(
            "服务安装失败（退出码 {:?}）：{err}",
            out.status.code()
        ));
    }
    // 6. 启动服务（成败以调用方 service_running 复核为准）
    crate::win_api::service_start(svc)?;
    Ok(())
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
async fn run_zip_install(
    state: Arc<RepairState>,
    target: &'static str,
    zip_path: String,
    install_dir: String,
    config_dir: String,
    env_cache: EnvCache,
    procs: Arc<crate::ops::process::ProcManager>,
    registry: Vec<crate::ops::registry::ServiceDef>,
) {
    let label = crate::ops::resource::target_label(target);
    let spec = service_spec(target);
    state.log(format!(
        "开始安装 {label}（免安装版）：{zip_path} → {install_dir}"
    ));

    // ===== 重装检测：目标目录已存在 = 覆盖安装（重装）而非首装 =====
    // 留痕点：用户反馈"重装行为不符合预期"时，第一手证据就是这次安装到底是首装还是重装
    let reinstalling = std::path::Path::new(&install_dir).is_dir()
        && std::fs::read_dir(&install_dir)
            .map(|d| d.count())
            .unwrap_or(0)
            > 0;
    if reinstalling {
        let busy = match target {
            "nginx" => crate::api::handlers_repair::image_running("nginx.exe"),
            "mysql" => crate::api::handlers_repair::image_running("mysqld.exe"),
            "redis" => crate::api::handlers_repair::image_running("redis-server.exe"),
            _ => false,
        };
        state.log(format!(
            "检测到 {label} 已有安装目录，本次为覆盖安装（重装）"
        ));
        crate::debug_log::entry(
            crate::debug_log::APP_SCOPE,
            "INFO",
            "install",
            "reinstall_check",
            &format!("target={target} 覆盖安装 安装目录={install_dir} 运行中={busy}"),
        );
    }

    // ===== mysql 数据安全闸门（2026-12-14 用户实证事故）：mysqld 在跑就先停干净
    // 再解压/拍平——数据文件被锁会让搬移失败；绝不带着运行中的 mysqld 搬数据。
    // 停不干净直接中止重装（数据分毫不动），不允许侥幸。 =====
    if target == "mysql" && crate::ops::mysql_hosting::mysqld_running() {
        state.log("检测到 mysqld 正在运行——重装前先优雅停止（数据保护：避免文件占用导致搬移失败）");
        let dir_for_stop = install_dir.clone();
        let cred = crate::ops::mysql_credential::load(std::path::Path::new(&config_dir));
        let procs_for_stop = procs.clone();
        let stopped = tokio::task::spawn_blocking(move || {
            crate::ops::mysql_hosting::stop_sync(&dir_for_stop, &cred, &procs_for_stop)
        })
        .await;
        match stopped {
            Ok(Ok(_)) => {
                state.log("mysqld 已停止（优雅停止优先，兜底强杀）");
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
            Ok(Err(e)) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!(
                        "停止运行中的 mysqld 失败：{e}——为保护数据已中止重装，请手动停止后重试"
                    ),
                )
                .await;
                return;
            }
            Err(e) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("停止任务异常：{e}——已中止重装"),
                )
                .await;
                return;
            }
        }
    }

    // nginx 重装的用户配置保护：必须在解压之前读进内存——zip 若为平铺结构
    // （conf/ 在顶层），解压会直接覆盖 install_dir\conf\nginx.conf，解压后再
    // 读到的已是 zip 默认配置，「保留用户配置」就成了空话（2026-12-09 修复：
    // 读取时机原先在解压之后，平铺包下保护必然失效）。
    let user_nginx_conf: Option<String> = if target == "nginx" && reinstalling {
        std::fs::read_to_string(format!("{install_dir}\\conf\\nginx.conf")).ok()
    } else {
        None
    };

    // ===== 解压 + 定位主目录 =====
    state.patch(|j| j.stage = "extract".into());
    // java 免安装版：解压前清掉旧 JDK——平台目录只保留一套 JDK（标准 JDK 17），
    // 旧版本残留会让 managed_java_home 命中旧版本（「装了 8 却启动 17」类诡异现场）
    if target == "java" {
        let old = std::path::Path::new(&install_dir);
        if old.is_dir() {
            state.log(format!(
                "检测到旧 JDK 目录 {install_dir}，先清除（平台目录只保留一套 JDK）"
            ));
            if let Err(e) = std::fs::remove_dir_all(old) {
                // 清不掉多半是旧 JDK 正在被占用：带着残留解压只会新旧混杂，如实终止
                finish(
                    state,
                    env_cache,
                    false,
                    format!("清除旧 JDK 目录失败（可能正被占用）：{e}"),
                )
                .await;
                return;
            }
            state.log("旧 JDK 目录已清除");
        }
    }
    // 部署即全新安装（2026-11-11 edge-conductor 定案；2026-12-09 扩到静态站）——
    // 解压前清空旧安装目录：
    // - edge-conductor：旧程序/旧数据/旧配置一并清除（没有这一步：CI zip 只有 exe
    //   不带 config.toml，旧配置幸存 → 新版本永远带着旧地址跑，VerneMQ 被拒事故）
    // - dfy-ui / gateway-console：旧静态内容残留会被部署判定/修复中心探测当成
    //   「已部署」，安装失败后照样报运行中——清空后失败即缺失，检测与安装结果
    //   完全对应（2026-12-09 生产定案：dfy-ui 安装失败却全绿的事故现场）
    if matches!(target, "edge-conductor" | "dfy-ui" | "gateway-console") {
        let old = std::path::Path::new(&install_dir);
        // 护源防护：安装包本身在安装目录内时跳过清空（极端配置下清空会销毁 zip，
        // 解压必然失败——与其失败丢源，不如跳过清空按覆盖更新走，只留痕说明）
        let zip_inside_install = std::path::Path::new(&zip_path)
            .canonicalize()
            .ok()
            .zip(std::path::Path::new(&install_dir).canonicalize().ok())
            .map(|(z, t)| z.starts_with(&t))
            .unwrap_or(false);
        if zip_inside_install {
            state.log("安装包位于安装目录内，跳过清空（防止销毁安装源），按覆盖更新处理");
        } else if old.is_dir() && std::fs::read_dir(old).map(|d| d.count()).unwrap_or(0) > 0 {
            state.log(format!(
                "检测到旧版 {label} 安装目录，先清空（全新安装：旧内容一并清除，杜绝残留混入新版本或掩盖安装失败）"
            ));
            let clear_dir = install_dir.clone();
            let cleared = tokio::task::spawn_blocking(move || {
                std::fs::remove_dir_all(&clear_dir).map_err(|e| format!("清除旧安装目录失败：{e}"))
            })
            .await;
            match cleared {
                Ok(Ok(())) => {
                    state.log("旧安装目录已清空（将按平台最新模板全新安装）");
                }
                Ok(Err(e)) => {
                    finish(
                        state,
                        env_cache,
                        false,
                        format!("{e}——请先在「服务总览」停止该服务并关闭文件占用后重试"),
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    finish(
                        state,
                        env_cache,
                        false,
                        format!("清除旧安装目录任务异常：{e}"),
                    )
                    .await;
                    return;
                }
            }
        }
        // remove_dir_all 已摘掉 install_dir——extract_zip 需要目标根存在
        if let Err(e) = std::fs::create_dir_all(&install_dir) {
            finish(state, env_cache, false, format!("重建安装目录失败：{e}")).await;
            return;
        }
    }
    state.log("正在解压安装包（大包需 1-2 分钟）…");
    let marker = match target {
        "mysql" => r"bin\mysqld.exe",
        "redis" => "redis-server.exe",
        // JDK/JRE zip 的标志二进制（zip 可能带顶层目录 jdk8uXXX-jre/）
        "java" => r"bin\java.exe",
        // nginx zip 顶层带 nginx-x.y.z/，标志在顶层（zip 解压后先 locate_home 再拍平）
        "nginx" => "nginx.exe",
        // dfy-ui dist zip 标志文件：index.html
        "dfy-ui" => "index.html",
        // edge-conductor：CI 产物 zip（可能带顶层目录），标志二进制
        "edge-conductor" => "edgecd-daemon.exe",
        // gateway-console：源码工程 zip——package.json 找到即定位到家目录
        "gateway-console" => "package.json",
        _ => {
            finish(
                state,
                env_cache,
                false,
                format!("{label} 没有免安装版（zip）安装管线"),
            )
            .await;
            return;
        }
    };
    let located = {
        let zp = zip_path.clone();
        let dd = install_dir.clone();
        tokio::task::spawn_blocking(move || {
            let dd_path = std::path::Path::new(&dd);
            extract_zip(&zp, &dd)
                // artifact 下载壳自动拆解：顶层全是 .zip（外壳包着安装包）时逐层解开
                .and_then(|_| unwrap_zip_shells(dd_path, 2))
                .and_then(|()| {
                    // 双清单并排定责：包内顶层 vs 目标目录顶层当场对比——
                    // 包内有 {marker} 而目标没有 = 解压未生效；两边都没有 = 包本身不完整
                    let top = top_level_names(dd_path);
                    locate_home(dd_path, marker).map_err(|dest_err| {
                        format!(
                            "{dest_err}；安装包顶层：[{}]（包内有 {marker} 而目标没有 → 解压未生效；包内也没有 → 安装包本身不完整）",
                            top.join(", ")
                        )
                    })
                })
        })
        .await
    };
    let mut home = match located {
        Ok(Ok(h)) => {
            state.log(format!("解压完成，程序目录：{h}"));
            h
        }
        Ok(Err(e)) => {
            finish(state, env_cache, false, e).await;
            return;
        }
        Err(e) => {
            finish(state, env_cache, false, format!("解压任务异常：{e}")).await;
            return;
        }
    };

    // ===== nginx/dfy-ui/edge-conductor/gateway-console/mysql：程序目录搬平到 install_dir 根 =====
    // zip 顶层版本目录（nginx-x.y.z/、dist/、mysql-8.0.46-winx64/）会把关键文件埋进
    // 子目录，而探测、registry run_cmd、my.ini、datadir、监控中心日志入口全按
    // install_dir 根解析——不搬平就是「目录没找对」的根源（2026-12-14 用户实证：
    // mysqld 实际在 mysql-8.0.46-winx64\bin，平台按 install_dir\bin 找必然落空）。
    // 搬平后 home 归一为 install_dir，整条依赖链一个根。
    // locate_home 按 marker（mysql: bin\mysqld.exe）定位 home——zip 无嵌套时
    // home == install_dir，relocate 直接 no-op，不会误伤。
    // （nginx 用户配置的内存副本 user_nginx_conf 在解压前已读取，见上方）
    if matches!(
        target,
        "nginx" | "dfy-ui" | "edge-conductor" | "gateway-console" | "mysql"
    ) {
        let home_was_root = home == install_dir;
        let idd = install_dir.clone();
        let relocated =
            tokio::task::spawn_blocking(move || relocate_home_contents(&idd, &home)).await;
        match relocated {
            Ok(Ok(())) => {
                if !home_was_root {
                    state.log(format!("已把程序目录内容搬平到安装根目录：{install_dir}"));
                }
                home = install_dir.clone();
            }
            Ok(Err(e)) => {
                finish(state, env_cache, false, e).await;
                return;
            }
            Err(e) => {
                finish(state, env_cache, false, format!("搬平目录任务异常：{e}")).await;
                return;
            }
        }
    }

    // ===== gateway-console：安装版只留运行必需（dist/ + package.json）=====
    // zip 打包时没过滤干净也不怕：解压+搬平后按白名单清理，源码/开发文档/锁
    // 文件一律不落安装目录（旧版本安装残留的开发文件也一并清掉）。
    // 非致命：文件被占用清理失败时如实留痕，安装本体照常（dist 已可用）。
    if target == "gateway-console" {
        let idd = install_dir.clone();
        let zp = zip_path.clone();
        let pruned = tokio::task::spawn_blocking(move || {
            prune_gateway_dev_files(std::path::Path::new(&idd), &zp)
        })
        .await;
        match pruned {
            Ok((n, failed)) => {
                if n > 0 {
                    state.log(format!(
                        "已清理安装目录中的开发文件/文档 {n} 项（安装版仅保留 dist/ 与 package.json）"
                    ));
                }
                if !failed.is_empty() {
                    let msg = format!(
                        "部分开发文件清理失败（不影响运行，可手动删除）：{}",
                        failed.join("；")
                    );
                    state.log(format!("警告：{msg}"));
                    crate::debug_log::entry(
                        crate::debug_log::APP_SCOPE,
                        "WARN",
                        "install",
                        "gw_prune_fail",
                        &format!("target=gateway-console {msg}"),
                    );
                }
            }
            Err(e) => {
                state.log(format!("警告：开发文件清理任务异常（不影响运行）：{e}"));
            }
        }
    }

    // ===== dfy-ui：地图数据部署（geo*.zip 资源包 → 安装根 geo/）=====
    // 前端安装包与地图分离打包（dist 包不再内置 1.9G geo）：装完前端后按约定
    // 文件名 geo*.zip 在资源目录查找（安装包所在 dfy-ui/ 目录优先，资源根兜底），
    // 解压到安装根——zip 顶层 geo/ 落到 {install_dir}/geo/，与 index.html 同级。
    // 非致命：资源目录没有地图包/解压失败都不阻塞前端本体，只记日志提示。
    if target == "dfy-ui" {
        state.patch(|j| j.stage = "geo".into());
        let zroot = std::path::Path::new(&zip_path)
            .parent()
            .map(|p| p.to_path_buf());
        let zroot_for_geo = zroot.clone();
        let idd_for_geo = install_dir.clone();
        let geo = tokio::task::spawn_blocking(move || {
            deploy_geo_data(zroot_for_geo.as_deref(), std::path::Path::new(&idd_for_geo))
        })
        .await;
        match geo {
            Ok(Ok(Some(msg))) => {
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "INFO",
                    "install",
                    "geo_deployed",
                    &format!("target=dfy-ui {msg}"),
                );
                state.log(msg);
            }
            Ok(Ok(None)) => {
                state.log(
                    "资源目录未找到 geo*.zip，地图数据未部署（地图页面将不可用，其余功能正常）",
                );
            }
            Ok(Err(e)) => {
                state.log(format!("警告：地图数据部署失败（不影响前端本体）：{e}"));
            }
            Err(e) => {
                state.log(format!("警告：地图数据部署任务异常：{e}"));
            }
        }
    }

    // ===== edge-conductor：整合 greptimedb 时序库目录 =====
    // greptimedb 不在程序 zip 里：资源目录按约定放 greptimedb/（greptime.exe +
    // greptimedb.toml），安装时整目录复制到 install_dir/greptimedb，由
    // edgecd-daemon 按相对路径 ./greptimedb/greptime 自行拉起
    if target == "edge-conductor" {
        state.patch(|j| j.stage = "greptimedb".into());
        let zroot = std::path::Path::new(&zip_path)
            .parent()
            .map(|p| p.to_path_buf());
        // 专用克隆喂闭包（Windows-only 分支 mac 编译不到，E0382 只有 CI 能拦）
        let zroot_for_gt = zroot.clone();
        let idd_for_gt = install_dir.clone();
        let gt = tokio::task::spawn_blocking(move || {
            integrate_greptimedb(zroot_for_gt.as_deref(), std::path::Path::new(&idd_for_gt))
        })
        .await;
        match gt {
            Ok(Ok(msg)) => state.log(msg),
            Ok(Err(e)) => {
                finish(state, env_cache, false, e).await;
                return;
            }
            Err(e) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("GreptimeDB 整合任务异常：{e}"),
                )
                .await;
                return;
            }
        }
    }

    // ===== 写配置 + 初始化数据 =====
    state.patch(|j| j.stage = "configure".into());
    let cfg = {
        let home = home.clone();
        let t = target;
        tokio::task::spawn_blocking(move || configure_zip_target(t, &home)).await
    };
    match cfg {
        Ok(Ok(msg)) => state.log(msg),
        Ok(Err(e)) => {
            finish(state, env_cache, false, e).await;
            return;
        }
        Err(e) => {
            finish(state, env_cache, false, format!("配置任务异常：{e}")).await;
            return;
        }
    }

    // ===== 重装配置恢复：configure 刚写入的默认 nginx.conf 换回用户版 =====
    // configure_zip_target 无条件写默认模板（首装依赖它），重装时在这里覆盖回用户配置，
    // 保证「重装=修复程序文件，配置不动」。恢复失败则保留默认版并明确告知。
    if let Some(saved) = user_nginx_conf {
        let conf_path = format!("{home}\\conf\\nginx.conf");
        // 恢复前规范化 gateway 托管块：旧版面板的全局替换可能已把它改坏
        // （gateway 的 listen/proxy_pass/root 被并到主站值 → duplicate listen，
        // 原样恢复会让重装后 nginx 直接起不来）。块标注「自动勿编辑」，
        // 规范值即真值；主站字段是用户可配的，原样保留不动。
        let saved = normalize_gateway_console_block(&saved);
        match std::fs::write(&conf_path, &saved) {
            Ok(()) => {
                state.log(
                    "已保留你修改过的 nginx.conf（重置为默认请卸载后重装，或在配置面板手动改）",
                );
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "INFO",
                    "install",
                    "conf_preserve",
                    &format!(
                        "target=nginx 重装保留用户配置（{conf_path}，{} 字节）",
                        saved.len()
                    ),
                );
            }
            Err(e) => {
                state.log(format!(
                    "恢复原 nginx.conf 失败（{e}），当前为默认配置，请到 Nginx 配置面板重新调整"
                ));
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "ERROR",
                    "install",
                    "conf_preserve_failed",
                    &format!("target=nginx 恢复用户配置失败：{e}（已回退默认配置）"),
                );
            }
        }
    }

    // ===== gateway-console：接入 Nginx 4200 托管（静态托管方案，无 Node/npm） =====
    // 配置阶段已确认 dist 就绪；这里把托管 server 块写进 nginx.conf 并热加载，
    // 失败（Nginx 未装 / 配置校验不过）= 安装失败并给出可执行指引
    if target == "gateway-console" {
        let nginx_dir = registry
            .iter()
            .find(|d| d.id == "nginx")
            .map(|d| d.install_dir.clone())
            .unwrap_or_else(|| "C:/services/nginx".to_string());
        let idd = install_dir.clone();
        let wired =
            tokio::task::spawn_blocking(move || integrate_nginx_gateway_console(&nginx_dir, &idd))
                .await;
        match wired {
            Ok(Ok(msg)) => {
                state.log(msg);
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "INFO",
                    "install",
                    "gateway_console_nginx",
                    &format!("gateway-console 静态托管接入完成：install_dir={install_dir}"),
                );
            }
            Ok(Err(e)) => {
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "ERROR",
                    "install",
                    "gateway_console_nginx",
                    &format!("gateway-console 静态托管接入失败：{e}"),
                );
                finish(state, env_cache, false, e).await;
                return;
            }
            Err(e) => {
                finish(
                    state,
                    env_cache,
                    false,
                    format!("Nginx 托管接入任务异常：{e}"),
                )
                .await;
                return;
            }
        }
    }

    // ===== 注册 + 启动服务（一次 UAC）——java/nginx 跳过 =====
    if let Some((svc, _)) = spec {
        state.patch(|j| j.stage = "install".into());
        if target == "nginx" {
            state.log("nginx 无需注册为 Windows 服务，将由平台进程管理器直接托管启停");
        } else if target == "mysql" {
            // 平台托管定案（2026-12-14）：不注册 Windows 服务——register_and_start
            // 只做「从 Windows 接管」清理（停旧服务/清进程/删注册），启动走
            // 平台进程管理器（registry run_cmd = 安装目录 mysqld + 我们的 my.ini）。
            // mysqld 启动失败的第一现场由 stdout 内存环捕获，不再被 SCM 吞掉。
            state.log("MySQL 由平台进程管理器直接托管（不注册 Windows 服务）：清理历史服务注册…");
            let reg = {
                let home = home.clone();
                tokio::task::spawn_blocking(move || register_and_start("mysql", &home)).await
            };
            if let Ok(Err(e)) = &reg {
                finish(state, env_cache, false, format!("MySQL 接管清理失败：{e}")).await;
                return;
            }
            if reg.is_err() {
                finish(
                    state,
                    env_cache,
                    false,
                    "MySQL 接管清理任务异常".to_string(),
                )
                .await;
                return;
            }
            state.log(format!(
                "已清理历史 Windows 服务注册（{svc}），正在启动 MySQL（平台进程管理器，安装目录 {install_dir}）…"
            ));
            // 路径贯穿（2026-12-14 用户定案）：安装期把真实 mysqld.exe 路径落盘
            // 到 mysql-home.txt，运维/重启/优雅停止全部以这条记录为准——MySQL
            // zip 顶层版本目录（mysql-x.y.z-winx64/）使 mysqld 实际位置只有
            // 安装时才知道，禁止运维期硬编码假设
            let record = format!("{install_dir}\\mysql-home.txt");
            let real_mysqld = format!("{home}\\bin\\mysqld.exe");
            if let Err(e) = std::fs::write(&record, format!("{real_mysqld}\n")) {
                state.log(format!(
                    "警告：安装路径记录写入失败（{record}）：{e}——运维期将回退目录探测"
                ));
            } else {
                state.log(format!(
                    "安装路径已记录：{real_mysqld}（mysql-home.txt，运维全程以此为准）"
                ));
                crate::debug_log::entry(
                    crate::debug_log::APP_SCOPE,
                    "INFO",
                    "install",
                    "mysql_home_record",
                    &format!("target=mysql 真实路径落盘 {real_mysqld}"),
                );
            }
            let results = crate::ops::orchestrator::start_with_deps(&procs, &registry, "mysql");
            let ok = results.iter().all(|r| r.ok);
            for r in &results {
                if !r.ok {
                    state.log(format!(
                        "MySQL 启动失败：{}（错误输出已随消息带回——mysqld 第一现场不再被吞）",
                        r.error.clone().unwrap_or_default()
                    ));
                }
            }
            if !ok {
                let err = results
                    .iter()
                    .find(|r| !r.ok)
                    .and_then(|r| r.error.clone())
                    .unwrap_or_default();
                finish(state, env_cache, false, format!("MySQL 启动失败：{err}")).await;
                return;
            }
            state.log("MySQL 已启动（平台进程管理器托管，数据目录在安装目录内）");
        } else {
            state.log(format!(
                "正在注册并启动 Windows 服务 {svc}… 请在 UAC 弹窗中点击「是」…"
            ));
            let reg = {
                let home = home.clone();
                let t = target;
                tokio::task::spawn_blocking(move || register_and_start(t, &home)).await
            };
            match reg {
                Ok(Ok(())) => state.log(format!("服务 {svc} 已注册并启动")),
                Ok(Err(e)) => {
                    finish(
                        state,
                        env_cache,
                        false,
                        format!("服务注册/启动失败：{e}（可到 Windows 服务管理器查看 {svc} 状态）"),
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    finish(state, env_cache, false, format!("服务注册任务异常：{e}")).await;
                    return;
                }
            }
        }
    }

    // ===== 验证：nginx/dfy-ui 检查文件就绪；mysql/redis 轮询端口；java 版本验证 =====
    state.patch(|j| j.stage = "verify".into());
    if target == "nginx" {
        let home_for_verify = home.clone();
        let v = tokio::task::spawn_blocking(move || {
            let p = std::path::Path::new(&home_for_verify);
            let exe = p.join("nginx.exe");
            let conf = p.join("conf").join("nginx.conf");
            let logs = p.join("logs");
            if !exe.is_file() {
                Err(format!("未找到 nginx.exe：{}", exe.display()))
            } else if !conf.is_file() {
                Err(format!("未找到 conf/nginx.conf：{}", conf.display()))
            } else if !logs.is_dir() {
                Err(format!("未找到 logs 目录：{}", logs.display()))
            } else {
                Ok(())
            }
        })
        .await;
        match v {
            Ok(Ok(())) => {
                state.log("验证通过：nginx.exe + conf/nginx.conf + logs/ 均就绪");
                // 探测基准明示：修复中心「已安装」判定就看这个路径下的 nginx.exe，
                // 与上面「解压完成，程序目录」对照——两处不一致即状态不更新的根因
                state.log(format!(
                    "[状态自检] 修复中心探测基准：{}\\nginx.exe 存在 = 已安装",
                    install_dir
                ));
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    "INFO",
                    "install_verify",
                    "nginx",
                    &format!("基准 {}\\nginx.exe；home={}", install_dir, home),
                );
                // ===== 安装即运行：nginx 是常驻服务（前端静态托管 + API 反代），
                // 装完立刻拉起，用户不需要再找「启动」按钮——修复中心的启停按钮
                // 只用于停止/重启运维。80 端口被占时 spawn 日志回流会给出原因。
                state.log("正在自动启动 Nginx（常驻服务，安装即运行）…");
                let results = crate::ops::orchestrator::start_with_deps(&procs, &registry, "nginx");
                for r in &results {
                    if !r.ok {
                        state.log(format!(
                            "自动启动失败：{}",
                            r.error.clone().unwrap_or_default()
                        ));
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let running = crate::ops::env_repair::nginx_running();
                let listen = crate::ops::nginx_config::site_port();
                if running {
                    state.log(format!(
                        "Nginx 已自动启动并在后台运行（监听 {listen}，反代 /admin-api/ → 48085）"
                    ));
                    crate::ops_events::record(
                        "installer",
                        "nginx",
                        "autostart",
                        true,
                        &format!("安装完成自动启动（常驻服务，监听 {listen}）"),
                    );
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "INFO",
                        "install_autostart",
                        "nginx",
                        "自动启动成功（nginx.exe 常驻）",
                    );
                } else {
                    let tail = std::fs::read_to_string(format!(
                        "{}\\logs\\platform-spawn.log",
                        install_dir.trim_end_matches('\\')
                    ))
                    .map(|t| {
                        let ls: Vec<&str> = t.lines().collect();
                        let start = ls.len().saturating_sub(5);
                        ls[start..].join(" | ")
                    })
                    .unwrap_or_default();
                    state.log(format!(
                        "Nginx 自动启动未就绪（可能 {listen} 端口被占用）。可在修复中心点「启动」重试，失败原因会直接显示。日志：{tail}"
                    ));
                    crate::ops_events::record(
                        "installer",
                        "nginx",
                        "autostart",
                        false,
                        &format!("自动启动未就绪（可能 {listen} 端口被占用）。日志尾部：{tail}"),
                    );
                    debug_log::entry(
                        debug_log::APP_SCOPE,
                        "WARN",
                        "install_autostart",
                        "nginx",
                        &format!("自动启动未就绪；spawn 日志：{tail}"),
                    );
                }
                finish(state, env_cache, true, String::new()).await;
            }
            Ok(Err(e)) => finish(state, env_cache, false, e).await,
            Err(e) => finish(state, env_cache, false, format!("验证任务异常：{e}")).await,
        }
        return;
    }
    if target == "dfy-ui" {
        let home_for_verify = home.clone();
        let v = tokio::task::spawn_blocking(move || {
            let p = std::path::Path::new(&home_for_verify);
            let idx = p.join("index.html");
            if !idx.is_file() {
                Err(format!(
                    "未找到 index.html：{}（解压后前端文件不完整）",
                    idx.display()
                ))
            } else {
                // dist 规模一并落日志：识别「装了但 zip 是空包/只有半包」
                fn count(d: &std::path::Path, n: &mut u64, bytes: &mut u64, depth: u32) {
                    if depth > 6 {
                        return;
                    }
                    if let Ok(rd) = std::fs::read_dir(d) {
                        for e in rd.flatten() {
                            let p = e.path();
                            if p.is_dir() {
                                count(&p, n, bytes, depth + 1);
                            } else if let Ok(m) = e.metadata() {
                                *n += 1;
                                *bytes += m.len();
                            }
                        }
                    }
                }
                let mut n = 0u64;
                let mut bytes = 0u64;
                count(p, &mut n, &mut bytes, 0);
                Ok((n, bytes))
            }
        })
        .await;
        match v {
            Ok(Ok((files, bytes))) => {
                state.log(format!(
                    "验证通过：dfy-ui 前端静态文件已就绪（{files} 个文件 / {bytes} 字节）"
                ));
                state.log(format!(
                    "[状态自检] 修复中心探测基准：{}\\index.html 存在 = 已安装",
                    install_dir
                ));
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    "INFO",
                    "install_verify",
                    "dfy-ui",
                    &format!("基准 {}\\index.html；home={}", install_dir, home),
                );
                // ===== 装完页面立刻可达：前端是静态目录，由 nginx 托管——
                // nginx 未启动时拉起（已在跑则 skip_running 跳过）。
                // 与 dfy-backend 同理念：默认自动启动，运维启停走独立按钮。
                state.log("正在确保 Nginx 运行（前端页面由 Nginx 托管）…");
                let results = crate::ops::orchestrator::start_with_deps(&procs, &registry, "nginx");
                for r in &results {
                    if !r.ok {
                        state.log(format!(
                            "Nginx 启动失败：{}（页面暂时打不开——请先解决 Nginx 再访问）",
                            r.error.clone().unwrap_or_default()
                        ));
                    }
                }
                let nginx_ok = results.iter().all(|r| r.ok);
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let up = crate::api::handlers_repair::image_running("nginx.exe");
                if nginx_ok && up {
                    state.log("Nginx 运行中：现在可直接访问前端页面（http://localhost/）");
                } else if nginx_ok {
                    state.log("Nginx 启动命令已下发（1.5s 内未探到进程，请稍后刷新状态确认）");
                }
                crate::ops_events::record(
                    "installer",
                    "dfy-ui",
                    "autostart",
                    nginx_ok,
                    &format!("安装完成确保 Nginx 托管（nginx.exe 进程探测：{up}）"),
                );
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    if nginx_ok { "INFO" } else { "WARN" },
                    "install_autostart",
                    "dfy-ui",
                    &format!(
                        "确保 Nginx 运行：deps_ok={nginx_ok} nginx.exe 进程={up}（页面可达的前置条件）"
                    ),
                );
                finish(state, env_cache, true, String::new()).await;
            }
            Ok(Err(e)) => finish(state, env_cache, false, e).await,
            Err(e) => finish(state, env_cache, false, format!("验证任务异常：{e}")).await,
        }
        return;
    }
    if target == "edge-conductor" {
        let home_for_verify = home.clone();
        let v = tokio::task::spawn_blocking(move || {
            let p = std::path::Path::new(&home_for_verify);
            let exe = p.join("edgecd-daemon.exe");
            if !exe.is_file() {
                return Err(format!("未找到 edgecd-daemon.exe：{}", exe.display()));
            }
            let gt = p.join("greptimedb").join("greptime.exe");
            if !gt.is_file() {
                return Err(format!(
                    "未找到 greptimedb\\greptime.exe：{}（资源目录需有 greptimedb 目录：greptime.exe + greptimedb.toml）",
                    gt.display()
                ));
            }
            // 部署即最新配置：缺失生成、过期重置（旧配置备份 .bak-<epoch>）——
            // 写失败视为安装失败（没有 config.toml edgecd-daemon 起不来）
            let cfg = p.join("config.toml");
            ensure_fresh_edge_config(&cfg)
        })
        .await;
        match v {
            Ok(Ok(cfg_msg)) => {
                state.log("验证通过：edgecd-daemon.exe + greptimedb/greptime.exe 均就绪");
                state.log(format!("{cfg_msg}——可在服务总览启动边缘计算"));
                state.log(format!(
                    "[状态自检] 修复中心探测基准：{install_dir}\\edgecd-daemon.exe 存在 = 已安装"
                ));
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    "INFO",
                    "install_verify",
                    "edge-conductor",
                    &format!(
                        "基准 {install_dir}\\edgecd-daemon.exe；greptimedb=就位；config.toml=有（{cfg_msg}）"
                    ),
                );
                finish(state, env_cache, true, String::new()).await;
            }
            Ok(Err(e)) => finish(state, env_cache, false, e).await,
            Err(e) => finish(state, env_cache, false, format!("验证任务异常：{e}")).await,
        }
        return;
    }
    // gateway-console：静态托管验证——package.json（源码标记）+ dist（静态产物）
    // 双就绪，托管通道（nginx 4200）幂等复核；基准日志与修复中心探测口径一致
    if target == "gateway-console" {
        let home_for_verify = home.clone();
        let nginx_dir_for_verify = registry
            .iter()
            .find(|d| d.id == "nginx")
            .map(|d| d.install_dir.clone())
            .unwrap_or_else(|| "C:/services/nginx".to_string());
        let v = tokio::task::spawn_blocking(move || {
            let p = std::path::Path::new(&home_for_verify);
            if !p.join("package.json").is_file() {
                return Err(format!("未找到 package.json：{}", p.display()));
            }
            let idx = p.join("dist").join("index.html");
            if !idx.is_file() {
                return Err(format!(
                    "未找到 dist/index.html：{}（zip 未带预构建静态产物）",
                    idx.display()
                ));
            }
            // dist 规模一并落日志：识别「空包/半包」
            fn count(d: &std::path::Path, n: &mut u64, bytes: &mut u64, depth: u32) {
                if depth > 6 {
                    return;
                }
                if let Ok(rd) = std::fs::read_dir(d) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            count(&p, n, bytes, depth + 1);
                        } else if let Ok(m) = e.metadata() {
                            *n += 1;
                            *bytes += m.len();
                        }
                    }
                }
            }
            let mut n = 0u64;
            let mut bytes = 0u64;
            count(&p.join("dist"), &mut n, &mut bytes, 0);
            if n == 0 {
                return Err(format!(
                    "dist 目录为空：{}（zip 内静态产物缺失）",
                    p.join("dist").display()
                ));
            }
            // 托管通道复核（幂等自愈）：configure 之后若 nginx.conf 被覆盖/回滚，
            // verify 阶段再补一次——错误信息进任务失败日志，可直接定位
            integrate_nginx_gateway_console(&nginx_dir_for_verify, &home_for_verify)?;
            Ok((n, bytes))
        })
        .await;
        match v {
            Ok(Ok((files, bytes))) => {
                state.log(format!(
                    "验证通过：静态产物就绪（dist {files} 个文件 / {bytes} 字节），Nginx 4200 托管通道已接入"
                ));
                state.log(format!(
                    "[状态自检] 修复中心探测基准：{install_dir}\\package.json + dist\\index.html 存在 = 已安装"
                ));
                // ===== 装完立刻可达：托管通道已写入，Nginx 未跑时拉起
                //（已在跑则 start_with_deps skip_running 跳过），与 dfy-ui 同理念
                state.log("正在确保 Nginx 运行（Gateway Console 由 Nginx 托管在 4200）…");
                let results = crate::ops::orchestrator::start_with_deps(&procs, &registry, "nginx");
                let nginx_ok = results.iter().all(|r| r.ok);
                if !nginx_ok {
                    for r in &results {
                        if !r.ok {
                            state.log(format!(
                                "Nginx 启动失败：{}（http://127.0.0.1:4200 暂时打不开——请先解决 Nginx）",
                                r.error.clone().unwrap_or_default()
                            ));
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let up = crate::api::handlers_repair::image_running("nginx.exe");
                if nginx_ok && up {
                    state.log("Nginx 运行中：Gateway Console 已可访问 http://127.0.0.1:4200/");
                } else if nginx_ok {
                    state.log("Nginx 启动命令已下发（1.5s 内未探到进程，请稍后刷新状态确认）");
                }
                crate::ops_events::record(
                    "installer",
                    "gateway-console",
                    "autostart",
                    nginx_ok,
                    &format!("安装完成确保 Nginx 托管 4200（nginx.exe 进程探测：{up}）"),
                );
                debug_log::entry(
                    debug_log::APP_SCOPE,
                    if nginx_ok { "INFO" } else { "WARN" },
                    "install_autostart",
                    "gateway-console",
                    &format!(
                        "确保 Nginx 运行：deps_ok={nginx_ok} nginx.exe 进程={up}（4200 可达的前置条件）"
                    ),
                );
                finish(state, env_cache, true, String::new()).await;
            }
            Ok(Err(e)) => finish(state, env_cache, false, e).await,
            Err(e) => finish(state, env_cache, false, format!("验证任务异常：{e}")).await,
        }
        return;
    }
    let Some((svc, port)) = spec else {
        let home_for_verify = home.clone();
        let v = tokio::task::spawn_blocking(move || {
            verify_java_home(&home_for_verify, JDK_DEFAULT_MAJOR)
        })
        .await;
        match v {
            Ok(Ok((maj, min, pat))) => {
                state.log(format!(
                    "验证通过：JDK {maj}.{min}.{pat} 可用，JAVA_HOME 已指向 {home}"
                ));
                state.log("提示：已开终端里的 JAVA_HOME 是旧值，重开终端后生效");
                finish(state, env_cache, true, String::new()).await;
            }
            Ok(Err(e)) => {
                finish(state, env_cache, false, e).await;
            }
            Err(e) => {
                finish(state, env_cache, false, format!("验证任务异常：{e}")).await;
            }
        }
        return;
    };
    state.log(format!("等待 {label} 在端口 {port} 监听…（首次启动较慢）"));
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        "INFO",
        "install_verify",
        "port_wait",
        &format!("target={target} 开始等待服务端口 {port} 监听（上限 45 轮 × 1s）"),
    );
    let mut ok = false;
    let mut tries: u32 = 0;
    for _ in 0..45 {
        tries += 1;
        if crate::ops::health::check_tcp("127.0.0.1", port, 800) {
            ok = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    crate::debug_log::entry(
        crate::debug_log::APP_SCOPE,
        if ok { "INFO" } else { "ERROR" },
        "install_verify",
        "port_wait_result",
        &format!(
            "target={target} 端口 {port} {}（探测 {tries} 轮）——{}",
            if ok { "已监听" } else { "45s 内未监听" },
            if ok {
                "服务就绪".to_string()
            } else if target == "mysql" {
                format!("检查平台安装目录 {install_dir}（my.ini/datadir/bin）与 data/mysql.err 错误日志")
            } else {
                format!("检查服务 {svc} 状态")
            }
        ),
    );
    if ok {
        state.log(format!("验证通过：端口 {port} 正在监听"));
        finish(state, env_cache, true, String::new()).await;
    } else {
        finish(
            state,
            env_cache,
            false,
            if target == "mysql" {
                format!(
                    "MySQL 端口 {port} 未监听——启动失败原因已带 stdout/stderr 捕获，请查看上方任务日志与 {install_dir}\\data\\mysql.err"
                )
            } else {
                format!("服务已注册但端口 {port} 未监听，请检查 {svc} 启动状态")
            },
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// zip 免安装版管线：服务名/端口映射与配置生成。
    #[test]
    fn zip_pipeline_spec_and_configs() {
        assert_eq!(service_spec("mysql"), Some(("MySQL80", 3306)));
        assert_eq!(service_spec("redis"), Some(("Redis", 6379)));
        assert_eq!(service_spec("nginx"), Some(("nginx", 80)));
        assert_eq!(service_spec("java"), None, "java 走 msi/在线，无 zip 管线");

        let ini = build_mysql_ini(r"C:\services\mysql");
        assert!(ini.contains("basedir=C:/services/mysql"));
        assert!(ini.contains("datadir=C:/services/mysql/data"));
        assert!(ini.contains("port=3306"));
        // 平台托管：正式错误日志固定名——监控中心入口稳定可枚举
        assert!(ini.contains("log-error=C:/services/mysql/data/mysql.err"));
        assert!(!ini.contains('\\'), "my.ini 路径不应含反斜杠: {ini}");

        assert_eq!(build_redis_conf(), "port 6379\nbind 0.0.0.0\n");

        // nginx.conf 关键元素：反代 /api → 48085、监听端口参数化、日志/pid 路径、root 指向 dfy-ui 根
        let conf = build_nginx_conf(r"C:\services\nginx", 80);
        assert!(conf.contains("listen       80;"));
        // 80 被 Windows 保留区间占用时安装期自动换端口：listen 必须跟着参数走
        let conf_alt = build_nginx_conf(r"C:\services\nginx", 8080);
        assert!(conf_alt.contains("listen       8080;"));
        assert!(
            !conf_alt.contains("listen       80;"),
            "换端口后不应残留 80"
        );
        assert!(conf.contains("proxy_pass http://127.0.0.1:48085/admin-api/;"));
        assert!(conf.contains("C:/services/nginx/logs/error.log"));
        assert!(conf.contains("C:/services/nginx/logs/nginx.pid"));
        assert!(
            conf.contains("try_files $uri $uri/ /index.html;"),
            "SPA 路由兜底必须存在"
        );
        assert!(
            conf.contains("root  C:/services/dfy-ui-admin-vue3-master;"),
            "root 必须指向 dfy-ui 安装根（dist 内容已搬平）: {conf}"
        );
        assert!(!conf.contains("/dist"), "root 不应再带 /dist 后缀: {conf}");
    }

    /// edge-conductor 部署即最新配置：旧 config.toml（如 VerneMQ 旧地址）必须被
    /// 重置为平台最新模板并备份；已是最新则幂等；缺失则生成。
    /// 回归点：2026-11-11 生产问题——重装后旧配置幸存，初始化仍连 127.0.0.1 被拒。
    #[test]
    fn edge_config_fresh_reset_backup_and_idempotent() {
        let dir = std::env::temp_dir().join(format!("dfy-ops-edge-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.toml");

        // 旧安装残留：模拟旧模板（broker 地址换回 127.0.0.1）
        let stale = EDGE_CONFIG_TEMPLATE.replace("192.168.56.101", "127.0.0.1");
        assert_ne!(stale, EDGE_CONFIG_TEMPLATE, "夹具必须与最新模板不同");
        std::fs::write(&cfg, &stale).unwrap();

        // 过期 → 重置为最新模板 + 旧配置备份
        let msg = ensure_fresh_edge_config(&cfg).unwrap();
        assert!(msg.contains("重置"), "过期配置必须被重置: {msg}");
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            EDGE_CONFIG_TEMPLATE,
            "重置后必须是平台最新模板"
        );
        let baks = |d: &std::path::Path| {
            std::fs::read_dir(d)
                .unwrap()
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().contains(".bak-"))
                .count()
        };
        assert_eq!(baks(&dir), 1, "旧配置必须备份一份");

        // 幂等：已是最新 → 不动、不产生新备份
        let msg2 = ensure_fresh_edge_config(&cfg).unwrap();
        assert!(
            msg2.contains("已是平台最新"),
            "已是最新不应重复重置: {msg2}"
        );
        assert_eq!(baks(&dir), 1, "幂等运行不应新增备份");

        // 缺失 → 生成最新模板
        std::fs::remove_file(&cfg).unwrap();
        let msg3 = ensure_fresh_edge_config(&cfg).unwrap();
        assert!(msg3.contains("生成"), "缺失时必须生成: {msg3}");
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), EDGE_CONFIG_TEMPLATE);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// gateway-console 静态托管：nginx.conf 4200 托管块的写入 → 幂等 → 摘除往返。
    /// 关键回归点：写入/摘除必须字节级还原原配置（多一个空行都算破坏用户配置）；
    /// 路径含 dist 直出、/api、/admin-api、/ws 三路反代（与 proxy.conf.json 同口径）。
    /// 测试机无 nginx.exe → validate_and_reload 自动跳过 -t/热加载，可安全跨平台跑。
    #[test]
    fn gateway_console_nginx_block_roundtrip() {
        let base = std::env::temp_dir().join(format!("dfy-ops-gw-nginx-{}", std::process::id()));
        let conf_dir = base.join("conf");
        std::fs::create_dir_all(&conf_dir).unwrap();
        let conf = conf_dir.join("nginx.conf");
        let original = "http {\n    server {\n        listen 80;\n    }\n}\n";
        std::fs::write(&conf, original).unwrap();
        let nginx_dir = base.to_str().unwrap();
        let home = "C:/services/gateway-console";

        // 写入：4200 server 块 + 直出 dist + 三路反代
        let msg = integrate_nginx_gateway_console(nginx_dir, home).unwrap();
        assert!(msg.contains("4200"), "接入消息应给出 4200 入口: {msg}");
        let now = std::fs::read_to_string(&conf).unwrap();
        assert!(now.contains("listen 4200;"), "必须有 4200 监听: {now}");
        assert!(
            now.contains("C:/services/gateway-console/dist"),
            "root 必须指向安装根/dist: {now}"
        );
        assert!(
            now.contains("proxy_pass http://127.0.0.1:8084;"),
            "/api 反代 8084: {now}"
        );
        assert!(
            now.contains("proxy_pass http://127.0.0.1:48085;"),
            "/admin-api 反代 48085: {now}"
        );
        assert!(
            now.contains("proxy_pass http://127.0.0.1:8085;"),
            "/ws 反代 8085: {now}"
        );
        assert!(
            now.contains("try_files $uri $uri/ /index.html;"),
            "SPA 路由兜底: {now}"
        );
        assert!(now.contains("listen 80;"), "原有 80 站点必须保留: {now}");

        // 幂等：内容未变则不重写（updated == original 快路径）
        integrate_nginx_gateway_console(nginx_dir, home).unwrap();
        let again = std::fs::read_to_string(&conf).unwrap();
        assert_eq!(now, again, "重复接入必须幂等");

        // 摘除：字节级还原原配置
        let rmsg = remove_nginx_gateway_console(nginx_dir).unwrap();
        assert!(rmsg.contains("移除") || rmsg.contains("摘除"), "{rmsg}");
        let restored = std::fs::read_to_string(&conf).unwrap();
        assert_eq!(
            restored, original,
            "摘除后必须还原原配置（不多空行/不丢内容）"
        );

        // 再摘一次：无配置时是幂等 Ok
        let again2 = remove_nginx_gateway_console(nginx_dir).unwrap();
        assert!(again2.contains("无需移除"), "{again2}");

        // conf 不存在 → Err 并指引先装 Nginx（不是静默成功）
        let missing = base.join("no-such");
        let err = integrate_nginx_gateway_console(missing.to_str().unwrap(), home).unwrap_err();
        assert!(
            err.contains("先在修复中心安装 Nginx"),
            "错误必须可执行: {err}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// normalize_gateway_console_block：被旧版 apply 改坏的 marker 块按规范模板
    /// 重贴（幂等）；无 marker 的配置原样返回（gateway 未接入的机器不加块）。
    #[test]
    fn normalize_gateway_repairs_corrupted_block() {
        // 旧版全局替换的典型现场：gateway 块的 listen 4200 被改成主站端口、
        // 反代被改成同值、root 被改成主站目录
        let corrupted = r#"worker_processes  1;

events {
}

http {
    server {
        listen       88;
        root  C:/services/dfy-ui-admin-vue3-master;
    }

# >>> dfy-ops gateway-console (auto) >>> 静态托管，勿手动编辑
server {
    listen 88;
    root "C:/services/dfy-ui-admin-vue3-master";

    location /api/ {
        proxy_pass http://127.0.0.1:8085/admin-api/;
    }
}
# <<< dfy-ops gateway-console (auto) <<<
}
"#;
        let fixed = normalize_gateway_console_block(corrupted);
        // 主站块不动
        assert!(
            fixed.contains("listen       88;"),
            "主站配置不能动: {fixed}"
        );
        // gateway 块恢复规范值
        assert!(
            fixed.contains("listen 4200;"),
            "gateway 必须回到 4200: {fixed}"
        );
        assert!(
            fixed.contains("proxy_pass http://127.0.0.1:8084;"),
            "{fixed}"
        );
        assert!(
            fixed.contains("proxy_pass http://127.0.0.1:8085;"),
            "{fixed}"
        );
        assert!(
            fixed.contains("C:/services/gateway-console/dist"),
            "gateway root 恢复: {fixed}"
        );
        // 幂等：再跑一次零变化
        let again = normalize_gateway_console_block(&fixed);
        assert_eq!(fixed, again, "规范化必须幂等");
        // 无 marker：原样返回
        let plain = "server {\n    listen 80;\n}\n";
        assert_eq!(normalize_gateway_console_block(plain), plain);
    }

    /// relocate_home_contents：版本子目录内容搬平到安装根（nginx/dfy-ui 状态探测的关键前提）。
    #[test]
    fn relocate_home_flattens_versioned_subdir() {
        let base = std::env::temp_dir().join(format!("dfy-ops-relocate-{}", std::process::id()));
        let install_dir = base.join("services/nginx");
        let home = install_dir.join("nginx-1.28.0");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(home.join("conf")).unwrap();
        std::fs::create_dir_all(home.join("logs")).unwrap();
        std::fs::write(home.join("nginx.exe"), b"fake").unwrap();
        std::fs::write(home.join("conf/nginx.conf"), b"conf").unwrap();
        std::fs::write(home.join("logs/.keep"), b"").unwrap();

        relocate_home_contents(install_dir.to_str().unwrap(), home.to_str().unwrap()).unwrap();

        assert!(
            install_dir.join("nginx.exe").is_file(),
            "nginx.exe 必须落在安装根"
        );
        assert!(install_dir.join("conf/nginx.conf").is_file());
        assert!(install_dir.join("logs").is_dir());
        assert!(!home.exists(), "搬平后版本子目录应被删除");

        // 同目录幂等：home == install_dir 时直接 Ok 不动文件
        relocate_home_contents(install_dir.to_str().unwrap(), install_dir.to_str().unwrap())
            .unwrap();
        assert!(
            install_dir.join("nginx.exe").is_file(),
            "幂等调用不得破坏已有文件"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    /// gateway-console 安装白名单清理：只留 dist/ + package.json，
    /// 源码/开发文档/锁文件全删，安装包 zip 自身受保护。
    #[test]
    fn gw_prune_keeps_only_runtime_files() {
        let base = std::env::temp_dir().join(format!("dfy-ops-gw-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // 模拟「打包时没过滤干净」的安装目录：doc/src/锁文件/配置全混进来了
        for d in [
            "dist/assets",
            "src/app",
            "doc/实施文档",
            "node_modules/x",
            ".angular/cache",
            "public",
        ] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        for f in [
            "dist/index.html",
            "package.json",
            "angular.json",
            "tsconfig.app.json",
            "proxy.conf.json",
            "pnpm-lock.yaml",
            "README.md",
            "doc/配置使用指南.md",
            "src/main.ts",
        ] {
            std::fs::write(base.join(f), b"x").unwrap();
        }
        // 安装包 zip 恰在安装目录内：必须保留（不销毁资源文件）
        let zip_inside = base.join("gateway-console.zip");
        std::fs::write(&zip_inside, b"zip").unwrap();

        let (n, failed) = prune_gateway_dev_files(&base, zip_inside.to_str().unwrap());
        assert!(failed.is_empty(), "不应有清理失败项: {failed:?}");

        // 白名单：运行必需必须还在
        assert!(
            base.join("dist/index.html").is_file(),
            "dist/ 是 Nginx 直出内容，必须保留"
        );
        assert!(base.join("dist/assets").is_dir(), "dist 子内容必须整棵保留");
        assert!(
            base.join("package.json").is_file(),
            "package.json 是安装标记+定位标志，必须保留"
        );
        assert!(zip_inside.is_file(), "安装目录内的 zip 必须受保护");

        // 黑名单：开发资产必须一个不剩
        for gone in [
            "src",
            "doc",
            "node_modules",
            ".angular",
            "public",
            "angular.json",
            "tsconfig.app.json",
            "proxy.conf.json",
            "pnpm-lock.yaml",
            "README.md",
        ] {
            assert!(!base.join(gone).exists(), "{gone} 应被清理出安装目录");
        }
        // 5 根级目录（src、doc、node_modules、.angular、public）+ 5 根级文件
        //（dist、package.json、zip 保留；doc/、src/ 内部文件随父目录整体删除不单计）
        assert_eq!(n, 10, "清理计数应如实");

        // 幂等：再清一次无事发生
        let (n2, failed2) = prune_gateway_dev_files(&base, zip_inside.to_str().unwrap());
        assert_eq!(n2, 0, "已干净的目录再清理不应删除任何东西");
        assert!(failed2.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 纯 Rust 解压接管后的行为契约：真实造包 → 解压 → 落盘完整、
    /// 顶层清单正确；坏包（无法读取）当场报错；0 落盘自检报错。
    #[test]
    fn extract_zip_pure_rust_roundtrip() {
        use std::io::Write as _;

        let base = std::env::temp_dir().join(format!("dfy-ops-extzip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let zip_path = base.join("pack.zip");
        let dest = base.join("out");

        // 造一个含 index.html + 嵌套资源的真实 zip
        {
            let f = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            zw.start_file("index.html", opts).unwrap();
            zw.write_all(b"<html>ok</html>").unwrap();
            zw.start_file("assets/app.js", opts).unwrap();
            zw.write_all(b"console.log(1)").unwrap();
            zw.finish().unwrap();
        }

        let top = extract_zip(zip_path.to_str().unwrap(), dest.to_str().unwrap())
            .expect("完好的包必须解压成功");
        assert_eq!(top, vec!["assets".to_string(), "index.html".to_string()]);
        assert!(dest.join("index.html").is_file(), "标志文件必须真实落盘");
        assert!(dest.join("assets/app.js").is_file(), "嵌套资源必须落盘");

        // 坏包：不是 zip → 必须当场报错（而不是返回成功留下空目录）
        let bad = base.join("bad.zip");
        std::fs::write(&bad, b"definitely not a zip").unwrap();
        let err = extract_zip(bad.to_str().unwrap(), base.join("out2").to_str().unwrap())
            .expect_err("坏包必须报错");
        assert!(err.contains("无法读取"), "坏包错误应点明包不可读：{err}");

        // 目标目录顶层 + 包内顶层双清单定责链路（locate_home 仅 Windows 编译）
        #[cfg(target_os = "windows")]
        {
            let err =
                super::locate_home(&dest, "no-such-marker.txt").expect_err("没有标志文件必须失败");
            assert!(err.contains("目标目录顶层"), "错误应带目标顶层：{err}");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// artifact 下载壳回归锚点：外层 zip 只装着内层安装包 zip（用户把 Actions
    /// artifact 原样拖进资源目录的真实形态）。extract 后顶层全是 .zip →
    /// unwrap_zip_shells 必须拆壳，locate_home 随后能找到标志文件；壳文件删除。
    #[cfg(target_os = "windows")]
    #[test]
    fn unwrap_zip_shells_peels_artifact_shell() {
        use std::io::Write as _;

        let base = std::env::temp_dir().join(format!("dfy-ops-shell-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let shell = base.join("artifact.zip");
        let dest = base.join("out");

        // 内层安装包：index.html 在顶层
        let inner = base.join("inner.zip");
        {
            let f = std::fs::File::create(&inner).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            zw.start_file("index.html", opts).unwrap();
            zw.write_all(b"<html>ok</html>").unwrap();
            zw.finish().unwrap();
        }
        // 外层 artifact 壳：只装 inner.zip
        {
            let f = std::fs::File::create(&shell).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            zw.start_file("dfy-ui-dist.zip", opts).unwrap();
            zw.write_all(std::fs::read(&inner).unwrap().as_slice())
                .unwrap();
            zw.finish().unwrap();
        }

        extract_zip(shell.to_str().unwrap(), dest.to_str().unwrap()).expect("外壳解压成功");
        assert!(super::unwrap_zip_shells(&dest, 2).is_ok(), "拆壳不应报错");
        assert!(
            dest.join("index.html").is_file(),
            "拆壳后标志文件必须在顶层（此前正是这里报「未找到标志文件」）"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dest)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".zip"))
            .collect();
        assert!(leftovers.is_empty(), "壳必须删干净，残留：{leftovers:?}");

        // 真实内容不被误拆：顶层有 index.html（非 zip）时拆壳为 no-op
        std::fs::write(dest.join("readme.txt"), b"hello").unwrap();
        assert!(super::unwrap_zip_shells(&dest, 2).is_ok());
        assert!(dest.join("readme.txt").is_file(), "真实内容不得被动");

        let _ = std::fs::remove_dir_all(&base);
    }
}
