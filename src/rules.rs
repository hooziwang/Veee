//! 公开分流规则库（默认使用 Loyalsoldier/clash-rules）。
//!
//! 规则源在 GitHub 上每日自动构建，包含：
//! - direct.txt    需要直连的域名
//! - proxy.txt     需要代理的域名
//! - gfw.txt       GFWList 域名
//! - private.txt   私有网络域名
//! - cncidr.txt    中国大陆 IPv4 网段
//! - lancidr.txt   局域网 IPv4 网段
//!
//! `veee rules update` 会把这些列表下载、解析并缓存到 rules.json；
//! 连接时 daemon 会将其合并进内核的 directDomains / proxyDomains /
//! directIPs / proxyIPs，而手工维护的 `veee direct` / `veee proxy`
//! 列表始终排在公共规则之前（优先级更高）。

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RAW_PREFIX: &str = "https://raw.githubusercontent.com/Loyalsoldier/clash-rules/release/";
const MIRROR_PREFIX: &str = "https://cdn.jsdelivr.net/gh/Loyalsoldier/clash-rules@release/";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    DirectDomain,
    ProxyDomain,
    DirectIp,
}

pub struct Source {
    pub name: &'static str,
    pub file: &'static str,
    pub kind: Kind,
}

pub const SOURCES: &[Source] = &[
    Source { name: "direct", file: "direct.txt", kind: Kind::DirectDomain },
    Source { name: "proxy", file: "proxy.txt", kind: Kind::ProxyDomain },
    Source { name: "gfw", file: "gfw.txt", kind: Kind::ProxyDomain },
    Source { name: "private", file: "private.txt", kind: Kind::DirectDomain },
    Source { name: "cncidr", file: "cncidr.txt", kind: Kind::DirectIp },
    Source { name: "lancidr", file: "lancidr.txt", kind: Kind::DirectIp },
];

/// 缓存的规则集合
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RuleData {
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub direct_domains: Vec<String>,
    #[serde(default)]
    pub proxy_domains: Vec<String>,
    #[serde(default)]
    pub direct_ips: Vec<String>,
    #[serde(default)]
    pub proxy_ips: Vec<String>,
    /// 各源解析出的原始条目数（用于 status 展示）
    #[serde(default)]
    pub raw_counts: BTreeMap<String, usize>,
}

pub fn cache_path() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|d| d.join("rules.json"))
        .unwrap_or_else(|| PathBuf::from("rules.json"))
}

/// 读取缓存的规则（不存在返回 None）
pub fn load() -> Result<Option<RuleData>> {
    let path = cache_path();
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("读取规则缓存失败: {}", path.display()))?;
    let data: RuleData = serde_json::from_str(&text).context("规则缓存格式错误")?;
    Ok(Some(data))
}

pub fn save(data: &RuleData) -> Result<()> {
    let path = cache_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string(data)?;
    // 先写临时文件再原子替换，避免另一个进程读到半截文件；
    // 临时文件名带 pid，避免并发写入时两个进程互相覆盖同一个临时文件
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, &text)
        .with_context(|| format!("写入规则缓存失败: {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("替换规则缓存失败: {}", path.display()))?;
    Ok(())
}

/// 轻量读取缓存的 updated_at（只读文件头部，避免自动更新检查每分钟反序列化整个 rules.json）
pub fn load_updated_at() -> u64 {
    let path = cache_path();
    let mut file = match std::fs::File::open(&path) {
        Ok(f) => f,
        Err(_) => return 0,
    };
    use std::io::Read;
    let mut buf = [0u8; 256];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return 0,
    };
    let head = String::from_utf8_lossy(&buf[..n]);
    const MARKER: &str = "\"updated_at\":";
    match head.find(MARKER) {
        Some(idx) => {
            let rest = &head[idx + MARKER.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        }
        None => load().ok().flatten().map(|r| r.updated_at).unwrap_or(0),
    }
}

/// 解析 "HH:MM" 格式的每日更新时间
pub fn parse_hhmm(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h < 24 && m < 60 {
        Some((h, m))
    } else {
        None
    }
}

/// 最近一次应执行的自动更新时刻（本地时间）：今天的时间点还没到则取昨天
pub fn last_scheduled_at(
    now: chrono::DateTime<chrono::Local>,
    h: u32,
    m: u32,
) -> chrono::DateTime<chrono::Local> {
    use chrono::{Duration as CDuration, Local, TimeZone};
    let date = now.date_naive();
    let today = date
        .and_hms_opt(h, m, 0)
        .and_then(|n| Local.from_local_datetime(&n).single());
    match today {
        Some(t) if t <= now => t,
        Some(t) => t - CDuration::days(1),
        None => now - CDuration::days(1),
    }
}

/// 下一次自动更新时刻（本地时间）
pub fn next_scheduled_at(
    now: chrono::DateTime<chrono::Local>,
    h: u32,
    m: u32,
) -> chrono::DateTime<chrono::Local> {
    last_scheduled_at(now, h, m) + chrono::Duration::days(1)
}

/// 下载并更新全部规则源；任一源失败时保留旧缓存不覆盖
pub async fn update() -> Result<RuleData> {
    let clients = build_clients().await?;
    if clients.is_empty() {
        bail!("无法创建网络客户端");
    }

    let mut set = tokio::task::JoinSet::new();
    for src in SOURCES {
        let clients = clients.clone();
        set.spawn(async move {
            let res = fetch_source(&clients, src.file).await;
            (src, res)
        });
    }

    let mut raw_counts = BTreeMap::new();
    let mut failed = Vec::new();
    let mut direct_domains = Vec::new();
    let mut proxy_domains = Vec::new();
    let mut direct_ips = Vec::new();

    while let Some(joined) = set.join_next().await {
        let (src, res) = joined.map_err(|e| anyhow!("规则下载任务异常: {e}"))?;
        match res {
            Ok(text) => {
                let entries = parse_entries(&text, src.kind);
                raw_counts.insert(src.name.to_string(), entries.len());
                match src.kind {
                    Kind::DirectDomain => direct_domains.extend(entries),
                    Kind::ProxyDomain => proxy_domains.extend(entries),
                    Kind::DirectIp => direct_ips.extend(entries),
                }
            }
            Err(e) => failed.push(format!("{}: {e:#}", src.name)),
        }
    }

    if !failed.is_empty() {
        bail!("部分规则源下载失败，已保留旧缓存：\n  {}", failed.join("\n  "));
    }

    // 直连优先：公共直连列表（含 private）覆盖到的域名，从代理列表中剔除
    let direct_domains = minimize(direct_domains);
    let direct_set: HashSet<String> = direct_domains.iter().cloned().collect();
    let proxy_domains: Vec<String> = proxy_domains
        .into_iter()
        .filter(|d| !covered_by(&direct_set, d))
        .collect();
    let proxy_domains = minimize(proxy_domains);

    // IP 网段去重（仅保留 IPv4；Veee 内核的规则参数面向 IPv4）
    let direct_ips = dedup(direct_ips);

    let data = RuleData {
        updated_at: now_secs(),
        direct_domains,
        proxy_domains,
        direct_ips,
        proxy_ips: Vec::new(),
        raw_counts,
    };
    save(&data)?;
    Ok(data)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn build_clients() -> Result<Vec<reqwest::Client>> {
    let mut out = Vec::new();
    let port = crate::config::Config::load()
        .ok()
        .and_then(|c| c.mix_port)
        .unwrap_or(17890);
    let mk = |proxy: Option<String>, no_proxy: bool| -> Result<reqwest::Client> {
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .user_agent(concat!("veee-cli/", env!("VEEE_VERSION")));
        if let Some(p) = proxy {
            b = b.proxy(reqwest::Proxy::all(p)?);
        }
        if no_proxy {
            b = b.no_proxy();
        }
        Ok(b.build()?)
    };
    // 1) 本地 veee 代理端口在监听时，显式走它（GitHub 需要代理）
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let reachable = matches!(
        tokio::time::timeout(
            Duration::from_millis(400),
            tokio::net::TcpStream::connect(addr)
        )
        .await,
        Ok(Ok(_))
    );
    let mut explicit_proxy = false;
    if reachable
        && let Ok(c) = mk(Some(format!("http://127.0.0.1:{port}")), false) {
            out.push(c);
            explicit_proxy = true;
        }
    // 2) 遵循环境变量 / 系统代理（已显式配置本地代理时跳过，避免重复尝试同一路径）
    if !explicit_proxy
        && let Ok(c) = mk(None, false) {
            out.push(c);
        }
    // 3) 直连（镜像站 cdn.jsdelivr.net 有时国内可直连）
    if let Ok(c) = mk(None, true) {
        out.push(c);
    }
    Ok(out)
}

async fn fetch_source(clients: &[reqwest::Client], file: &str) -> Result<String> {
    let urls = [
        format!("{RAW_PREFIX}{file}"),
        format!("{MIRROR_PREFIX}{file}"),
    ];
    let mut last_err: Option<String> = None;
    for url in &urls {
        for client in clients {
            match client.get(url).send().await {
                Ok(resp) => {
                    if resp.status().is_success() {
                        return resp.text().await.context("读取规则内容失败");
                    }
                    last_err = Some(format!("{url}: HTTP {}", resp.status()));
                }
                Err(e) => last_err = Some(format!("{url}: {e}")),
            }
        }
    }
    Err(anyhow!("{}", last_err.unwrap_or_else(|| "所有地址均失败".into())))
}

/// 解析 Clash rule-provider / 纯文本规则
fn parse_entries(text: &str, kind: Kind) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("payload:") {
            continue;
        }
        if let Some(rest) = line.strip_prefix("- ") {
            line = rest.trim();
        }
        let line = line.trim_matches(|c| c == '\'' || c == '"').trim();

        let value = if let Some(rest) = line
            .strip_prefix("DOMAIN-SUFFIX,")
            .or_else(|| line.strip_prefix("DOMAIN,"))
            .or_else(|| line.strip_prefix("IP-CIDR,"))
            .or_else(|| line.strip_prefix("IP-CIDR6,"))
        {
            rest.split(',').next().unwrap_or("").trim()
        } else if line.starts_with("DOMAIN-KEYWORD,")
            || line.starts_with("PROCESS-NAME,")
            || line.starts_with("PROCESS-PATH,")
            || line.starts_with("RULE-SET,")
        {
            continue;
        } else {
            line
        };

        match kind {
            Kind::DirectDomain | Kind::ProxyDomain => {
                if let Some(d) = normalize_domain(value) {
                    out.push(d);
                }
            }
            Kind::DirectIp => {
                if is_ipv4_cidr(value) {
                    out.push(value.to_string());
                }
            }
        }
    }
    out
}

/// 规范化并校验域名（小写、去掉 `+.` / `*.` / 前导点和尾部点，仅保留合法域名字符）
pub fn normalize_domain(raw: &str) -> Option<String> {
    let s = raw.trim().to_lowercase();
    let s = s.strip_prefix("+.").unwrap_or(&s);
    let s = s.strip_prefix("*.").unwrap_or(s);
    let s = s.strip_prefix('.').unwrap_or(s);
    let s = s.trim_end_matches('.');
    if s.is_empty() || s.len() > 253 {
        return None;
    }
    if !s.contains('.') || s.starts_with('.') || s.ends_with('.') || s.contains("..") {
        return None;
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_')
    {
        return None;
    }
    Some(s.to_string())
}

fn is_ipv4_cidr(s: &str) -> bool {
    let s = s.trim();
    if s.contains(':') {
        return false; // 跳过 IPv6
    }
    let (ip, prefix) = match s.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (s, None),
    };
    if ip.parse::<std::net::Ipv4Addr>().is_err() {
        return false;
    }
    match prefix {
        Some(p) => p.parse::<u8>().map(|v| v <= 32).unwrap_or(false),
        None => true,
    }
}

/// 去重 + 后缀最小化：若某域名已被更短的后缀覆盖则丢弃
fn minimize(domains: Vec<String>) -> Vec<String> {
    let set: HashSet<String> = domains.into_iter().collect();
    let mut list: Vec<String> = set.into_iter().collect();
    list.sort_by(|a, b| {
        a.matches('.').count().cmp(&b.matches('.').count())
            .then(a.len().cmp(&b.len()))
            .then(a.cmp(b))
    });
    let mut kept: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for d in list {
        let mut covered = false;
        if let Some((_, mut rest)) = d.split_once('.') {
            loop {
                if kept.contains(rest) {
                    covered = true;
                    break;
                }
                match rest.split_once('.') {
                    Some((_, r)) => rest = r,
                    None => break,
                }
            }
        }
        if !covered {
            kept.insert(d.clone());
            out.push(d);
        }
    }
    out.sort();
    out
}

fn covered_by(kept: &HashSet<String>, domain: &str) -> bool {
    if kept.contains(domain) {
        return true;
    }
    let mut rest = domain;
    while let Some((_, r)) = rest.split_once('.') {
        if kept.contains(r) {
            return true;
        }
        rest = r;
    }
    false
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for it in items {
        if seen.insert(it.clone()) {
            out.push(it);
        }
    }
    out
}

/// 供 daemon 连接时组合使用的规则集合
pub fn load_for_connect() -> Option<RuleData> {
    match load() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[rules] 读取规则缓存失败: {e:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Local, TimeZone};

    #[test]
    fn parse_hhmm_valid_and_invalid() {
        assert_eq!(parse_hhmm("00:00"), Some((0, 0)));
        assert_eq!(parse_hhmm("23:59"), Some((23, 59)));
        assert_eq!(parse_hhmm(" 9:05 "), Some((9, 5)));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("12:60"), None);
        assert_eq!(parse_hhmm("abc"), None);
        assert_eq!(parse_hhmm("00:00:00"), None);
    }

    #[test]
    fn scheduled_time_handles_cross_day_and_missed() {
        let now = Local.with_ymd_and_hms(2026, 12, 15, 15, 30, 0).unwrap();
        // 今天的时间点已过 → 取今天
        let sched = last_scheduled_at(now, 0, 0);
        assert_eq!(sched, Local.with_ymd_and_hms(2026, 12, 15, 0, 0, 0).unwrap());
        // 今天的时间点还没到 → 取昨天
        let sched_future = last_scheduled_at(now, 23, 0);
        assert_eq!(sched_future, Local.with_ymd_and_hms(2026, 12, 14, 23, 0, 0).unwrap());
        // 下一次更新是今天 23:00
        let next = next_scheduled_at(now, 23, 0);
        assert_eq!(next, Local.with_ymd_and_hms(2026, 12, 15, 23, 0, 0).unwrap());
    }

    #[test]
    fn normalize_domain_strips_prefixes_and_rejects_garbage() {
        assert_eq!(normalize_domain("+.Google.com").as_deref(), Some("google.com"));
        assert_eq!(normalize_domain("*.example.com.").as_deref(), Some("example.com"));
        assert_eq!(normalize_domain(".foo.cn").as_deref(), Some("foo.cn"));
        assert_eq!(normalize_domain("localhost"), None);
        assert_eq!(normalize_domain("bad domain.com"), None);
        assert_eq!(normalize_domain(""), None);
    }

    #[test]
    fn parse_entries_handles_clash_and_classical_formats() {
        let text = "payload:\n  - '+.Example.com'\n  - 'foo.cn'\n  - DOMAIN-SUFFIX,bar.com,PROXY\n  - DOMAIN-KEYWORD,ad\n  # comment\n";
        assert_eq!(
            parse_entries(text, Kind::DirectDomain),
            vec!["example.com", "foo.cn", "bar.com"]
        );
        let ips = "payload:\n  - '1.2.3.0/24'\n  - '2001:db8::/32'\n  - IP-CIDR,10.0.0.0/8,no-resolve\n  - not-an-ip\n";
        assert_eq!(parse_entries(ips, Kind::DirectIp), vec!["1.2.3.0/24", "10.0.0.0/8"]);
    }

    #[test]
    fn minimize_drops_covered_subdomains() {
        let out = minimize(vec![
            "a.example.com".into(),
            "example.com".into(),
            "b.example.com".into(),
            "other.org".into(),
        ]);
        assert_eq!(out, vec!["example.com", "other.org"]);
    }

    #[test]
    fn covered_by_matches_suffixes() {
        let set: HashSet<String> = ["example.com".to_string()].into_iter().collect();
        assert!(covered_by(&set, "a.b.example.com"));
        assert!(covered_by(&set, "example.com"));
        assert!(!covered_by(&set, "notexample.com"));
    }
}
