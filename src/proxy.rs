//! 系统代理的自动设置与清理（跨平台）。
//!
//! - macOS：`networksetup` 设置所有网络服务的 HTTP/HTTPS/SOCKS 代理
//! - Windows：修改当前用户 WinINet 代理注册表并通知刷新
//! - Linux：没有统一的全局系统代理设置，只提供本地代理端口（使用环境变量）

use anyhow::Result;

pub struct SystemProxy {
    http_port: u16,
    socks_port: u16,
}

impl SystemProxy {
    /// 设置系统代理；失败会返回错误（调用方决定是否忽略）
    pub fn set(http_port: u16, socks_port: u16) -> Result<Self> {
        apply(http_port, socks_port)?;
        Ok(Self { http_port, socks_port })
    }

    pub fn clear(&mut self) {
        clear_impl(self.http_port, self.socks_port);
        let _ = (&self.http_port, &self.socks_port);
    }

    pub fn info(&self) -> (u16, u16) {
        (self.http_port, self.socks_port)
    }
}

impl Drop for SystemProxy {
    fn drop(&mut self) {
        self.clear();
    }
}

/// 应用系统代理（不持有 RAII）
pub fn apply(http_port: u16, socks_port: u16) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::apply(http_port, socks_port)
    }
    #[cfg(windows)]
    {
        windows::apply(http_port, socks_port)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (http_port, socks_port);
        Ok(())
    }
}

fn clear_impl(http_port: u16, socks_port: u16) {
    #[cfg(target_os = "macos")]
    {
        let _ = (http_port, socks_port);
        macos::clear();
    }
    #[cfg(windows)]
    {
        let _ = (http_port, socks_port);
        windows::clear();
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = (http_port, socks_port);
    }
}

/// 当前系统代理是否指向指定端口（用于检测被外部重置）
pub fn is_active(http_port: u16) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_active(http_port)
    }
    #[cfg(windows)]
    {
        windows::is_active(http_port)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = http_port;
        true
    }
}

/// 救援命令：强制关闭系统代理（进程被强杀后残留时使用）
pub fn clear_all() -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::clear();
        let n = macos::network_services().len();
        println!("已关闭所有网络服务的系统代理（{n} 个服务）");
        Ok(())
    }
    #[cfg(windows)]
    {
        windows::clear();
        println!("已关闭 Windows 系统代理");
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        println!("当前系统没有全局系统代理设置（请使用 HTTP_PROXY/HTTPS_PROXY/ALL_PROXY 或 -x 127.0.0.1:17890）");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use anyhow::{bail, Result};
    use std::process::Command;

    fn run(args: &[&str]) -> bool {
        Command::new("networksetup")
            .args(args)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// 列出所有网络服务（去掉表头和以 * 开头的禁用项）
    pub fn network_services() -> Vec<String> {
        let out = match Command::new("networksetup").arg("-listallnetworkservices").output() {
            Ok(o) if o.status.success() => o,
            _ => return Vec::new(),
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .skip(1)
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('*'))
            .collect()
    }

    pub fn apply(http_port: u16, socks_port: u16) -> Result<()> {
        let services = network_services();
        if services.is_empty() {
            bail!("没有找到可用的网络服务");
        }
        let hp = http_port.to_string();
        let sp = socks_port.to_string();
        let mut ok = 0usize;
        for svc in &services {
            let a = run(&["-setwebproxy", svc, "127.0.0.1", &hp]);
            let b = run(&["-setsecurewebproxy", svc, "127.0.0.1", &hp]);
            let c = run(&["-setsocksfirewallproxy", svc, "127.0.0.1", &sp]);
            // HTTP 和 HTTPS 代理都必须设置成功才算该服务生效（SOCKS 作为附加项）
            if a && b {
                ok += 1;
            } else if a || b || c {
                eprintln!(
                    "[proxy] 警告：网络服务 {svc} 的 HTTP/HTTPS 代理未全部设置成功（http={a}, https={b}, socks={c}）"
                );
            }
        }
        if ok == 0 {
            bail!("设置系统代理失败（所有网络服务都没有生效）");
        }
        Ok(())
    }

    pub fn clear() {
        for svc in network_services() {
            let _ = run(&["-setwebproxystate", &svc, "off"]);
            let _ = run(&["-setsecurewebproxystate", &svc, "off"]);
            let _ = run(&["-setsocksfirewallproxystate", &svc, "off"]);
        }
    }

    pub fn is_active(http_port: u16) -> bool {
        let out = match Command::new("scutil").arg("--proxy").output() {
            Ok(o) => o,
            Err(_) => return false,
        };
        let text = String::from_utf8_lossy(&out.stdout);
        let enabled = text
            .lines()
            .any(|l| l.trim() == "HTTPEnable : 1");
        let port_ok = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("HTTPPort : "))
            .and_then(|p| p.trim().parse::<u16>().ok())
            == Some(http_port);
        enabled && port_ok
    }
}

#[cfg(windows)]
mod windows {
    use anyhow::{bail, Result};
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const REG_PATH: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn reg(args: &[&str]) -> Option<String> {
        let out = Command::new("reg")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    }

    fn reg_query(value: &str) -> Option<String> {
        let out = reg(&["query", REG_PATH, "/v", value])?;
        for line in out.lines() {
            let line = line.trim();
            if line.starts_with(value) {
                let mut parts = line.split_whitespace();
                let _ = parts.next();
                let _ = parts.next();
                return parts.next().map(|s| s.to_string());
            }
        }
        None
    }

    fn notify_wininet() {
        let script = r#"Add-Type -Namespace VeeeWin -Name WinInet -MemberDefinition '[DllImport("wininet.dll", SetLastError=true)] public static extern bool InternetSetOption(IntPtr hInternet, int dwOption, IntPtr lpBuffer, int dwBufferLength);' -ErrorAction SilentlyContinue; [VeeeWin.WinInet]::InternetSetOption([IntPtr]::Zero, 39, [IntPtr]::Zero, 0) | Out-Null; [VeeeWin.WinInet]::InternetSetOption([IntPtr]::Zero, 37, [IntPtr]::Zero, 0) | Out-Null"#;
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }

    pub fn apply(http_port: u16, socks_port: u16) -> Result<()> {
        let _ = socks_port;
        let server = format!("http=127.0.0.1:{http_port};https=127.0.0.1:{http_port}");
        let bypass = "<local>;localhost;127.0.0.1;*.local;*.ts.net;proxy.litestargamer.com;100.112.112.87";
        let ok1 = reg(&["add", REG_PATH, "/v", "ProxyServer", "/t", "REG_SZ", "/d", &server, "/f"]).is_some();
        let ok2 = reg(&["add", REG_PATH, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "1", "/f"]).is_some();
        let _ = reg(&["add", REG_PATH, "/v", "ProxyOverride", "/t", "REG_SZ", "/d", bypass, "/f"]);
        if !ok1 || !ok2 {
            bail!("写入 Windows 系统代理注册表失败");
        }
        notify_wininet();
        Ok(())
    }

    pub fn clear() {
        let _ = reg(&["add", REG_PATH, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "0", "/f"]);
        notify_wininet();
    }

    pub fn is_active(http_port: u16) -> bool {
        let enabled = reg_query("ProxyEnable")
            .map(|v| v.trim() == "0x1")
            .unwrap_or(false);
        if !enabled {
            return false;
        }
        reg_query("ProxyServer")
            .map(|v| v.contains(&format!("127.0.0.1:{http_port}")))
            .unwrap_or(false)
    }
}
