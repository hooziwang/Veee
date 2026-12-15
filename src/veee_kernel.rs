//! 直连 Veee 自带内核（meng SDK）的后端。
//!
//! 与官方 Electron 主进程相同的通信方式：spawn `libs/ios/Veee`，通过 stdin/stdout
//! 交换 AES-256-CFB 加密的 JSON-RPC 报文（每行一条）。

use crate::api::Node;
use aes::Aes256;
use anyhow::{bail, Context, Result};
use base64::Engine;
use cfb_mode::cipher::{AsyncStreamCipher, KeyIvInit};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const KEY_B64: &str = "I9hAXhFLpuKfWcUTnSy3GNOCW1LQM5okvIbcLs8dXc5v";

#[derive(Serialize)]
struct Request<'a> {
    rid: u64,
    t: u64,
    cmd: &'a str,
    body: String,
}

#[derive(Deserialize, Debug)]
struct Response {
    rid: u64,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    body: Option<String>,
}

fn key_iv() -> ([u8; 32], [u8; 16]) {
    use md5::Digest as _;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(KEY_B64)
        .expect("内置密钥");
    let digest = sha2::Sha256::digest(&raw);
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    let md = md5::Md5::digest(&raw);
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&md);
    (key, iv)
}

fn encrypt(obj: &impl Serialize) -> Result<String> {
    let json = serde_json::to_vec(obj)?;
    let (key, iv) = key_iv();
    let mut buf = json;
    cfb_mode::Encryptor::<Aes256>::new(&key.into(), &iv.into()).encrypt(&mut buf);
    Ok(base64::engine::general_purpose::STANDARD.encode(buf))
}

fn decrypt(line: &str) -> Result<Response> {
    let mut buf = base64::engine::general_purpose::STANDARD
        .decode(line.trim().as_bytes())
        .context("内核响应 base64 解码失败")?;
    let (key, iv) = key_iv();
    cfb_mode::Decryptor::<Aes256>::new(&key.into(), &iv.into()).decrypt(&mut buf);
    serde_json::from_slice(&buf).context("内核响应 JSON 解析失败")
}

/// Veee 内核 connect 参数
pub struct ConnectOptions<'a> {
    pub node: &'a Node,
    pub global: bool,
    pub pac: Option<&'a crate::api::Pac>,
    pub api_host: &'a str,
    pub extra_direct: &'a [String],
    pub extra_proxy: &'a [String],
    pub rules: Option<&'a crate::rules::RuleData>,
    pub socks_port: u16,
    pub http_port: u16,
}

pub struct VeeeKernel {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    rid: u64,
    #[allow(dead_code)]
    pub bin: PathBuf,
}

impl VeeeKernel {
    pub async fn start(bin: &Path) -> Result<Self> {
        // 启动参数与官方客户端一致：`new Date("2021-08-12T00:00:00")` 的秒级时间戳
        // （北京时区下即 1628697600）。内核据此做完整性/授权校验。
        const LAUNCH_TS: &str = "1628697600";

        let mut child = Command::new(bin)
            .arg(LAUNCH_TS)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("启动 Veee 内核失败: {}", bin.display()))?;
        let stdin = child.stdin.take().context("无法获取内核 stdin")?;
        let stdout = BufReader::new(child.stdout.take().context("无法获取内核 stdout")?);
        Ok(Self {
            child,
            stdin,
            stdout,
            rid: 1,
            bin: bin.to_path_buf(),
        })
    }

    async fn call(&mut self, cmd: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
        self.call_with_timeout(cmd, body, Duration::from_secs(25)).await
    }

    async fn call_with_timeout(
        &mut self,
        cmd: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<serde_json::Value> {
        let rid = self.rid;
        self.rid += 1;
        let req = Request {
            rid,
            t: now_secs(),
            cmd,
            body: body.map(|b| b.to_string()).unwrap_or_default(),
        };
        let line = encrypt(&req)?;
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let mut buf = String::new();
            let n = tokio::time::timeout_at(deadline, self.stdout.read_line(&mut buf))
                .await
                .map_err(|_| anyhow::anyhow!("内核响应超时"))??;
            if n == 0 {
                bail!("内核已退出");
            }
            let line = buf.trim();
            if line.is_empty() || line.ends_with("started") {
                continue;
            }
            // 无法解析的行（如部分平台 connect 返回的 "null"、异步日志）直接跳过
            let resp = match decrypt(line) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if resp.rid != rid {
                continue;
            }
            if resp.status != 0 {
                bail!("内核返回错误 status={} body={:?}", resp.status, resp.body);
            }
            return Ok(match resp.body {
                Some(b) if !b.is_empty() => serde_json::from_str(&b).unwrap_or(serde_json::Value::String(b)),
                _ => serde_json::Value::Null,
            });
        }
    }

    pub async fn version(&mut self) -> Result<String> {
        let v = self.call("version", None).await?;
        Ok(v.get("version").and_then(|x| x.as_str()).unwrap_or("?").to_string())
    }

    pub async fn connect(&mut self, opts: ConnectOptions<'_>) -> Result<()> {
        let ConnectOptions {
            node,
            global,
            pac,
            api_host,
            extra_direct,
            extra_proxy,
            rules,
            socks_port,
            http_port,
        } = opts;
        let empty = crate::api::PacGroup::default();
        let (direct, proxy) = if global {
            (
                pac.map(|p| &p.global).unwrap_or(&empty),
                pac.map(|p| &p.proxy).unwrap_or(&empty),
            )
        } else {
            (
                pac.map(|p| &p.direct).unwrap_or(&empty),
                pac.map(|p| &p.proxy).unwrap_or(&empty),
            )
        };
        // 优先级：手工直连 > 手工代理 > API 域名 / 服务端规则 > 公开规则库。
        // 内核在同一域名同时命中直连和代理列表时优先直连，因此要让手工代理
        // 覆盖公共直连规则，必须在提交前把被手工代理命中的直连条目剔除。
        use std::collections::HashSet;
        let manual_direct: HashSet<String> = extra_direct
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        let manual_proxy: HashSet<String> = extra_proxy
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        fn covered_by(d: &str, set: &HashSet<String>) -> bool {
            if set.contains(d) {
                return true;
            }
            let mut rest = d;
            while let Some((_, r)) = rest.split_once('.') {
                if set.contains(r) {
                    return true;
                }
                rest = r;
            }
            false
        }
        // 手工代理域名会屏蔽所有覆盖它的直连后缀（包括公共直连库里的父域，
        // 如手工代理 myip.ipip.net 会屏蔽公共直连规则 ipip.net）；
        // 但手工直连域名优先级最高，被手工直连覆盖的代理域名不屏蔽。
        let mut blocked_direct: HashSet<String> = HashSet::new();
        for p in &manual_proxy {
            if covered_by(p, &manual_direct) {
                continue;
            }
            let mut rest = p.as_str();
            loop {
                blocked_direct.insert(rest.to_string());
                match rest.split_once('.') {
                    Some((_, r)) => rest = r,
                    None => break,
                }
            }
        }

        // 拼接规则时直接借用字符串，避免每次 connect 克隆十几万条域名
        let mut direct_parts: Vec<&str> = Vec::new();
        direct_parts.extend(
            extra_direct
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.as_str()),
        );
        if !api_host.is_empty() {
            direct_parts.push(api_host);
        }
        for d in direct.suffix.iter() {
            if blocked_direct.contains(d) && !covered_by(d, &manual_direct) {
                continue;
            }
            direct_parts.push(d.as_str());
        }
        if let Some(r) = rules {
            for d in &r.direct_domains {
                if blocked_direct.contains(d) && !covered_by(d, &manual_direct) {
                    continue;
                }
                direct_parts.push(d.as_str());
            }
        }
        let direct_domains = direct_parts.join(",");

        let mut proxy_parts: Vec<&str> = Vec::new();
        proxy_parts.extend(
            extra_proxy
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.as_str()),
        );
        for d in proxy.suffix.iter() {
            if covered_by(d, &manual_direct) {
                continue;
            }
            proxy_parts.push(d.as_str());
        }
        if let Some(r) = rules {
            for d in &r.proxy_domains {
                if covered_by(d, &manual_direct) {
                    continue;
                }
                proxy_parts.push(d.as_str());
            }
        }
        let proxy_domains = proxy_parts.join(",");

        let mut direct_ip_parts: Vec<&str> = Vec::new();
        direct_ip_parts.extend(direct.ip.iter().map(|s| s.as_str()));
        if let Some(r) = rules {
            direct_ip_parts.extend(r.direct_ips.iter().map(|s| s.as_str()));
        }
        let direct_ips = direct_ip_parts.join(",");

        let mut proxy_ip_parts: Vec<&str> = Vec::new();
        proxy_ip_parts.extend(proxy.ip.iter().map(|s| s.as_str()));
        if let Some(r) = rules {
            proxy_ip_parts.extend(r.proxy_ips.iter().map(|s| s.as_str()));
        }
        let proxy_ips = proxy_ip_parts.join(",");

        let body = serde_json::json!({
            "type": node.proto,
            "address": node.server(),
            "domain": node.domain,
            "port": node.server_port(),
            "userId": node.password,
            "security": node.method,
            "global": global,
            "alterId": 4,
            "path": if node.path.is_empty() { "/download".to_string() } else { node.path.clone() },
            "insecure": node.insecure,
            "dnsServers": "8.8.8.8",
            "directDomains": direct_domains,
            "directIPs": direct_ips,
            "proxyDomains": proxy_domains,
            "proxyIPs": proxy_ips,
            "localSocksPort": socks_port,
            "localHttpPort": http_port,
            "reverse": false,
            "DirectKeywords": direct.keyword.join(","),
            "ProxyKeywords": proxy.keyword.join(",")
        });
        // 发送 connect 但不等待其响应：部分平台（如 M2 + Rosetta）内核会返回
        // 无法解析的 "null"，真实连接结果以 status 为准。
        let rid = self.rid;
        self.rid += 1;
        let req = Request {
            rid,
            t: now_secs(),
            cmd: "connect",
            body: body.to_string(),
        };
        let line = encrypt(&req)?;
        self.stdin.write_all(line.as_bytes()).await?;
        self.stdin.write_all(b"\n").await?;
        self.stdin.flush().await?;

        // 轮询 status 直到就绪（最多 12 秒）
        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        loop {
            if let Ok(v) = self
                .call_with_timeout("status", None, Duration::from_secs(2))
                .await {
                let st = v.get("status").and_then(|x| x.as_i64()).unwrap_or(-1);
                if st == 1 {
                    return Ok(());
                }
            }
            if tokio::time::Instant::now() > deadline {
                bail!("内核连接超时（status 未就绪）");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// 内核进程是否存活
    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub async fn status(&mut self) -> Result<i64> {
        let v = self.call("status", None).await?;
        Ok(v.get("status").and_then(|x| x.as_i64()).unwrap_or(-1))
    }

    pub async fn stop(&mut self) {
        let _ = self.call("disconnect", None).await;
        let _ = self.child.start_kill();
        let _ = self.child.wait().await;
    }
}

impl Drop for VeeeKernel {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 查找 Veee 内核二进制
pub fn find_veee_kernel(explicit: Option<&str>) -> Result<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(e) = explicit {
        candidates.push(PathBuf::from(e));
    }
    if let Ok(e) = std::env::var("VEEE_KERNEL_BIN") {
        candidates.push(PathBuf::from(e));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/share/veee-cli/Veee"));
    }

    let app_kernel = PathBuf::from("/Applications/Veee.app/Contents/Resources/libs/ios/Veee");
    let lib_kernel = PathBuf::from("/Library/Application Support/Veee/libs/ios/Veee");

    // 找到有效内核文件（排除把 CLI 自身误认成内核）
    let is_kernel = |p: &PathBuf| -> bool {
        p.is_file()
            && std::fs::metadata(p)
                .map(|m| m.len() > 10 * 1024 * 1024)
                .unwrap_or(false)
    };

    for c in &candidates {
        if is_kernel(c) {
            return Ok(c.clone());
        }
    }

    // 首次使用时把官方内核安装到用户目录，之后即使卸载 Veee.app 也能用
    if let Some(home) = dirs::home_dir() {
        let dest = home.join(".local/share/veee-cli/Veee");
        for src in [&app_kernel, &lib_kernel] {
            if is_kernel(src) {
                if let Some(dir) = dest.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                // 内核需要同目录的 geoip.dat / geosite.dat
                if let Some(src_dir) = src.parent() {
                    for res in ["geoip.dat", "geosite.dat"] {
                        let from = src_dir.join(res);
                        let to = dest.parent().map(|d| d.join(res));
                        if from.is_file()
                            && let Some(to) = to
                                && !to.is_file() {
                                    let _ = std::fs::copy(&from, &to);
                                }
                    }
                }
                if std::fs::copy(src, &dest).is_ok() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &dest,
                            std::fs::Permissions::from_mode(0o755),
                        );
                    }
                    eprintln!("已安装 Veee 内核到 {}", dest.display());
                    return Ok(dest);
                }
                return Ok(src.clone());
            }
        }
    }

    bail!(
        "找不到 Veee 内核二进制。可用 --veee-kernel 指定，或把 Veee.app 中的 \
         Contents/Resources/libs/ios/Veee 复制到 ~/.local/share/veee-cli/Veee"
    )
}
