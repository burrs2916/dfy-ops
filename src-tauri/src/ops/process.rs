use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, OnceLock};

/// debug.log 里平台托管进程启停的结构化 scope
pub const PROC_SCOPE: &str = "Proc";

/// run_cmd 中 `{java}` 占位符解析（2026-11-03 定案）：**只认平台托管 JDK**
/// （C:\services\jdk，安装管线装的哪个版本就用哪个——平台标准 JDK 17，
/// 向下兼容跑 JDK8 字节码）。不再做 PATH/JAVA_HOME 多重解析——那会拾起
/// 系统预装的旧 JDK（版本不可控的兜底），与「平台安装的 JDK 是唯一运行时」
/// 的单一标准冲突。托管 JDK 不存在时回退裸 `java`（CreateProcess PATH 语义）。
pub fn resolve_java_placeholder(cmd: &str) -> String {
    if !cmd.contains("{java}") {
        return cmd.to_string();
    }
    if let Some(home) = crate::ops::env_repair::managed_java_home() {
        let exe = if cfg!(target_os = "windows") {
            "java.exe"
        } else {
            "java"
        };
        return cmd.replace("{java}", &format!("{home}\\bin\\{exe}"));
    }
    if cfg!(target_os = "windows") {
        crate::debug_log::entry(
            crate::debug_log::APP_SCOPE,
            "WARN",
            "spawn",
            "java_placeholder_fallback",
            "平台托管 JDK（C:\\services\\jdk）不存在，{java} 回退 PATH java——请先在「修复中心 → 安装维护」安装 Java",
        );
    }
    cmd.replace("{java}", "java")
}

/// 进程管理器：以 shell 启动本地服务，并记录子进程句柄以便停止。
pub struct ProcManager {
    children: Mutex<HashMap<String, Child>>,
    /// 用户显式 stop 过的服务：保活看门狗跳过，直到下一次显式 start。
    suppressed: Mutex<HashMap<String, ()>>,
    /// 平台至少成功拉起过一次的服务：保活只管自己拉起过的，
    /// 平台没碰过的外部服务（detected）不由看门狗接管。
    ever_started: Mutex<HashMap<String, ()>>,
    /// 最近一次观测到的退出码（按服务 id）。看门狗/等待就绪超时给出
    /// 「exit=多少」——2026-11-02 实测 dfy-backend 启动秒退却查无死因，
    /// 根因就是退出码和子进程输出从未被带回。
    last_exit: Mutex<HashMap<String, i32>>,
}

/// 各服务 spawn 的 stdout/stderr 内存环形捕获（id → 末尾若干行）。
/// 运行期零落盘：stdout 与服务自写的正式日志（dfy-server.log/api.log）
/// 内容一模一样，整体落盘是纯磁盘冗余（2026-12-12 用户定案）；但进程
/// 秒退时的输出是启动失败的第一现场——只保留末尾 SPAWN_TAIL_CAP 行。
static SPAWN_TAILS: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();
const SPAWN_TAIL_CAP: usize = 50;

/// drain 线程把一行子进程输出追加进该 id 的环形缓冲（超上限挤掉最旧）。
fn push_spawn_line(id: &str, raw: &str) {
    let line = raw.trim_end();
    if line.trim().is_empty() {
        return;
    }
    let line = {
        let c = line.chars().count();
        if c > 200 {
            let head: String = line.chars().take(200).collect();
            format!("{head}…")
        } else {
            line.to_string()
        }
    };
    let map = SPAWN_TAILS.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut m) = map.lock() {
        let ring = m.entry(id.to_string()).or_default();
        if ring.len() >= SPAWN_TAIL_CAP {
            ring.remove(0);
        }
        ring.push(line);
    }
}

/// spawn 后起 drain 线程持续抽干 stdout/stderr（pipe 满没人读会阻塞子进程
/// 的 println——必须持续读），只留末尾进内存环。管道关闭（进程退出）即结束。
fn drain_spawn_output(id: String, stream: impl std::io::Read + Send + 'static) {
    use std::io::BufRead as _;
    let mut reader = std::io::BufReader::new(stream);
    let mut buf = String::new();
    loop {
        buf.clear();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => return, // 管道关闭 / 读取失败：线程退出
            Ok(_) => push_spawn_line(&id, &buf),
        }
    }
}

impl ProcManager {
    pub fn new() -> Self {
        Self {
            children: Mutex::new(HashMap::new()),
            suppressed: Mutex::new(HashMap::new()),
            ever_started: Mutex::new(HashMap::new()),
            last_exit: Mutex::new(HashMap::new()),
        }
    }

    /// 该服务是否被用户显式停止过（保活看门狗据此跳过）。
    pub fn is_suppressed(&self, id: &str) -> bool {
        self.suppressed.lock().unwrap().contains_key(id)
    }

    /// 保活看门狗的候选：平台拉起过、当前不在跑、且未被显式停止的服务 id。
    /// 走 `is_running`（内部 try_wait 会回收死进程句柄），确保「崩了但未回收」
    /// 的服务也能进入重启名单。
    pub fn keepalive_candidates(&self) -> Vec<String> {
        let ever: Vec<String> = self.ever_started.lock().unwrap().keys().cloned().collect();
        ever.into_iter()
            .filter(|id| !self.is_suppressed(id) && !self.is_running(id))
            .collect()
    }

    /// 该服务是否已有存活进程。
    ///
    /// 真实存活探测（P1-4）：用 `try_wait` 探一次子进程——若已退出则立即回收僵尸并
    /// 移除记录，返回 false；仍在跑返回 true。这样「进程崩溃但我们还握着句柄」不会一直
    /// 误报 running=true，也不会留下僵尸进程占用 PID 表。
    pub fn is_running(&self, id: &str) -> bool {
        // 第一段：探测（持锁）。Ok(None)=仍在跑；Some(退出码)=已退出；Err=异常按退出处理。
        let exited: Option<i32> = {
            let mut map = self.children.lock().unwrap();
            let Some(child) = map.get_mut(id) else {
                return false;
            };
            match child.try_wait() {
                Ok(None) => return true,
                Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                Err(_) => Some(-1),
            }
        };
        // 第二段：回收 + 记录（锁已释放）。回收每个死进程只发生一次，
        // 所以这条日志天然去重——不会随状态轮询刷屏。
        let code = exited.unwrap_or(-1);
        self.children.lock().unwrap().remove(id);
        self.last_exit.lock().unwrap().insert(id.to_string(), code);
        crate::debug_log::entry(
            PROC_SCOPE,
            "WARN",
            "exit",
            "exited",
            &format!("id={id} 进程已退出 exit={code}（输出尾部随看门狗/启动超时日志带回；完整输出见安装目录 logs/platform-spawn.log）"),
        );
        false
    }

    /// 最近一次观测到的退出码（从未观测到退出返回 None）。
    pub fn last_exit_code(&self, id: &str) -> Option<i32> {
        self.last_exit.lock().unwrap().get(id).copied()
    }

    /// 服务启动 stdout 尾部（最多 max_lines 行，每行截 200 字符、去空行）。
    ///
    /// 数据源优先级：
    /// 1. **内存环形捕获**——本次 spawn 的 stdout/stderr 末尾若干行（运行期
    ///    零落盘）；进程秒退的原因（类版本不兼容/config.toml 缺失/端口被占）
    ///    就在这几行里，由启动超时/看门狗日志直接带回。
    /// 2. 服务自身日志兜底——`{install_dir}/logs/` 下最新修改的 .log
    ///    （dfy-server.log / api.log / nginx error.log）。
    ///
    /// 历史：stdout 曾整体重定向到 logs/platform-spawn.log——与服务自写的
    /// 正式日志内容一模一样，磁盘纯冗余（2026-12-12 用户定案：移除落盘，
    /// 改内存捕获；janitor 仍清理旧版本残留的 platform-spawn.log）。
    pub fn spawn_log_tail(id: &str, install_dir: &str, max_lines: usize) -> Vec<String> {
        if let Some(map) = SPAWN_TAILS.get() {
            let m = map.lock().unwrap();
            if let Some(ring) = m.get(id) {
                let start = ring.len().saturating_sub(max_lines);
                let lines: Vec<String> = ring.iter().skip(start).cloned().collect();
                if !lines.is_empty() {
                    return lines;
                }
            }
        }
        // 内存环无内容（如进程从未产出 stdout）→ 服务自身日志兜底
        let logs_dir = std::path::Path::new(install_dir).join("logs");
        let Ok(rd) = std::fs::read_dir(&logs_dir) else {
            return Vec::new();
        };
        let latest = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.extension().map(|x| x == "log").unwrap_or(false)
                    && p.file_name()
                        .map(|n| n.to_string_lossy() != "platform-spawn.log")
                        .unwrap_or(false)
            })
            .max_by_key(|p| {
                p.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .map(|t| {
                        t.duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0)
                    })
                    .unwrap_or(0)
            });
        let Some(path) = latest else {
            return Vec::new();
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return Vec::new();
        };
        let lines: Vec<&str> = text.lines().collect();
        let start = lines.len().saturating_sub(max_lines);
        lines[start..]
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let t = l.trim_end();
                if t.chars().count() > 200 {
                    let head: String = t.chars().take(200).collect();
                    format!("{head}…")
                } else {
                    t.to_string()
                }
            })
            .collect()
    }

    /// 启动服务（若已在运行则忽略）。run_cmd 以系统 shell 执行，
    /// 工作目录为 install_dir（相对路径命令如 `java -jar dfy-server/target/xxx.jar` 依赖它）。
    /// `{java}` 占位符在此统一解析为预置 JRE（exe 同级 resource/jre）——
    /// 检测与启动同源，绿色交付免安装。
    ///
    /// stdout/stderr 改为**内存环形捕获**（每服务保留末尾 50 行，见 SPAWN_TAILS）：
    /// 整体重定向到 platform-spawn.log 与服务自写日志内容一模一样，磁盘纯冗余
    ///（2026-12-12 用户定案）；秒退现场由内存环 + 服务日志兜底保留，
    /// 经 [`ProcManager::spawn_log_tail`] 带回。
    /// 同时写入 debug.log（scope=Proc），运行态复核由调用方完成。
    pub fn start(&self, id: &str, install_dir: &str, run_cmd: &str) -> std::io::Result<()> {
        // 先用 is_running（内部 try_wait）复核：进程已死但句柄还挂在 map 里时
        // 回收并继续 spawn——旧的 contains_key 短路会让「启动失败过一次」的服务
        // 之后永远启动不起来（点启动静默跳过，状态一直「已停止」）。
        if self.is_running(id) {
            crate::debug_log::entry(
                PROC_SCOPE,
                "INFO",
                "start",
                "skip_running",
                &format!("id={id} 已有存活进程，跳过重复启动"),
            );
            return Ok(());
        }
        // dfy-backend 启动前轮转应用日志（2026-11-03 用户定案）：旧日志不得
        // 继续向下追加——重命名留一份 .prev 备份（覆盖上一份），本次启动从
        // 空文件写。交付机上 dfy-server.log 永远是「本次启动」的日志，排查
        // 不用在几 MB 的历史里翻最新报错；.prev 留作上一次运行的现场。
        // rename 失败（如被占用）不影响启动，logback 会继续追加原文件。
        if id == "dfy-backend" {
            let logs_dir = std::path::Path::new(install_dir).join("logs");
            let cur = logs_dir.join("dfy-server.log");
            let prev = logs_dir.join("dfy-server.prev.log");
            if cur.is_file() {
                let _ = std::fs::rename(&cur, &prev);
            }
        }
        // 占位符解析链：{java} → 平台托管 JDK；{mysqld} → 探测链真实路径
        //（安装落盘记录 → 规范 bin → 嵌套兜底，见 mysql_hosting::mysqld_exe）
        let resolved = crate::ops::mysql_hosting::resolve_mysqld_placeholder(
            &resolve_java_placeholder(run_cmd),
        );
        // 新一次启动：清掉上一轮的内存捕获（只关心本次启动的输出）
        if let Some(map) = SPAWN_TAILS.get() {
            if let Ok(mut m) = map.lock() {
                m.remove(id);
            }
        }
        crate::debug_log::entry(
            PROC_SCOPE,
            "INFO",
            "start",
            "spawn",
            &format!("id={id} cwd={install_dir} cmd={resolved} stdout=内存捕获"),
        );
        let mut child = match spawn_detached_captured(install_dir, &resolved) {
            Ok(c) => c,
            Err(e) => {
                // spawn 失败必须落日志：java 路径不存在/logs 目录不可写等原因
                // 只从返回值看是「启动失败」，原因在这里才有第一现场
                crate::debug_log::entry(
                    PROC_SCOPE,
                    "ERROR",
                    "start",
                    "spawn_failed",
                    &format!("id={id} cmd={resolved} 错误：{e}"),
                );
                return Err(e);
            }
        };
        // drain 线程持续抽干管道（防 pipe 满阻塞子进程），输出进内存环
        let id_for_out = id.to_string();
        let id_for_err = id.to_string();
        if let Some(out) = child.stdout.take() {
            std::thread::Builder::new()
                .name(format!("spawn-tail-out-{id}"))
                .spawn(move || drain_spawn_output(id_for_out, out))
                .ok();
        }
        if let Some(err) = child.stderr.take() {
            std::thread::Builder::new()
                .name(format!("spawn-tail-err-{id}"))
                .spawn(move || drain_spawn_output(id_for_err, err))
                .ok();
        }
        crate::debug_log::entry(
            PROC_SCOPE,
            "INFO",
            "start",
            "spawned",
            &format!("id={id} pid={}", child.id()),
        );
        let mut map = self.children.lock().unwrap();
        map.insert(id.to_string(), child);
        // 显式启动解除保活抑制；并记录「平台拉起过」供看门狗接管
        self.suppressed.lock().unwrap().remove(id);
        self.ever_started.lock().unwrap().insert(id.to_string(), ());
        Ok(())
    }

    /// 停止服务（结束记录中的子进程及其整个进程树）。
    ///
    /// - Windows：`kill_tree` 纯 Rust 收集后代逐个 TerminateProcess（原
    ///   taskkill /T /F 语义——直接杀孙进程，java/nginx 不变孤儿）。
    /// - Unix：启动时为 shell 设了独立进程组（pgid == shell pid），这里用
    ///   `kill -KILL -<pgid>` 杀整组，`sh` 与其孙进程（java/nginx）一起退（P1-3）。
    pub fn stop(&self, id: &str) -> std::io::Result<()> {
        let mut map = self.children.lock().unwrap();
        if let Some(mut child) = map.remove(id) {
            // 整树终止耗时：定位「停止卡住/假死」用（正常 <1s，秒级以上说明有进程在抵抗）
            let t0 = std::time::Instant::now();
            crate::debug_log::entry(
                PROC_SCOPE,
                "INFO",
                "stop",
                "kill_tree",
                &format!("id={id} pid={}（杀整个进程树）", child.id()),
            );
            // 显式停止：保活看门狗不再自动拉起，直到下一次显式 start
            self.suppressed.lock().unwrap().insert(id.to_string(), ());
            #[cfg(target_os = "windows")]
            {
                let ok = crate::win_api::kill_tree(child.id());
                crate::debug_log::entry(
                    PROC_SCOPE,
                    if ok { "INFO" } else { "WARN" },
                    "stop",
                    "kill_tree",
                    &format!(
                        "id={id} {}",
                        if ok {
                            "进程树已终止"
                        } else {
                            "终止发起失败（进程可能已退出）"
                        }
                    ),
                );
            }
            #[cfg(unix)]
            {
                let pgid = child.id() as i32;
                // 负 pid 表示「进程组」；该组由 spawn 时 process_group(0) 设定。
                // 进程已自行退出时 kill 会报 EPERM/ESRCH，把 stderr 丢掉避免污染日志
                // （结果我们本就忽略，兜底仍走 child.kill() + child.wait()）。
                let _ = Command::new("kill")
                    .args(["-KILL", &format!("-{pgid}")])
                    .stderr(Stdio::null())
                    .status();
            }
            // 兜底：确保本进程句柄对应的直接子进程被结束并回收
            let _ = child.kill();
            let waited = child.wait();
            crate::debug_log::entry(
                PROC_SCOPE,
                if waited.is_ok() { "INFO" } else { "WARN" },
                "stop",
                "done",
                &format!(
                    "id={id} 句柄回收{} 耗时={:?}",
                    waited
                        .map(|s| format!("exit={}", s.code().unwrap_or(-1)))
                        .unwrap_or_else(|e| format!("失败：{e}")),
                    t0.elapsed()
                ),
            );
        }
        Ok(())
    }

    /// 停止服务（带兜底）：优先杀本平台拉起的进程树；没有句柄（平台重启过 /
    /// 服务由外部拉起）时，`stop` 是 no-op——这正是「界面显示停止成功、
    /// 端口仍在监听」的根源（2026-11-04 日志实锤：dfy-backend 连续 4 次
    /// stop 后复核 48085=true）。外部进程没有句柄可杀，但端口归服务专用：
    /// 占着声明端口的进程就是这个服务的实例，按端口强杀（复用启动前的
    /// kill_port_occupants 通道）。
    pub fn stop_deep(&self, id: &str, ports: &[u16]) -> std::io::Result<()> {
        if self.children.lock().unwrap().contains_key(id) {
            return self.stop(id);
        }
        crate::debug_log::entry(
            PROC_SCOPE,
            "INFO",
            "stop",
            "no_handle_fallback",
            &format!("id={id} 无本平台进程句柄（外部拉起/平台重启丢失），按声明端口强杀占用者 ports={ports:?}"),
        );
        let mut killed: Vec<u32> = Vec::new();
        for p in ports {
            killed.extend(kill_port_occupants(*p));
        }
        crate::debug_log::entry(
            PROC_SCOPE,
            "INFO",
            "stop",
            "fallback_done",
            &format!(
                "id={id} {}",
                if killed.is_empty() {
                    "端口无占用，视为已停止".to_string()
                } else {
                    format!("已强杀端口占用者 pid={killed:?}")
                }
            ),
        );
        Ok(())
    }

    /// 触发一次构建（异步、独立进程，不跟踪句柄），工作目录为 install_dir。
    /// 构建输出重定向到 `log_path`，便于前端轮询展示进度；另起线程等待进程结束
    /// 并写入结束标记（含 exit code），使前端能识别「构建完成 / 成功 / 失败」并停止轮询。
    pub fn build(&self, install_dir: &str, build_cmd: &str, log_path: &str) -> std::io::Result<()> {
        let child = spawn_to_log(install_dir, build_cmd, log_path)?;
        let marker_path = log_path.to_string();
        std::thread::spawn(move || {
            let mut child = child;
            let marker = match child.wait() {
                Ok(s) => format!(
                    "\n==== 构建结束：exit code {} ====\n",
                    s.code().unwrap_or(-1)
                ),
                Err(e) => format!("\n==== 构建等待失败：{} ====\n", e),
            };
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&marker_path)
            {
                let _ = f.write_all(marker.as_bytes());
            }
        });
        Ok(())
    }
}

/// 启动前端口残留清理：上一轮停止未杀干净的孤儿进程（用户手动关闭控制台
/// 窗口 / taskkill 失败 / 平台自身重启丢了 pid 记录）会一直占着服务端口，
/// 新进程 bind 失败秒退——「明明停了、启动还是失败」的主因。启动前发现
/// 端口仍被监听就强杀占用者（运维语义：该端口归此服务专用）。
/// 返回被杀的 PID 列表（空 = 端口本来就空闲，无需处理）。
pub fn kill_port_occupants(port: u16) -> Vec<u32> {
    let mut killed = Vec::new();
    #[cfg(target_os = "windows")]
    {
        // Rust TCP 表直查 LISTENING 占用者（原 netstat 文本解析 + taskkill）
        for pid in crate::win_api::listening_port_pids(port) {
            let ok = crate::win_api::kill_tree(pid);
            crate::debug_log::entry(
                PROC_SCOPE,
                if ok { "INFO" } else { "WARN" },
                "start_prepare",
                "kill_port_orphan",
                &format!(
                    "port={port} pid={pid} 清理{}",
                    if ok { "成功" } else { "失败" }
                ),
            );
            if ok {
                killed.push(pid);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(out) = Command::new("lsof")
            .args(["-t", "-i", &format!("TCP:{port}")])
            .output()
        {
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    let _ = Command::new("kill").args(["-9", &pid.to_string()]).output();
                    crate::debug_log::entry(
                        PROC_SCOPE,
                        "INFO",
                        "start_prepare",
                        "kill_port_orphan",
                        &format!("port={port} pid={pid} 已清理"),
                    );
                    killed.push(pid as u32);
                }
            }
        }
    }
    killed
}

/// 一次全量进程快照：把「逐服务起子进程」的探测合并为「一轮子进程 + 内存匹配」。
///
/// Windows 上每次 tasklist / netstat / PowerShell 都是 0.1-2s 的子进程调用，
/// 全量检测若逐服务执行（9 服务 × 1-3 次调用，串行）要数秒——这是「检测服务状态
/// 与环境」在 Windows 上慢的最大来源。快照只做两次全量采集（tasklist + netstat），
/// 命令行映射懒加载（仅存在镜像未命中且允许兜底的服务时取一次），之后全部在内存
/// 匹配：全量检测的子进程调用从 O(N) 降到 O(1)。
pub struct ProcSnapshot {
    /// 归一化镜像名（小写、去 .exe）→ PID 列表。Unix 上为空（pgrep 按名即时查，本身很快）。
    #[cfg(target_os = "windows")]
    image_pids: HashMap<String, Vec<u32>>,
    /// PID → 正在 LISTEN 的本地端口。Unix 上为空（按需 lsof）。
    #[cfg(target_os = "windows")]
    pid_ports: HashMap<u32, Vec<u16>>,
    /// Windows 全量命令行映射（PID → 完整命令行），首次命令行兜底时懒加载一次
    /// （PowerShell Get-CimInstance 全量 1-2s，替代逐 token 查询的 N×1-2s）。
    #[cfg(target_os = "windows")]
    cmdline: std::sync::OnceLock<HashMap<u32, String>>,
}

/// 镜像名归一化：小写、去 .exe 后缀。tasklist 报 "java.exe"、配置写 "java"，
/// 归一化后同一键，「含/不含 .exe 各试一次」的旧逻辑在此自动等价。
#[allow(dead_code)] // 解析纯函数跨平台编译供测试使用；Unix 上无生产调用方
fn normalize_image(name: &str) -> String {
    let n = name.trim().to_lowercase();
    n.strip_suffix(".exe").unwrap_or(&n).to_string()
}

/// 解析 `tasklist /FO CSV /NH` 全量输出：归一化镜像名 → PID 列表。纯函数便于测试
/// （Windows 解析逻辑在 macOS/CI 上即可验证，不必到 Windows 主机试错）。
#[allow(dead_code)] // 同上
fn parse_tasklist_csv(text: &str) -> HashMap<String, Vec<u32>> {
    let mut map: HashMap<String, Vec<u32>> = HashMap::new();
    for line in text.lines() {
        // CSV 行："镜像名","PID","会话名",...
        let cols: Vec<&str> = line.split('"').collect();
        if cols.len() < 4 {
            continue;
        }
        if let Ok(pid) = cols[3].trim().parse::<u32>() {
            map.entry(normalize_image(cols[1])).or_default().push(pid);
        }
    }
    map
}

/// 解析 `netstat -ano -p tcp` 全量输出：PID → LISTENING 本地端口。纯函数便于测试。
#[allow(dead_code)] // 同上
fn parse_netstat_snapshot(text: &str) -> HashMap<u32, Vec<u16>> {
    let mut map: HashMap<u32, Vec<u16>> = HashMap::new();
    for line in text.lines() {
        if !line.contains("LISTENING") {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 5 {
            continue;
        }
        let port = cols[1]
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse::<u16>().ok());
        if let (Some(port), Ok(pid)) = (port, cols[4].parse::<u32>()) {
            map.entry(pid).or_default().push(port);
        }
    }
    map
}

#[cfg(not(target_os = "windows"))]
impl Default for ProcSnapshot {
    fn default() -> Self {
        Self::capture()
    }
}

impl ProcSnapshot {
    #[cfg(target_os = "windows")]
    pub fn capture() -> Self {
        // 一次全量进程快照 + 一次全量 LISTENING TCP 表（Rust API 直查，
        // 原 tasklist/netstat 文本解析的输出格式随 Windows 版本漂移问题根除）
        let image_pids = crate::win_api::all_image_pids()
            .into_iter()
            .map(|(name, pids)| (normalize_image(&name), pids))
            .collect();
        let pid_ports = crate::win_api::all_pid_ports();
        Self {
            image_pids,
            pid_ports,
            cmdline: std::sync::OnceLock::new(),
        }
    }

    #[cfg(not(target_os = "windows"))]
    pub fn capture() -> Self {
        Self {}
    }

    /// 按运行器特征取 PID：先镜像名精确匹配（归一化后含/不含 .exe 等价），
    /// 未命中且允许兜底再按命令行子串匹配（Erlang 系 beam.smp / Java jar 的唯一通道）。
    /// 匹配语义与 [`process_pids`] / [`process_pids_image_only`] 一致，仅数据来源换为快照。
    pub fn pids_for(&self, name: &str, allow_cli_fallback: bool) -> Vec<u32> {
        if name.trim().is_empty() {
            return vec![];
        }
        #[cfg(target_os = "windows")]
        {
            let key = normalize_image(name);
            let mut pids = self.image_pids.get(&key).cloned().unwrap_or_default();
            if pids.is_empty() && allow_cli_fallback {
                // 命令行兜底改为内存子串匹配：与 PowerShell -like 同为不区分大小写，
                // 且排除自身 PID（查询结果的幽灵 PID 会把「未运行」误判成「在运行」）
                let token = name.trim().to_lowercase();
                let self_pid = std::process::id();
                pids = self
                    .commandline_map()
                    .iter()
                    .filter(|(pid, cmd)| **pid != self_pid && cmd.to_lowercase().contains(&token))
                    .map(|(pid, _)| *pid)
                    .collect();
            }
            pids.sort_unstable();
            pids.dedup();
            pids
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = self;
            process_pids_inner(name, allow_cli_fallback)
        }
    }

    /// 反查 PID 集合正在 LISTEN 的本地端口（去重升序）。
    pub fn ports_of(&self, pids: &[u32]) -> Vec<u16> {
        if pids.is_empty() {
            return vec![];
        }
        #[cfg(target_os = "windows")]
        {
            let mut ports: Vec<u16> = pids
                .iter()
                .filter_map(|p| self.pid_ports.get(p))
                .flatten()
                .copied()
                .collect();
            ports.sort_unstable();
            ports.dedup();
            ports
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = self;
            listening_ports(pids)
        }
    }

    /// Windows 全量命令行映射（懒加载，并发调用只初始化一次）。
    /// 纯 Rust 实现：逐进程读 PEB → ProcessParameters → CommandLine
    /// （Win32 内存 API），不再 spawn powershell（原方案启动秒级且偶发挂起，
    /// 还依赖系统自带的 PowerShell）。
    #[cfg(target_os = "windows")]
    fn commandline_map(&self) -> &HashMap<u32, String> {
        self.cmdline.get_or_init(|| {
            let mut map = HashMap::new();
            for pid in crate::win_api::all_pids() {
                if let Some(cl) = read_process_command_line(pid) {
                    map.insert(pid, cl);
                }
            }
            map
        })
    }
}

// NtQueryInformationProcess(ProcessBasicInformation)：拿目标进程 PEB 地址。
// windows-sys 不导出 ntdll，此处按 ABI 手动声明（内核态稳定接口，跨版本不变）。
#[cfg(target_os = "windows")]
#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process_handle: isize,
        process_information_class: u32,
        process_information: *mut core::ffi::c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

/// PROCESS_BASIC_INFORMATION（x64 布局，48 字节）。
#[cfg(target_os = "windows")]
#[repr(C)]
struct ProcessBasicInformation {
    exit_status: i32,
    _pad: u32,
    peb_base_address: usize,
    affinity_mask: usize,
    base_priority: i32,
    _pad2: u32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

/// UNICODE_STRING（x64 16 字节）。
#[cfg(target_os = "windows")]
#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    _pad: u32,
    buffer: usize,
}

/// 读单个进程的完整命令行（失败返回 None，绝不 panic——
/// 受保护进程/权限不足/进程已退出都走这里）。
/// 链路：OpenProcess(QUERY|VM_READ) → NtQueryInformationProcess → PEB+0x20
/// 拿 ProcessParameters → +0x70 拿 CommandLine → ReadProcessMemory 读串。
#[cfg(target_os = "windows")]
fn read_process_command_line(pid: u32) -> Option<String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenProcess;
    const PROCESS_VM_READ: u32 = 0x0010;
    const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid);
        if h == 0 {
            return None;
        }
        let mut pbi = std::mem::MaybeUninit::<ProcessBasicInformation>::zeroed();
        let status = NtQueryInformationProcess(
            h,
            0, // ProcessBasicInformation
            pbi.as_mut_ptr() as *mut _,
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            std::ptr::null_mut(),
        );
        if status != 0 {
            CloseHandle(h);
            return None;
        }
        let pbi = pbi.assume_init();
        // PEB.ProcessParameters（x64 偏移 0x20）
        let mut params_addr: usize = 0;
        let mut read: usize = 0;
        if windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            h,
            (pbi.peb_base_address + 0x20) as *const _,
            &mut params_addr as *mut _ as *mut _,
            std::mem::size_of::<usize>(),
            &mut read,
        ) == 0
            || read < std::mem::size_of::<usize>()
            || params_addr == 0
        {
            CloseHandle(h);
            return None;
        }
        // RTL_USER_PROCESS_PARAMETERS.CommandLine（x64 偏移 0x70）
        let mut us = std::mem::MaybeUninit::<UnicodeString>::zeroed();
        if windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            h,
            (params_addr + 0x70) as *const _,
            us.as_mut_ptr() as *mut _,
            std::mem::size_of::<UnicodeString>(),
            &mut read,
        ) == 0
            || read < std::mem::size_of::<UnicodeString>()
        {
            CloseHandle(h);
            return None;
        }
        let us = us.assume_init();
        if us.length == 0 || us.buffer == 0 {
            CloseHandle(h);
            return Some(String::new());
        }
        let chars = us.length as usize / 2;
        let mut buf = vec![0u16; chars];
        let ok = windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory(
            h,
            us.buffer as *const _,
            buf.as_mut_ptr() as *mut _,
            us.length as usize,
            &mut read,
        );
        CloseHandle(h);
        if ok == 0 {
            return None;
        }
        buf.truncate(read / 2);
        String::from_utf16(&buf).ok()
    }
}

/// 按进程特征匹配 PID 的统一入口（快照数据源在 Windows 上为全量采集，Unix 为 pgrep）。
///
/// `allow_cli_fallback`：镜像名未命中时是否按命令行子串兜底。
/// 无端口的桌面客户端（TauriApp）必须传 false：命令行兜底是全进程子串匹配——
/// 查询自身的命令行里就带着目标名，且 Windows 部署机上任何命令行含该名字的
/// 进程（如打开过项目目录的 IDE）都会误命中，导致「没安装/没运行」被误报成
/// 「检测到在运行」（2026-10-14 Windows 实测踩坑）。
/// Unix：pgrep -f 按命令行匹配进程（镜像名/命令行之分在 Unix 不存在，
/// pgrep 本身就是命令行匹配）。快照在 Unix 上不做预采集——pgrep 单次
/// 查询毫秒级，按名即时调用即可；Windows 才需要全量快照摊薄子进程开销。
#[cfg(not(target_os = "windows"))]
fn process_pids_inner(name: &str, allow_cli_fallback: bool) -> Vec<u32> {
    let _ = allow_cli_fallback;
    if name.trim().is_empty() {
        return vec![];
    }
    let pids: Vec<u32> = Command::new("pgrep")
        .args(["-f", name])
        .stderr(Stdio::null())
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .filter_map(|t| t.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    filter_tool_noise(pids)
}

/// 进程匹配后剔除「工具噪音」PID。
///
/// IDE / agent 宿主（Trae、WorkBuddy、CodeBuddy、Cursor…）的命令行里嵌着全部项目路径，
/// 按命令行匹配进程名时会误命中——例如把 WorkBuddy 自己监听的端口归给某个服务。
/// 规则：可执行名是常见 shell、Electron 容器或含 IDE/Helper 标识的剔除；
/// `ps` 不可用时保守保留（只过滤确认是噪音的，宁多勿错杀真实服务）。
#[cfg(not(target_os = "windows"))]
fn filter_tool_noise(pids: Vec<u32>) -> Vec<u32> {
    if pids.is_empty() {
        return pids;
    }
    let list = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let Ok(out) = Command::new("ps")
        .args(["-o", "pid=,comm=", "-p", &list])
        .stderr(Stdio::null())
        .output()
    else {
        return pids;
    };
    let mut comms: HashMap<u32, String> = HashMap::new();
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        let mut parts = l.splitn(2, char::is_whitespace);
        if let (Some(p), Some(c)) = (parts.next(), parts.next()) {
            if let Ok(pid) = p.trim().parse::<u32>() {
                comms.insert(pid, c.trim().to_string());
            }
        }
    }
    pids.into_iter()
        .filter(|p| match comms.get(p) {
            Some(c) => !is_tool_noise(c),
            None => true, // 查不到可执行名的保守保留
        })
        .collect()
}

/// 可执行名是否属于工具噪音（shell / GUI 容器 / IDE·agent 宿主）。
#[cfg(not(target_os = "windows"))]
fn is_tool_noise(comm: &str) -> bool {
    let base = comm.rsplit('/').next().unwrap_or(comm);
    const SHELLS: [&str; 6] = ["zsh", "bash", "sh", "fish", "pwsh", "powershell"];
    if SHELLS.contains(&base) || base == "Electron" {
        return true;
    }
    // macOS comm 可能被截断（MAXCOMLEN），故用包含匹配且只匹配噪音侧
    [
        "Helper",
        "Trae",
        "CodeBuddy",
        "WorkBuddy",
        "Cursor",
        "LanguageServer",
    ]
    .iter()
    .any(|k| base.contains(k))
}

/// 反查给定 PID 集合正在 LISTEN 的本地端口（去重升序）。Unix 专用：
/// Windows 走 [`ProcSnapshot`] 的全量 netstat 快照（`ports_of`），不再逐服务调用。
///
/// 「服务实际监听什么端口就检测什么端口」的实现：`lsof -nP -iTCP -sTCP:LISTEN -a -p <pids>`。
/// Best-effort：lsof 不可用（如部分 Linux）时返回空，调用方自行回退。
#[cfg(not(target_os = "windows"))]
pub fn listening_ports(pids: &[u32]) -> Vec<u16> {
    if pids.is_empty() {
        return vec![];
    }
    let pid_list = pids
        .iter()
        .map(|p| p.to_string())
        .collect::<Vec<_>>()
        .join(",");
    // +c0：不截断 COMMAND 列，供解析层做工具噪音过滤
    // （pid 级过滤依赖 ps，ps 不可用的环境下这里是最后一道防线）。
    Command::new("lsof")
        .args(["-nP", "+c0", "-iTCP", "-sTCP:LISTEN", "-a", "-p", &pid_list])
        .stderr(Stdio::null())
        .output()
        .map(|o| parse_lsof_ports(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

/// 解析 `lsof -iTCP -sTCP:LISTEN` 输出，提取 NAME 列（如 `*:4200`、`127.0.0.1:48085`、
/// `[::1]:4200`）中的端口，去重升序。纯函数便于测试。
///
/// 行尾可能带 `(LISTEN)` 后缀，因此从右往左找第一个「冒号后是数字」的 token。
/// COMMAND 列（首列）命中工具噪音（shell / Electron 容器 / IDE·agent 宿主）的行
/// 整行丢弃——pid 级过滤（`filter_tool_noise`）依赖 `ps`，ps 不可用时由这里兜底，
/// 避免 WorkBuddy/Trae 这类命令行嵌项目路径的宿主进程把自家端口反查给服务。
///
/// 仅非 Windows 平台编译：本函数只被 `listening_ports` 的非 Windows 分支调用，
/// 且其内部依赖同为非 Windows 专属的 `is_tool_noise`（漏加 cfg 曾导致
/// Windows CI E0425：cannot find function `is_tool_noise`）。
#[cfg(not(target_os = "windows"))]
fn parse_lsof_ports(text: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = text
        .lines()
        .skip(1) // 跳过表头 COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME
        .filter(|l| {
            l.split_whitespace()
                .next()
                .map(|cmd| !is_tool_noise(cmd))
                .unwrap_or(false)
        })
        .filter_map(|l| {
            l.split_whitespace()
                .rev()
                .find_map(|t| t.rsplit_once(':')?.1.parse().ok())
        })
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// 子进程工作目录强制锚定 install_dir——**不允许继承平台自身 cwd**。
///
/// edge-conductor 二进制不解析 `--config` 参数，config.toml 与全部 SQLite
/// 数据库路径都按进程 cwd 相对解析（`get_project_root() == current_dir()`）。
/// 旧逻辑「install_dir 不存在就不设置 cwd」会让进程继承平台 cwd，加载到错误
/// 的 config（白名单对不上 → 初始化口令验证失败）且 SQLite 按错位路径打开
/// （code 14 unable to open database file）——2026-11-13 platform-spawn.log
/// 初始化失败的根因。
///
/// 目录不存在时先创建；创建失败才降级为不设置（避免 spawn 直接失败），
/// 并落 debug 日志留痕。
fn apply_cwd(command: &mut Command, install_dir: &str) {
    if install_dir.trim().is_empty() {
        return;
    }
    let path = std::path::Path::new(install_dir);
    if !path.is_dir() {
        if let Err(e) = std::fs::create_dir_all(path) {
            crate::debug_log::entry(
                PROC_SCOPE,
                "WARN",
                "apply_cwd",
                "mkdir_failed",
                &format!("install_dir={install_dir} 创建失败：{e}，子进程将继承平台 cwd（存在配置/数据路径错位风险）"),
            );
            return;
        }
    }
    command.current_dir(path);
}

/// 按平台选择 shell 并以分离方式启动命令（start 统一走 [`spawn_detached_logged`]，
/// 本函数保留给不需要输出捕获的调用方）。
#[allow(dead_code)]
fn spawn_detached(cwd: &str, cmd: &str) -> std::io::Result<Child> {
    let mut command = if cfg!(target_os = "windows") {
        // 去 shell 化：run_cmd 全部是「程序 + 参数」（registry 无 shell 元字符），
        // 直接 CreateProcess——原 `cmd /C` 依赖系统命令解释器（换环境易出问题）
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let (prog, rest) = super::env_repair::install::split_program_args(cmd);
            let mut c = Command::new(prog);
            if !rest.is_empty() {
                c.raw_arg(rest);
            }
            c.creation_flags(CREATE_NO_WINDOW);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            unreachable!()
        }
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    apply_cwd(&mut command, cwd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // 让被拉起的 shell 自成进程组（pgid == 其自身 pid）。stop 时用
        // `kill -KILL -<pgid>` 才能把 shell 及其孙进程（java/nginx 等）一锅端，
        // 否则只能杀 shell、java 变孤儿继续占用端口（P1-3）。
        command.process_group(0);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// 按平台选择解释器并以分离方式启动命令，stdout/stderr 走管道返回
///（由调用方的 drain 线程抽干进内存环，见 [`drain_spawn_output`]）。
/// Windows 上直接 CreateProcess（no-shell），隐藏控制台窗口。
fn spawn_detached_captured(cwd: &str, cmd: &str) -> std::io::Result<Child> {
    // logs 目录兜底创建（服务自身日志要写这里）
    let _ = std::fs::create_dir_all(std::path::Path::new(cwd).join("logs"));
    let mut command = if cfg!(target_os = "windows") {
        // 去 shell 化：直接 CreateProcess（同 spawn_detached）
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let (prog, rest) = super::env_repair::install::split_program_args(cmd);
            let mut c = Command::new(prog);
            if !rest.is_empty() {
                c.raw_arg(rest);
            }
            c.creation_flags(CREATE_NO_WINDOW);
            c
        }
        #[cfg(not(target_os = "windows"))]
        {
            unreachable!()
        }
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    apply_cwd(&mut command, cwd);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// 按平台选择解释器并以分离方式启动命令，stdout/stderr 合并写入 `log_path`。
/// Windows 上**保留 cmd /C**：本函数只服务 build_cmd（mvn/pnpm 等本身是
/// .cmd 批处理，CreateProcess 无法直接执行）；服务启动（run_cmd 链路）已
/// 全部走 no-shell 的 [`spawn_detached_logged`]。
fn spawn_to_log(cwd: &str, cmd: &str, log_path: &str) -> std::io::Result<Child> {
    if let Some(parent) = std::path::Path::new(log_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = File::create(log_path)?;
    let stderr = file.try_clone()?;
    let mut command = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            // 同 spawn_detached：隐藏控制台窗口，避免每次启停弹黑框
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            c.creation_flags(CREATE_NO_WINDOW);
        }
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", cmd]);
        c
    };
    apply_cwd(&mut command, cwd);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(stderr))
        .spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tasklist 全量 CSV 解析：镜像名归一化（大小写/.exe 折叠为同一键），
    /// 同名多实例 PID 全收。这是 Windows「进程是事实来源」的第一步，纯函数可跨平台测。
    #[test]
    fn parse_tasklist_csv_normalizes_and_groups() {
        let sample = concat!(
            "\"Image Name\",\"PID\",\"Session Name\",\"Session#\",\"Mem Usage\"\r\n",
            "\"java.exe\",\"35668\",\"Services\",\"0\",\"12,345 K\"\r\n",
            "\"JAVA.EXE\",\"35669\",\"Console\",\"1\",\"30,000 K\"\r\n",
            "\"mysqld\",\"812\",\"Services\",\"0\",\"99,999 K\"\r\n",
            "INFO: No tasks are running which match the specified criteria.\r\n",
        );
        let map = parse_tasklist_csv(sample);
        assert_eq!(
            map.get("java"),
            Some(&vec![35668, 35669]),
            "大小写/.exe 差异必须折叠为同一镜像键，PID 全保留"
        );
        assert_eq!(map.get("mysqld"), Some(&vec![812]));
        assert!(
            !map.contains_key("java.exe"),
            "归一化后不得出现带 .exe 的键"
        );
        // 非数据行（INFO 提示/表头）不得产生假 PID
        assert_eq!(map.len(), 2);
    }

    /// 镜像名归一化：含/不含 .exe 等价——快照下「各试一次」的旧逻辑自动覆盖。
    #[test]
    fn normalize_image_folds_exe_suffix_and_case() {
        assert_eq!(normalize_image("Java.EXE"), normalize_image("java"));
        assert_eq!(normalize_image(" edgecd-daemon.exe "), "edgecd-daemon");
        assert_eq!(normalize_image("minio"), "minio");
    }

    /// netstat 全量解析：只收 LISTENING 行、按 PID 分组、多端口去重前的原始列表。
    #[test]
    fn parse_netstat_snapshot_groups_by_pid() {
        let sample = concat!(
            "\r\n",
            "Active Connections\r\n",
            "\r\n",
            "  Proto  Local Address          Foreign Address        State           PID\r\n",
            "  TCP    0.0.0.0:48085          0.0.0.0:0              LISTENING       35668\r\n",
            "  TCP    127.0.0.1:48085        0.0.0.0:0              LISTENING       35668\r\n",
            "  TCP    0.0.0.0:3306           0.0.0.0:0              LISTENING       812\r\n",
            "  TCP    10.0.0.2:52114         20.1.2.3:443           ESTABLISHED     999\r\n",
            "  UDP    0.0.0.0:5353           *:*                                    1000\r\n",
        );
        let map = parse_netstat_snapshot(sample);
        assert_eq!(
            map.get(&35668),
            Some(&vec![48085, 48085]),
            "同一 PID 的多条 LISTEN 行全收（ports_of 层负责去重）"
        );
        assert_eq!(map.get(&812), Some(&vec![3306]));
        // ESTABLISHED / UDP 行不得混入
        assert!(!map.contains_key(&999));
        assert!(!map.contains_key(&1000));
    }

    // lsof 输出解析仅存在于非 Windows 编译路径，测试同步加 cfg
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn parse_lsof_ports_extracts_listening_ports() {
        let sample = "COMMAND   PID  USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME\n\
                      java    35668  lc   100u  IPv6 0xabc      0t0  TCP *:48085 (LISTEN)\n\
                      node    67613  lc   101u  IPv6 0xdef      0t0  TCP [::1]:4200 (LISTEN)\n\
                      edgecd  88147  lc   102u  IPv4 0x123      0t0  TCP 127.0.0.1:8084 (LISTEN)\n\
                      edgecd  88147  lc   103u  IPv4 0x124      0t0  TCP 127.0.0.1:8084 (LISTEN)\n";
        assert_eq!(parse_lsof_ports(sample), vec![4200, 8084, 48085]);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn parse_lsof_ports_ignores_header_and_empty() {
        let expected: Vec<u16> = vec![];
        assert_eq!(
            parse_lsof_ports("COMMAND PID USER FD TYPE DEVICE SIZE/OFF NODE NAME\n"),
            expected
        );
        assert_eq!(parse_lsof_ports(""), expected);
    }

    /// 工具噪音进程（Electron 宿主 / shell，命令行嵌项目路径被 pgrep 误命中）
    /// 的 LISTEN 行必须在解析层被整行丢弃——ps 不可用时这是唯一防线。
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn parse_lsof_ports_drops_tool_noise_rows() {
        let sample = "COMMAND   PID  USER   FD   TYPE             DEVICE SIZE/OFF NODE NAME\n\
                      Electron 75875 lc   22u  IPv4 0xb02      0t0  TCP 127.0.0.1:50052 (LISTEN)\n\
                      zsh      26878 lc   23u  IPv4 0xb03      0t0  TCP 127.0.0.1:52792 (LISTEN)\n\
                      node     28040 lc   24u  IPv6 0xb04      0t0  TCP *:80 (LISTEN)\n";
        assert_eq!(parse_lsof_ports(sample), vec![80]);
    }

    /// 保活的抑制/候选语义：从未拉起 → 不是候选；在跑 → 不是候选；
    /// 显式 stop → 抑制且不是候选；显式 start 解除抑制；进程退出 → 成为候选。
    #[cfg(unix)]
    #[test]
    fn keepalive_suppression_and_candidates() {
        use std::time::Duration;

        let pm = ProcManager::new();
        let ids = || pm.keepalive_candidates();
        // 平台从未拉起过：不是候选（看门狗不接管外部服务）
        assert!(!ids().iter().any(|id| id == "svc-test"));

        pm.start("svc-test", "/tmp", "sleep 30").unwrap();
        assert!(pm.is_running("svc-test"));
        assert!(!ids().iter().any(|id| id == "svc-test"));

        // 显式 stop：进程被杀 + 进入抑制名单
        pm.stop("svc-test").unwrap();
        assert!(pm.is_suppressed("svc-test"));
        assert!(!pm.is_running("svc-test"));
        assert!(!ids().iter().any(|id| id == "svc-test"));

        // 显式 start 解除抑制
        pm.start("svc-test", "/tmp", "sleep 30").unwrap();
        assert!(!pm.is_suppressed("svc-test"));

        // 换一个立即退出的进程：退出后应重新成为候选（保活该重启它）
        pm.start("svc-exit", "/tmp", "true").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(ids().iter().any(|id| id == "svc-exit"));

        pm.stop("svc-test").unwrap();
        pm.stop("svc-exit").unwrap();
    }
}
