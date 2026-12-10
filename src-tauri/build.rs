//! Windows 构建：嵌入 requireAdministrator 清单。
//!
//! 应用整体以管理员运行（启动时一次 UAC）——之后服务注册/启停、目录清理、
//! 安装器执行全部在本进程内以 Rust API 完成（SCM/进程/文件），彻底摆脱
//! 「每次操作弹 UAC + cmd/powershell 提权脚本」的系统依赖链。
//! 非 Windows 目标不受影响（manifest 只嵌入 Windows 资源）。

/// 与 tauri-build 默认清单同构（Common-Controls v6 依赖 + DPI 感知），
/// 追加 requestedExecutionLevel=requireAdministrator。
#[cfg(windows)]
const APP_MANIFEST: &str = r#"
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="requireAdministrator" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>
</assembly>
"#;

fn main() {
    // 图标变化时触发重编译，让 tauri dev 自动重启应用（运行时 Dock 图标读的是这个目录）
    println!("cargo:rerun-if-changed=icons");
    #[cfg(windows)]
    {
        // 正确通道：WindowsAttributes::app_manifest（嵌 exe 的
        // requestedExecutionLevel）。注意 Attributes::app_manifest 是 ACL
        // 权限清单，与提权无关（CI 实测踩坑）。
        let windows = tauri_build::WindowsAttributes::new().app_manifest(APP_MANIFEST);
        tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
            .expect("failed to build tauri app with custom manifest");
    }
    #[cfg(not(windows))]
    tauri_build::build()
}
