use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;

pub const DEFAULT_BASE: &str = "https://cdn.kisslucky.com:9527";

#[derive(Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_base")]
    pub base_url: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub os_version: String,
    #[serde(default)]
    pub last_line: Option<u64>,
    #[serde(default)]
    pub last_link_key: Option<String>,
    #[serde(default)]
    pub kernel_path: Option<String>,
    #[serde(default)]
    pub mix_port: Option<u16>,
    /// 上次退出时是否处于连接状态（用于 daemon 重启后自动重连）
    #[serde(default)]
    pub was_connected: bool,
    /// 上次使用的分流模式（smart/global）
    #[serde(default)]
    pub last_mode: Option<String>,
    /// 额外的本机直连域名（后缀匹配，含子域名，不走代理）
    #[serde(default)]
    pub direct_domains: Vec<String>,
    /// 手工指定的代理域名（后缀匹配，强制走代理）
    #[serde(default)]
    pub proxy_domains: Vec<String>,
    /// 是否启用公开分流规则库（先用 `veee rules update` 下载）
    #[serde(default = "default_true")]
    pub rules_enabled: bool,
    /// 是否让后台服务自动更新公开规则库
    #[serde(default = "default_true")]
    pub rules_auto_update: bool,
    /// 每天自动更新的本地时间（HH:MM）
    #[serde(default = "default_update_at")]
    pub rules_update_at: String,
    /// 规则库更新成功后是否自动重连使新规则立即生效
    #[serde(default = "default_true")]
    pub rules_auto_apply: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            token: String::new(),
            base_url: default_base(),
            device_id: String::new(),
            model: String::new(),
            os_version: String::new(),
            last_line: None,
            last_link_key: None,
            kernel_path: None,
            mix_port: None,
            was_connected: false,
            last_mode: None,
            direct_domains: Vec::new(),
            proxy_domains: Vec::new(),
            rules_enabled: true,
            rules_auto_update: true,
            rules_update_at: default_update_at(),
            rules_auto_apply: true,
        }
    }
}

fn default_base() -> String {
    DEFAULT_BASE.to_string()
}

fn default_true() -> bool {
    true
}

fn default_update_at() -> String {
    "00:00".to_string()
}

impl Config {
    pub fn path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("veee-cli")
            .join("config.json")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        if !path.exists() {
            let mut cfg = Self::default();
            cfg.fill_identity();
            return Ok(cfg);
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("读取配置失败: {}", path.display()))?;
        let mut cfg: Config =
            serde_json::from_str(&text).with_context(|| "配置文件格式错误")?;
        cfg.fill_identity();
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let text = serde_json::to_string_pretty(self)?;
        // 先写临时文件再原子替换，避免 daemon 并发读取时读到写了一半的文件
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, text)
            .with_context(|| format!("写入配置失败: {}", tmp.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &path)
            .with_context(|| format!("替换配置失败: {}", path.display()))?;
        Ok(())
    }

    /// 补齐设备指纹字段（与官方客户端一致）
    pub fn fill_identity(&mut self) {
        if self.device_id.is_empty() {
            self.device_id = detect_device_id();
        }
        if self.model.is_empty() {
            self.model = sysctl("hw.model").unwrap_or_else(|| "Mac".into());
        }
        if self.os_version.is_empty() {
            self.os_version = sw_vers().unwrap_or_else(|| "0".into());
        }
        if self.base_url.is_empty() {
            self.base_url = default_base();
        }
    }
}

/// 官方客户端 macId = "m" + IOPlatformUUID（去掉横线，小写）
#[cfg(target_os = "linux")]
fn platform_uuid() -> Option<String> {
    for p in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(text) = std::fs::read_to_string(p) {
            let id: String = text
                .trim()
                .chars()
                .filter(|c| c.is_ascii_hexdigit())
                .collect::<String>()
                .to_lowercase();
            if id.len() >= 32 {
                return Some(id[..32].to_string());
            }
        }
    }
    None
}

#[cfg(windows)]
fn platform_uuid() -> Option<String> {
    let out = Command::new("reg")
        .args(["query", r"HKLM\SOFTWARE\Microsoft\Cryptography", "/v", "MachineGuid"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    for line in s.lines() {
        if line.contains("MachineGuid") {
            let val = line.split_whitespace().last()?;
            let id: String = val
                .chars()
                .filter(|c| c.is_ascii_hexdigit())
                .collect::<String>()
                .to_lowercase();
            if id.len() >= 32 {
                return Some(id[..32].to_string());
            }
        }
    }
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn platform_uuid() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn platform_uuid() -> Option<String> {
    None
}

pub fn detect_device_id() -> String {
    #[cfg(target_os = "macos")]
    if let Ok(out) = Command::new("ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
    {
        let s = String::from_utf8_lossy(&out.stdout);
        for line in s.lines() {
            if line.contains("IOPlatformUUID") {
                let parts: Vec<&str> = line.split('"').collect();
                if parts.len() >= 4 {
                    let uuid = parts[3].replace('-', "").to_lowercase();
                    if uuid.len() == 32 {
                        return format!("m{uuid}");
                    }
                }
            }
        }
    }
    if let Some(uuid) = platform_uuid() {
        return format!("m{uuid}");
    }
    // fallback：主机名哈希（极少走到）
    let host = hostname();
    let digest = md5_hex(host.as_bytes());
    format!("m{digest}")
}

pub fn hostname() -> String {
    Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into())
}

fn sysctl(key: &str) -> Option<String> {
    Command::new("sysctl")
        .args(["-n", key])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn sw_vers() -> Option<String> {
    Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// 极简 md5（仅用于兜底设备 ID）
fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
        5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6,
        10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;
    let mut msg = input.to_vec();
    let bit_len = (msg.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    for chunk in msg.chunks(64) {
        let mut m = [0u32; 16];
        for (i, w) in chunk.chunks(4).enumerate() {
            m[i] = u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                a.wrapping_add(f)
                    .wrapping_add(K[i])
                    .wrapping_add(m[g])
                    .rotate_left(S[i]),
            );
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = Vec::with_capacity(16);
    for v in [a0, b0, c0, d0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.iter().map(|b| format!("{b:02x}")).collect()
}
