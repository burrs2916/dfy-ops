//! 统一的子进程命令构造：Windows 上一律 CREATE_NO_WINDOW。
//!
//! 检测/安装链路要调系统命令（tasklist/netstat/sc/java -version 等，查服务
//! 与进程是 OS 职责），但不带该标志时每次执行都会弹出黑色控制台窗口——
//! 全平台 70+ 处调用点收口到这里，杜绝漏改一处就闪一次黑窗。

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

/// std 子进程命令（读输出型探测/安装/卸载调用统一走这里）。
pub fn std_cmd(program: &str) -> std::process::Command {
    // mut 仅 Windows 分支需要（creation_flags），其余目标 unused_mut
    #[allow(unused_mut)]
    let mut c = std::process::Command::new(program);
    #[cfg(target_os = "windows")]
    c.creation_flags(0x0800_0000);
    c
}

/// tokio 异步子进程命令（异步任务里的子进程调用走这里）。
/// 调用点均在 Windows 分支（安装器执行），非 Windows 目标不产生调用。
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn tokio_cmd(program: &str) -> tokio::process::Command {
    #[allow(unused_mut)]
    let mut c = tokio::process::Command::new(program);
    #[cfg(target_os = "windows")]
    c.creation_flags(0x0800_0000);
    c
}
