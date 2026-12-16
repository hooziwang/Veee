//! 本地代理引擎：不再依赖 Veee 官方闭源内核。
//!
//! 浏览器扩展的流程表明，`/Pac/linkStart` 会返回一个带 Basic 认证的
//! HTTPS 代理网关（domain + port + username + password）。本模块在本地
//! 实现 HTTP / SOCKS5 代理：根据分流规则决定直连目标，或通过 TLS 连接
//! 上游 HTTPS 代理并发送 CONNECT 隧道。

use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct UpstreamProxy {
    pub host: String,
    pub port: u16,
    /// 完整的 Proxy-Authorization 头值，如 "Basic base64(user:pass)"
    pub auth_header: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Direct,
    Proxy,
}

#[derive(Clone, Copy)]
pub struct Ipv4Cidr {
    net: u32,
    mask: u32,
}

impl Ipv4Cidr {
    fn parse(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let (ip_s, prefix_s) = s.split_once('/')?;
        let ip: Ipv4Addr = ip_s.parse().ok()?;
        let prefix: u32 = prefix_s.parse().ok()?;
        if prefix > 32 {
            return None;
        }
        let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
        Some(Self { net: u32::from(ip), mask })
    }

    fn contains(&self, ip: Ipv4Addr) -> bool {
        (u32::from(ip) & self.mask) == (self.net & self.mask)
    }
}

pub struct RouteRules {
    pub direct_domains: HashSet<String>,
    pub proxy_domains: HashSet<String>,
    pub direct_keywords: Vec<String>,
    pub proxy_keywords: Vec<String>,
    pub direct_ips: Vec<Ipv4Cidr>,
    pub proxy_ips: Vec<Ipv4Cidr>,
    pub default_proxy: bool,
}

impl RouteRules {
    fn match_suffix(set: &HashSet<String>, host: &str) -> bool {
        if set.contains(host) {
            return true;
        }
        let mut rest = host;
        while let Some((_, r)) = rest.split_once('.') {
            if set.contains(r) {
                return true;
            }
            rest = r;
        }
        false
    }

    fn match_domain(&self, host: &str) -> Option<Route> {
        if Self::match_suffix(&self.direct_domains, host) {
            return Some(Route::Direct);
        }
        if Self::match_suffix(&self.proxy_domains, host) {
            return Some(Route::Proxy);
        }
        if self
            .direct_keywords
            .iter()
            .any(|k| !k.is_empty() && host.contains(k.as_str()))
        {
            return Some(Route::Direct);
        }
        if self
            .proxy_keywords
            .iter()
            .any(|k| !k.is_empty() && host.contains(k.as_str()))
        {
            return Some(Route::Proxy);
        }
        None
    }

    pub async fn decide(&self, host: &str, port: u16) -> Route {
        let host = host.trim_end_matches('.').to_ascii_lowercase();

        // 目标是 IP 字面量
        match host.parse::<IpAddr>() {
            Ok(IpAddr::V4(v4)) => {
                if self.proxy_ips.iter().any(|c| c.contains(v4)) {
                    return Route::Proxy;
                }
                if self.direct_ips.iter().any(|c| c.contains(v4)) {
                    return Route::Direct;
                }
                return self.default_route();
            }
            Ok(IpAddr::V6(_)) => return self.default_route(),
            Err(_) => {}
        }

        if let Some(r) = self.match_domain(&host) {
            return r;
        }

        // 未命中域名规则时，按需解析域名匹配 IP CIDR 规则
        let need_resolve = if self.default_proxy {
            !self.direct_ips.is_empty()
        } else {
            !self.proxy_ips.is_empty()
        };
        if need_resolve
            && !host.is_empty()
            && let Ok(Ok(addrs)) = tokio::time::timeout(
                Duration::from_secs(3),
                tokio::net::lookup_host((host.as_str(), port)),
            )
            .await
        {
            let ips: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
            if self.default_proxy {
                if ips.iter().any(|ip| match ip {
                    IpAddr::V4(v4) => self.direct_ips.iter().any(|c| c.contains(*v4)),
                    IpAddr::V6(_) => false,
                }) {
                    return Route::Direct;
                }
            } else if ips.iter().any(|ip| match ip {
                IpAddr::V4(v4) => self.proxy_ips.iter().any(|c| c.contains(*v4)),
                IpAddr::V6(_) => false,
            }) {
                return Route::Proxy;
            }
        }

        self.default_route()
    }

    fn default_route(&self) -> Route {
        if self.default_proxy {
            Route::Proxy
        } else {
            Route::Direct
        }
    }
}

pub struct RuleInput<'a> {
    pub manual_direct: &'a [String],
    pub manual_proxy: &'a [String],
    pub api_host: &'a str,
    pub pac: Option<&'a crate::api::Pac>,
    pub global: bool,
    pub rules: Option<&'a crate::rules::RuleData>,
    pub pac_rule_domains: &'a [String],
}

fn norm_domain(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    let s = s.strip_prefix("+.").unwrap_or(&s);
    let s = s.strip_prefix("*.").unwrap_or(s);
    let s = s.strip_prefix('.').unwrap_or(s);
    s.trim_end_matches('.').to_string()
}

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

/// 按与官方内核参数相同的优先级组装路由规则：
/// 手工直连 > 手工代理 > API 域名/服务端规则 > 公开规则库
pub fn build_route_rules(inp: RuleInput<'_>) -> RouteRules {
    let manual_direct: HashSet<String> = inp
        .manual_direct
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| norm_domain(s))
        .filter(|s| !s.is_empty())
        .collect();
    let manual_proxy: HashSet<String> = inp
        .manual_proxy
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| norm_domain(s))
        .filter(|s| !s.is_empty())
        .collect();

    let empty = crate::api::PacGroup::default();
    let (direct_group, proxy_group) = if inp.global {
        (
            inp.pac.map(|p| &p.global).unwrap_or(&empty),
            inp.pac.map(|p| &p.proxy).unwrap_or(&empty),
        )
    } else {
        (
            inp.pac.map(|p| &p.direct).unwrap_or(&empty),
            inp.pac.map(|p| &p.proxy).unwrap_or(&empty),
        )
    };

    // 手工代理会屏蔽所有覆盖它的直连后缀（除非同时被手工直连覆盖）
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

    let mut direct_domains: HashSet<String> = HashSet::new();
    for d in &manual_direct {
        direct_domains.insert(d.clone());
    }
    if !inp.api_host.is_empty() {
        direct_domains.insert(norm_domain(inp.api_host));
    }
    for d in &direct_group.suffix {
        let nd = norm_domain(d);
        if nd.is_empty() {
            continue;
        }
        if blocked_direct.contains(&nd) && !covered_by(&nd, &manual_direct) {
            continue;
        }
        direct_domains.insert(nd);
    }
    if let Some(r) = inp.rules {
        for d in &r.direct_domains {
            let nd = norm_domain(d);
            if nd.is_empty() {
                continue;
            }
            if blocked_direct.contains(&nd) && !covered_by(&nd, &manual_direct) {
                continue;
            }
            direct_domains.insert(nd);
        }
    }

    let mut proxy_domains: HashSet<String> = HashSet::new();
    for d in &manual_proxy {
        proxy_domains.insert(d.clone());
    }
    for d in &proxy_group.suffix {
        let nd = norm_domain(d);
        if nd.is_empty() || covered_by(&nd, &manual_direct) {
            continue;
        }
        proxy_domains.insert(nd);
    }
    if let Some(r) = inp.rules {
        for d in &r.proxy_domains {
            let nd = norm_domain(d);
            if nd.is_empty() || covered_by(&nd, &manual_direct) {
                continue;
            }
            proxy_domains.insert(nd);
        }
    }
    for d in inp.pac_rule_domains {
        let nd = norm_domain(d);
        if nd.is_empty() || covered_by(&nd, &manual_direct) {
            continue;
        }
        proxy_domains.insert(nd);
    }

    let direct_keywords: Vec<String> = direct_group
        .keyword
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let proxy_keywords: Vec<String> = proxy_group
        .keyword
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut direct_ips: Vec<Ipv4Cidr> = Vec::new();
    for s in &direct_group.ip {
        if let Some(c) = Ipv4Cidr::parse(s) {
            direct_ips.push(c);
        }
    }
    let mut proxy_ips: Vec<Ipv4Cidr> = Vec::new();
    for s in &proxy_group.ip {
        if let Some(c) = Ipv4Cidr::parse(s) {
            proxy_ips.push(c);
        }
    }
    if let Some(r) = inp.rules {
        for s in &r.direct_ips {
            if let Some(c) = Ipv4Cidr::parse(s) {
                direct_ips.push(c);
            }
        }
        for s in &r.proxy_ips {
            if let Some(c) = Ipv4Cidr::parse(s) {
                proxy_ips.push(c);
            }
        }
    }

    RouteRules {
        direct_domains,
        proxy_domains,
        direct_keywords,
        proxy_keywords,
        direct_ips,
        proxy_ips,
        default_proxy: inp.global,
    }
}

// ---------- 本地代理服务 ----------

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

struct ProxyCtx {
    upstream: UpstreamProxy,
    rules: Arc<RouteRules>,
    tls: TlsConnector,
    http_port: u16,
    socks_port: u16,
}

impl ProxyCtx {
    /// 防止把请求转发到自己的监听端口，造成自我连接死循环
    fn is_self_target(&self, host: &str, port: u16) -> bool {
        if port != self.http_port && port != self.socks_port {
            return false;
        }
        let h = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
        if h == "localhost" || h.ends_with(".localhost") {
            return true;
        }
        h.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
    }
}

pub struct LocalProxyHandle {
    shutdown_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl LocalProxyHandle {
    pub fn is_alive(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

impl Drop for LocalProxyHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

fn build_tls_connector() -> Result<TlsConnector> {
    let mut roots = RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    let mut loaded = 0usize;
    for cert in native.certs {
        if roots.add(cert).is_ok() {
            loaded += 1;
        }
    }
    if loaded == 0 {
        bail!("无法加载系统根证书，无法建立上游代理的 TLS 连接");
    }
    const PROVIDER: &str = "aws_lc_rs";
    let _ = PROVIDER;
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS 配置初始化失败")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

pub async fn start(
    http_port: u16,
    socks_port: u16,
    upstream: UpstreamProxy,
    rules: RouteRules,
) -> Result<LocalProxyHandle> {
    let http_listener = TcpListener::bind(("127.0.0.1", http_port))
        .await
        .with_context(|| format!("无法监听本地 HTTP 代理端口 {http_port}"))?;
    let socks_listener = TcpListener::bind(("127.0.0.1", socks_port))
        .await
        .with_context(|| format!("无法监听本地 SOCKS5 代理端口 {socks_port}"))?;
    let tls = build_tls_connector()?;

    let (tx, mut rx) = watch::channel(false);
    let ctx = Arc::new(ProxyCtx {
        upstream,
        rules: Arc::new(rules),
        tls,
        http_port,
        socks_port,
    });

    let task = tokio::spawn(async move {
        let mut conns: JoinSet<()> = JoinSet::new();
        loop {
            tokio::select! {
                _ = rx.changed() => {
                    if *rx.borrow() {
                        break;
                    }
                }
                res = http_listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let c = ctx.clone();
                            conns.spawn(async move {
                                let _ = handle_http_conn(stream, c).await;
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                    }
                }
                res = socks_listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let c = ctx.clone();
                            conns.spawn(async move {
                                let _ = handle_socks_conn(stream, c).await;
                            });
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                    }
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
        conns.abort_all();
    });

    Ok(LocalProxyHandle { shutdown_tx: tx, task })
}

async fn open_tunnel(
    ctx: &ProxyCtx,
    host: &str,
    port: u16,
    route: Route,
) -> Result<Box<dyn AsyncStream>> {
    match route {
        Route::Direct => {
            if (port == ctx.http_port || port == ctx.socks_port)
                && let Ok(mut addrs) = tokio::net::lookup_host((host, port)).await
                && addrs.any(|a| a.ip().is_loopback())
            {
                bail!("拒绝连接本地代理端口");
            }
            let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
                .await
                .context("直连超时")?
                .with_context(|| format!("直连 {host}:{port} 失败"))?;
            let _ = tcp.set_nodelay(true);
            Ok(Box::new(tcp))
        }
        Route::Proxy => {
            let tcp = tokio::time::timeout(
                CONNECT_TIMEOUT,
                TcpStream::connect((ctx.upstream.host.as_str(), ctx.upstream.port)),
            )
            .await
            .context("连接上游代理超时")?
            .context("连接上游代理失败")?;
            let _ = tcp.set_nodelay(true);
            let sni = ServerName::try_from(ctx.upstream.host.clone())
                .map_err(|e| anyhow!("无效的上游代理域名: {e}"))?;
            let mut tls = tokio::time::timeout(CONNECT_TIMEOUT, ctx.tls.connect(sni, tcp))
                .await
                .context("上游代理 TLS 握手超时")?
                .context("上游代理 TLS 握手失败")?;
            let req = format!(
                "CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nProxy-Authorization: {}\r\n\r\n",
                ctx.upstream.auth_header
            );
            tls.write_all(req.as_bytes()).await?;
            tls.flush().await?;

            let mut resp = Vec::new();
            let mut b = [0u8; 1];
            loop {
                let n = tokio::time::timeout(CONNECT_TIMEOUT, tls.read(&mut b))
                    .await
                    .context("等待上游代理响应超时")??;
                if n == 0 {
                    bail!("上游代理提前关闭连接");
                }
                resp.push(b[0]);
                if resp.ends_with(b"\r\n\r\n") {
                    break;
                }
                if resp.len() > 16384 {
                    bail!("上游代理响应头过长");
                }
            }
            let first = String::from_utf8_lossy(
                resp.split(|&c| c == b'\r').next().unwrap_or(&[]),
            )
            .to_string();
            if !(first.starts_with("HTTP/1.1 200") || first.starts_with("HTTP/1.0 200")) {
                bail!("上游代理拒绝隧道 {}:{}: {}", host, port, first.trim());
            }
            Ok(Box::new(tls))
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

fn parse_host_port(s: &str, default_port: u16) -> (String, u16) {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('[')
        && let Some((h, tail)) = rest.split_once(']')
    {
        let port = tail
            .strip_prefix(':')
            .and_then(|p| p.parse().ok())
            .unwrap_or(default_port);
        return (h.to_string(), port);
    }
    match s.rsplit_once(':') {
        Some((h, p))
            if !h.contains(':')
                && !p.is_empty()
                && p.chars().all(|c| c.is_ascii_digit()) =>
        {
            (h.to_string(), p.parse().unwrap_or(default_port))
        }
        _ => (s.to_string(), default_port),
    }
}

async fn handle_http_conn(mut client: TcpStream, ctx: Arc<ProxyCtx>) -> Result<()> {
    let _ = client.set_nodelay(true);
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = tokio::time::timeout(Duration::from_secs(30), client.read(&mut tmp))
            .await
            .context("读取客户端请求超时")??;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    }

    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    if method.is_empty() || target.is_empty() {
        return Ok(());
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = parse_host_port(&target, 443);
        if ctx.is_self_target(&host, port) {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
        let route = ctx.rules.decide(&host, port).await;
        match open_tunnel(&ctx, &host, port, route).await {
            Ok(mut remote) => {
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await?;
                client.flush().await?;
                if buf.len() > header_end {
                    remote.write_all(&buf[header_end..]).await?;
                    remote.flush().await?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
            }
            Err(_) => {
                let _ = client
                    .write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
            }
        }
        return Ok(());
    }

    // 普通 HTTP 代理请求（absolute-form），统一通过 CONNECT 隧道转发为 origin-form
    let (host, port, path) = if let Some(rest) = target.strip_prefix("http://") {
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let (h, p) = parse_host_port(authority, 80);
        (h, p, path)
    } else if let Some(rest) = target.strip_prefix("https://") {
        // 非标准用法：按 CONNECT 处理目标域名
        let (authority, path) = match rest.split_once('/') {
            Some((a, p)) => (a, format!("/{p}")),
            None => (rest, "/".to_string()),
        };
        let (h, p) = parse_host_port(authority, 443);
        (h, p, path)
    } else {
        // origin-form：从 Host 头取目标
        let host_header = head
            .split("\r\n")
            .skip(1)
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.eq_ignore_ascii_case("host") {
                    Some(v.trim().to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        if host_header.is_empty() {
            let _ = client
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
        let (h, p) = parse_host_port(&host_header, 80);
        (h, p, target.clone())
    };

    // 重组请求头：origin-form + Connection: close，去掉 proxy-* 头
    let mut out_lines: Vec<String> = Vec::new();
    out_lines.push(format!("{method} {path} {version}"));
    for line in head.split("\r\n").skip(1) {
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-") || lower.starts_with("connection:") {
            continue;
        }
        out_lines.push(line.to_string());
    }
    out_lines.push("Connection: close".to_string());
    out_lines.push(String::new());
    out_lines.push(String::new());
    let out_head = out_lines.join("\r\n");

    if ctx.is_self_target(&host, port) {
        let _ = client
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return Ok(());
    }
    let route = ctx.rules.decide(&host, port).await;
    let mut remote = match open_tunnel(&ctx, &host, port, route).await {
        Ok(r) => r,
        Err(_) => {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
    };
    remote.write_all(out_head.as_bytes()).await?;
    if buf.len() > header_end {
        remote.write_all(&buf[header_end..]).await?;
    }
    remote.flush().await?;
    let _ = tokio::time::timeout(
        Duration::from_secs(300),
        tokio::io::copy_bidirectional(&mut client, &mut remote),
    )
    .await;
    Ok(())
}

async fn handle_socks_conn(mut client: TcpStream, ctx: Arc<ProxyCtx>) -> Result<()> {
    let _ = client.set_nodelay(true);
    let mut hdr = [0u8; 2];
    client.read_exact(&mut hdr).await?;
    if hdr[0] != 5 {
        return Ok(());
    }
    let nmethods = hdr[1] as usize;
    let mut methods = vec![0u8; nmethods];
    client.read_exact(&mut methods).await?;
    // 无认证
    client.write_all(&[5, 0]).await?;
    client.flush().await?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 5 {
        return Ok(());
    }
    let cmd = req[1];
    if cmd != 1 {
        let _ = client.write_all(&[5, 7, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        return Ok(());
    }
    let host = match req[3] {
        1 => {
            let mut a = [0u8; 4];
            client.read_exact(&mut a).await?;
            Ipv4Addr::from(a).to_string()
        }
        3 => {
            let mut l = [0u8; 1];
            client.read_exact(&mut l).await?;
            let mut d = vec![0u8; l[0] as usize];
            client.read_exact(&mut d).await?;
            String::from_utf8_lossy(&d).to_string()
        }
        4 => {
            let mut a = [0u8; 16];
            client.read_exact(&mut a).await?;
            std::net::Ipv6Addr::from(a).to_string()
        }
        _ => {
            let _ = client.write_all(&[5, 8, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            return Ok(());
        }
    };
    let mut pbuf = [0u8; 2];
    client.read_exact(&mut pbuf).await?;
    let port = u16::from_be_bytes(pbuf);

    if ctx.is_self_target(&host, port) {
        let _ = client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        return Ok(());
    }
    let route = ctx.rules.decide(&host, port).await;
    match open_tunnel(&ctx, &host, port, route).await {
        Ok(mut remote) => {
            client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
            client.flush().await?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut remote).await;
        }
        Err(_) => {
            let _ = client.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_rules_priority() {
        let rules = crate::rules::RuleData {
            direct_domains: vec!["ipip.net".to_string(), "qq.com".to_string()],
            proxy_domains: vec!["google.com".to_string()],
            direct_ips: vec!["1.0.0.0/24".to_string()],
            ..Default::default()
        };
        let manual_direct = vec!["qq.com".to_string()];
        let manual_proxy = vec!["myip.ipip.net".to_string()];
        let r = build_route_rules(RuleInput {
            manual_direct: &manual_direct,
            manual_proxy: &manual_proxy,
            api_host: "cdn.example.com",
            pac: None,
            global: true,
            rules: Some(&rules),
            pac_rule_domains: &[],
        });
        // 手工代理屏蔽覆盖它的公共直连父域 ipip.net
        assert!(!r.direct_domains.contains("ipip.net"));
        assert!(r.proxy_domains.contains("myip.ipip.net"));
        assert_eq!(r.match_domain("myip.ipip.net"), Some(Route::Proxy));
        // 手工直连保留且优先
        assert_eq!(r.match_domain("qq.com"), Some(Route::Direct));
        // api 域名直连
        assert_eq!(r.match_domain("cdn.example.com"), Some(Route::Direct));
        // 公共代理/直连规则生效
        assert_eq!(r.match_domain("www.google.com"), Some(Route::Proxy));
        assert_eq!(r.match_domain("foo.ipip.net"), None); // 若为默认代理则走代理
    }

    #[test]
    fn manual_direct_beats_manual_proxy() {
        let direct = vec!["ipip.net".to_string()];
        let proxy = vec!["myip.ipip.net".to_string()];
        let r = build_route_rules(RuleInput {
            manual_direct: &direct,
            manual_proxy: &proxy,
            api_host: "",
            pac: None,
            global: true,
            rules: None,
            pac_rule_domains: &[],
        });
        assert!(r.direct_domains.contains("ipip.net"));
        assert_eq!(r.match_domain("myip.ipip.net"), Some(Route::Direct));
    }

    #[test]
    fn cidr_matching() {
        let c = Ipv4Cidr::parse("1.2.3.0/24").unwrap();
        assert!(c.contains("1.2.3.4".parse().unwrap()));
        assert!(!c.contains("1.2.4.4".parse().unwrap()));
    }
}
