use crate::api::Node;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::{Child, Command};

pub struct Kernel {
    child: Child,
    #[allow(dead_code)]
    pub config_path: PathBuf,
    pub work_dir: PathBuf,
}

/// 查找 mihomo 内核
pub fn find_kernel(explicit: Option<&str>, configured: Option<&str>) -> Result<PathBuf> {
    let candidates: Vec<Option<String>> = vec![
        explicit.map(|s| s.to_string()),
        configured.map(|s| s.to_string()),
        std::env::var("VEEE_KERNEL").ok(),
        which("mihomo"),
        dirs::home_dir().map(|h| h.join(".local/bin/mihomo").display().to_string()),
        Some("/opt/homebrew/bin/mihomo".into()),
        Some("/usr/local/bin/mihomo".into()),
        Some("/tmp/proxy-test/mihomo-darwin-arm64-v1.19.34".into()),
    ];
    for c in candidates.into_iter().flatten() {
        let p = PathBuf::from(&c);
        if p.is_file() {
            return Ok(p);
        }
        if let Some(found) = which(&c) {
            return Ok(PathBuf::from(found));
        }
    }
    bail!(
        "找不到 mihomo 内核。请安装（brew install mihomo）或用 --kernel 指定路径，\
         也可设置环境变量 VEEE_KERNEL"
    )
}

fn which(name: &str) -> Option<String> {
    if name.contains('/') {
        return None;
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let p = dir.join(name);
            p.is_file().then(|| p.display().to_string())
        })
    })
}

/// 生成 mihomo 配置（YAML）
pub fn build_config(node: &Node, port: u16, pac: Option<&crate::api::Pac>, global: bool) -> String {
    let server = node.server();
    let sport = node.server_port();
    let host = if node.domain.is_empty() {
        String::new()
    } else {
        node.domain.clone()
    };
    let path = if node.path.is_empty() {
        "/".to_string()
    } else {
        node.path.clone()
    };
    let mut ws_headers = String::new();
    if !host.is_empty() {
        ws_headers = format!("      headers:\n        Host: {host}\n");
    }
    let tls_lines = if host.is_empty() {
        "    tls: true\n".to_string()
    } else {
        format!("    tls: true\n    servername: {host}\n")
    };
    let skip_verify = if node.insecure {
        "    skip-cert-verify: true\n"
    } else {
        ""
    };
    // Veee 内核的 ClientHello 只带 http/1.1；nginx 的 h2 不支持 WebSocket 升级
    let alpn = "    alpn:\n      - http/1.1\n";

    let (mode, rules) = if global {
        ("rule".to_string(), "  - MATCH,PROXY\n".to_string())
    } else if let Some(pac) = pac {
        let mut r = String::new();
        let push = |r: &mut String, group: &crate::api::PacGroup, action: &str| {
            for s in &group.suffix {
                r.push_str(&format!("  - DOMAIN-SUFFIX,{s},{action}\n"));
            }
            for k in &group.keyword {
                r.push_str(&format!("  - DOMAIN-KEYWORD,{k},{action}\n"));
            }
            for ip in &group.ip {
                r.push_str(&format!("  - IP-CIDR,{ip},{action},no-resolve\n"));
            }
        };
        push(&mut r, &pac.reject, "REJECT");
        // 直连优先，其余走代理
        push(&mut r, &pac.direct, "DIRECT");
        push(&mut r, &pac.proxy, "PROXY");
        r.push_str("  - MATCH,PROXY\n");
        ("rule".to_string(), r)
    } else {
        ("rule".to_string(), "  - MATCH,PROXY\n".to_string())
    };

    let rules_section = if rules.is_empty() {
        String::new()
    } else {
        format!("rules:\n{rules}")
    };

    // 目前观测到的节点均为 VMess over WebSocket（alterId 默认 4）
    format!(
        r#"mixed-port: {port}
allow-lan: false
mode: {mode}
log-level: debug
ipv6: false
proxies:
  - name: veee
    type: vmess
    server: {server}
    port: {sport}
    uuid: {uuid}
    alterId: 0
    cipher: auto
{tls_lines}{skip_verify}{alpn}    network: ws
    ws-opts:
      path: {path}
{ws_headers}    udp: true
proxy-groups:
  - name: PROXY
    type: select
    proxies: [veee]
{rules_section}"#,
        port = port,
        mode = mode,
        server = server,
        sport = sport,
        uuid = node.password,
        tls_lines = tls_lines,
        skip_verify = skip_verify,
        alpn = alpn,
        path = path,
        ws_headers = ws_headers,
        rules_section = rules_section,
    )
}

impl Kernel {
    pub async fn start(kernel: &Path, config: &str, port: u16) -> Result<Self> {
        let work_dir = std::env::temp_dir().join(format!("veee-cli-{}", std::process::id()));
        std::fs::create_dir_all(&work_dir)?;
        let config_path = work_dir.join("config.yaml");
        std::fs::write(&config_path, config)?;

        let log_path = work_dir.join("kernel.log");
        let log = std::fs::File::create(&log_path)?;
        let log2 = log.try_clone()?;
        let child = Command::new(kernel)
            .arg("-f")
            .arg(&config_path)
            .arg("-d")
            .arg(&work_dir)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log2)
            .spawn()
            .with_context(|| format!("启动内核失败: {}", kernel.display()))?;

        let mut k = Kernel { child, config_path, work_dir };
        k.wait_ready(port, Duration::from_secs(8)).await?;
        Ok(k)
    }

    async fn wait_ready(&mut self, port: u16, timeout: Duration) -> Result<()> {
        let started = std::time::Instant::now();
        loop {
            if let Some(status) = self.child.try_wait()? {
                let log = std::fs::read_to_string(self.work_dir.join("kernel.log"))
                    .unwrap_or_default();
                bail!("内核提前退出（{status}）:\n{}", tail(&log, 20));
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                return Ok(());
            }
            if started.elapsed() > timeout {
                let log = std::fs::read_to_string(self.work_dir.join("kernel.log"))
                    .unwrap_or_default();
                bail!("内核端口 {port} 未就绪:\n{}", tail(&log, 20));
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    pub async fn stop(&mut self) {
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }

    #[allow(dead_code)]
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = std::fs::remove_dir_all(&self.work_dir);
    }
}

fn tail(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}
