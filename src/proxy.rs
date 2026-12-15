//! macOS 系统代理的自动设置与清理。
//!
//! `networksetup` 修改代理不需要 root（普通用户即可），因此这里直接调用它，
//! 对所有网络服务设置/清除 HTTP、HTTPS、SOCKS 代理。
//! 通过 RAII（Drop）保证正常退出时恢复；进程被信号终止时由 main 里的
//! 信号处理兜底。

use anyhow::{bail, Context, Result};
use std::process::Command;

pub struct SystemProxy {
    http_port: u16,
    socks_port: u16,
}

fn run(args: &[&str]) -> bool {
    Command::new("networksetup")
        .args(args)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 列出所有网络服务（去掉表头和以 * 开头的禁用项）
fn network_services() -> Vec<String> {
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

impl SystemProxy {
    /// 设置系统代理；失败会返回错误（调用方决定是否忽略）
    pub fn set(http_port: u16, socks_port: u16) -> Result<Self> {
        apply(http_port, socks_port)?;
        Ok(Self { http_port, socks_port })
    }

    pub fn clear(&mut self) {
        for svc in network_services() {
            let _ = run(&["-setwebproxystate", &svc, "off"]);
            let _ = run(&["-setsecurewebproxystate", &svc, "off"]);
            let _ = run(&["-setsocksfirewallproxystate", &svc, "off"]);
        }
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

/// 对所有网络服务应用代理（不持有 RAII）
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

/// 当前系统代理是否指向指定端口（用于检测被外部重置）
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

/// 救援命令：强制关闭所有网络服务的代理（进程被强杀后残留时使用）
pub fn clear_all() -> Result<()> {
    let services = network_services();
    for svc in &services {
        let _ = run(&["-setwebproxystate", svc, "off"]);
        let _ = run(&["-setsecurewebproxystate", svc, "off"]);
        let _ = run(&["-setsocksfirewallproxystate", svc, "off"]);
    }
    println!("已关闭所有网络服务的系统代理（{n} 个服务）", n = services.len());
    Ok(())
}

/// 检查是否有代理残留（指向本地但端口无人监听）
pub fn detect_stale() -> Option<u16> {
    let out = Command::new("networksetup")
        .args(["-getwebproxy", "Wi-Fi"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let enabled = text.lines().any(|l| l.trim() == "Enabled: Yes");
    let port = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("Port: "))
        .and_then(|p| p.parse::<u16>().ok());
    if enabled {
        port
    } else {
        None
    }
}

/// 等待 Ctrl+C / SIGTERM / SIGHUP
pub async fn wait_for_exit() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        let mut hup = signal(SignalKind::hangup()).ok();
        let mut int = signal(SignalKind::interrupt()).ok();
        let fut_term = async {
            if let Some(s) = term.as_mut() {
                s.recv().await;
            } else {
                std::future::pending::<()>().await
            }
        };
        let fut_hup = async {
            if let Some(s) = hup.as_mut() {
                s.recv().await;
            } else {
                std::future::pending::<()>().await
            }
        };
        let fut_int = async {
            if let Some(s) = int.as_mut() {
                s.recv().await;
            } else {
                std::future::pending::<()>().await
            }
        };
        tokio::select! {
            _ = fut_int => {},
            _ = fut_term => {},
            _ = fut_hup => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
