use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const OFFSET_PASS: &str = "veb,A37zKDfSjV\"6GnwoP}pYWOqR4I0M";
pub const CLIENT_VERSION: &str = "3.0.2";
pub const APP_ID: &str = "com.veee.mac";
pub const CHANNEL_ID: &str = "mac-official";

/// 还原客户端响应拦截器里的字符置换 + base64 解码
pub fn offset_decode(s: &str) -> Result<Vec<u8>> {
    let pass: Vec<char> = OFFSET_PASS.chars().collect();
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if let Some(u) = pass.iter().position(|&x| x == c) {
            if u % 2 == 0 {
                out.push(pass[u + 1]);
            } else {
                out.push(pass[u - 1]);
            }
        } else {
            out.push(c);
        }
    }
    let engine = base64::engine::general_purpose::STANDARD;
    engine.decode(out.as_bytes()).context("响应解码失败")
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Envelope {
    pub code: i64,
    #[serde(default)]
    pub bean: Option<Value>,
    #[serde(default)]
    pub msg: Option<Value>,
    #[serde(default)]
    pub logout: Option<bool>,
    #[serde(default)]
    pub time: Option<i64>,
}

impl Envelope {
    pub fn error_message(&self) -> String {
        let raw = self
            .msg
            .as_ref()
            .and_then(|m| m.get("cn").or_else(|| m.get("en")))
            .and_then(|v| v.as_str())
            .unwrap_or("(未知错误)");
        let engine = base64::engine::general_purpose::STANDARD;
        engine
            .decode(raw.as_bytes())
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_else(|| raw.to_string())
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct LineName {
    #[serde(default)]
    pub cn: String,
    #[serde(default)]
    pub en: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Line {
    pub id: u64,
    #[serde(default)]
    pub name: LineName,
    #[serde(rename = "type", default)]
    pub line_type: i64,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub auto: bool,
    #[serde(default)]
    pub recommend: bool,
    #[serde(rename = "SVip", default)]
    pub svip: bool,
}

impl Line {
    pub fn display_name(&self) -> String {
        if !self.name.cn.is_empty() {
            self.name.cn.clone()
        } else if !self.name.en.is_empty() {
            self.name.en.clone()
        } else {
            format!("#{}", self.id)
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Node {
    #[serde(rename = "type")]
    pub proto: i64,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub key: i64,
    #[serde(default)]
    pub relay_id: i64,
    #[serde(default)]
    pub relay_ip: String,
    #[serde(default)]
    pub relay_port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub insecure: bool,
    #[serde(rename = "linkKey", default)]
    pub link_key: String,
    #[serde(rename = "linkSchema", default)]
    pub link_schema: String,
}

impl Node {
    /// 实际连接地址（有 relay 时用 relay）
    pub fn server(&self) -> String {
        if !self.relay_ip.is_empty() {
            self.relay_ip.clone()
        } else if !self.ip.is_empty() {
            self.ip.clone()
        } else {
            self.domain.clone()
        }
    }

    pub fn server_port(&self) -> u16 {
        if !self.relay_ip.is_empty() && self.relay_port != 0 {
            self.relay_port
        } else {
            self.port
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PacNode {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "speedTest", default)]
    pub speed_test: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PacLinkInfo {
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(rename = "linkKey", default)]
    pub link_key: String,
    #[serde(default)]
    pub method: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub insecure: bool,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct PacGroup {
    #[serde(default)]
    pub suffix: Vec<String>,
    #[serde(default)]
    pub regex: Vec<String>,
    #[serde(default)]
    pub keyword: Vec<String>,
    #[serde(default)]
    pub ip: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct Pac {
    #[serde(default)]
    pub proxy: PacGroup,
    #[serde(default)]
    pub direct: PacGroup,
    #[serde(default)]
    pub reject: PacGroup,
    #[serde(default)]
    pub global: PacGroup,
}

pub struct Api {
    client: Client,
    pub base: String,
    pub device_id: String,
    pub os_version: String,
    pub token: Option<String>,
}

impl Api {
    pub fn new(base: &str, device_id: &str, os_version: &str, token: Option<String>) -> Result<Self> {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            base: base.trim_end_matches('/').to_string(),
            device_id: device_id.to_string(),
            os_version: os_version.to_string(),
            token,
        })
    }

    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.post_with_os(path, body, false).await
    }

    /// 浏览器扩展（Pac）接口使用的请求头
    async fn post_pac(&self, path: &str, body: Value) -> Result<Value> {
        self.post_with_os(path, body, true).await
    }

    async fn post_with_os(&self, path: &str, body: Value, pac: bool) -> Result<Value> {
        let mut req = self.client.post(format!("{}{}", self.base, path));
        if pac {
            req = req
                .header("os", "Pac")
                .header("clientVersion", "3.3")
                .header("appId", "com.veee")
                .header("channelId", "pac-googlePlay")
                .header("osV", "1.0");
        } else {
            req = req
                .header("os", "Mac")
                .header("clientVersion", CLIENT_VERSION)
                .header("appId", APP_ID)
                .header("channelId", CHANNEL_ID)
                .header("osV", &self.os_version);
        }
        let mut req = req.header("deviceId", &self.device_id).json(&body);
        if let Some(token) = &self.token
            && !token.is_empty() {
                req = req.header("Authorization", token);
            }
        let resp = req.send().await.with_context(|| format!("请求 {path} 失败"))?;
        let status = resp.status();
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            bail!("HTTP {status}: {}", String::from_utf8_lossy(&bytes));
        }
        // 响应可能是明文 JSON（含 bean），也可能是 offset 编码后的 base64
        let text = String::from_utf8_lossy(&bytes).to_string();
        let value: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                let decoded = offset_decode(&text)?;
                serde_json::from_slice(&decoded).context("解密后的响应不是 JSON")?
            }
        };
        let env: Envelope =
            serde_json::from_value(value.clone()).context("响应结构不符合预期")?;
        if env.code != 200 {
            let msg = env.error_message();
            if env.logout.unwrap_or(false) {
                bail!("登录已失效，请重新登录（{msg}）");
            }
            bail!("API 错误 {}: {}", env.code, msg);
        }
        Ok(value)
    }

    #[allow(dead_code)]
    pub async fn launch(&self) -> Result<Value> {
        let v = self.post("/Desktop/launch", Value::Object(Default::default())).await?;
        Ok(v)
    }

    pub async fn info(&self) -> Result<Value> {
        let v = self.post("/Desktop/info", Value::Object(Default::default())).await?;
        Ok(v.get("bean").cloned().unwrap_or(Value::Null))
    }

    pub async fn lines(&self) -> Result<Vec<Line>> {
        let tz = chrono_like_timezone();
        let v = self
            .post("/Desktop/linkList", serde_json::json!({ "timeZone": tz }))
            .await?;
        let list = v
            .get("bean")
            .and_then(|b| b.get("list"))
            .cloned()
            .unwrap_or(Value::Array(vec![]));
        let lines: Vec<Line> = serde_json::from_value(list).context("线路列表格式错误")?;
        Ok(lines)
    }

    pub async fn link_begin(&self, line_id: u64, model: &str) -> Result<Node> {
        let v = self
            .post(
                "/Desktop/linkBegin",
                serde_json::json!({
                    "lineId": line_id,
                    "model": model,
                    "platform": "DESKTOP",
                    "os": "macOS",
                    "deviceId": self.device_id,
                    "osVersion": self.os_version,
                    "pv": 1
                }),
            )
            .await?;
        let bean = v.get("bean").cloned().ok_or_else(|| anyhow!("linkBegin 无节点信息"))?;
        // relayIp / relayPort 是驼峰
        let node: Node = serde_json::from_value({
            let mut b = bean.clone();
            if let Some(obj) = b.as_object_mut() {
                if let Some(v) = obj.remove("relayIp") {
                    obj.insert("relay_ip".into(), v);
                }
                if let Some(v) = obj.remove("relayPort") {
                    obj.insert("relay_port".into(), v);
                }
                if let Some(v) = obj.remove("relayId") {
                    obj.insert("relay_id".into(), v);
                }
            }
            b
        })
        .context("节点参数格式错误")?;
        if node.proto == 0 {
            bail!("未知节点类型");
        }
        Ok(node)
    }

    pub async fn link_end(&self, link_key: &str) -> Result<()> {
        let _ = self
            .post(
                "/Desktop/linkEnd",
                serde_json::json!({
                    "deviceId": self.device_id,
                    "linkKey": link_key
                }),
            )
            .await;
        Ok(())
    }

    // ---------- 浏览器扩展（Pac）协议：无需官方内核的 HTTPS 代理入口 ----------

    /// 获取某条线路的节点列表（扩展用这些节点拼出 linkStart 的 speed 参数）
    pub async fn pac_link_node(
        &self,
        line_id: u64,
        model: &str,
        os: &str,
        os_version: &str,
    ) -> Result<Vec<PacNode>> {
        let v = self
            .post_pac(
                "/Pac/linkNode",
                serde_json::json!({
                    "lineId": line_id,
                    "model": model,
                    "platform": "BROWSER",
                    "os": os,
                    "deviceId": self.device_id,
                    "osVersion": os_version
                }),
            )
            .await?;
        let bean = v.get("bean").cloned().unwrap_or(Value::Null);
        if !bean.is_array() {
            bail!("linkNode 无节点信息");
        }
        serde_json::from_value(bean).context("linkNode 节点格式错误")
    }

    /// 申请上游 HTTPS 代理入口（返回 domain/port/username/password）
    pub async fn pac_link_start(&self, speed: &str) -> Result<PacLinkInfo> {
        let v = self
            .post_pac(
                "/Pac/linkStart",
                serde_json::json!({ "speed": speed, "deviceId": self.device_id }),
            )
            .await?;
        let bean = v.get("bean").cloned().unwrap_or(Value::Null);
        if !bean.is_object() {
            bail!("linkStart 无代理信息");
        }
        serde_json::from_value(bean).context("linkStart 返回格式错误")
    }

    /// 结束本次 link 会话
    pub async fn pac_link_end(&self) -> Result<()> {
        let _ = self
            .post_pac(
                "/Pac/linkEnd",
                serde_json::json!({ "deviceId": self.device_id }),
            )
            .await;
        Ok(())
    }

    /// 扩展的智能分流域名列表（需要走代理的后缀）
    pub async fn pac_rules(&self) -> Result<Vec<String>> {
        let v = self
            .post_pac("/Pac/rule", Value::Object(Default::default()))
            .await?;
        let data = v
            .get("bean")
            .and_then(|b| b.get("data"))
            .and_then(|d| d.as_str())
            .ok_or_else(|| anyhow!("Pac/rule 响应缺少 data"))?;
        let list: Vec<String> = serde_json::from_str(data).context("Pac/rule 格式错误")?;
        Ok(list)
    }

    /// 选择线路：参数 > 上次使用 > 推荐/自动 > 第一条
    pub async fn pick_line(&self, sel: Option<&str>, last: Option<u64>) -> Result<Line> {
        let lines = self.lines().await?;
        if let Some(s) = sel {
            if let Ok(id) = s.parse::<u64>()
                && let Some(l) = lines.iter().find(|l| l.id == id) {
                    return Ok(l.clone());
                }
            if let Some(l) = lines.iter().find(|l| l.display_name().contains(s)) {
                return Ok(l.clone());
            }
            bail!("找不到线路：{s}");
        }
        if let Some(last) = last
            && let Some(l) = lines.iter().find(|l| l.id == last) {
                return Ok(l.clone());
            }
        lines
            .iter()
            .find(|l| l.auto && l.recommend)
            .or_else(|| lines.iter().find(|l| l.auto))
            .or_else(|| lines.first())
            .cloned()
            .ok_or_else(|| anyhow!("线路列表为空"))
    }

    /// 分流规则（与官方客户端 /Desktop/rule 相同）
    pub async fn rules(&self) -> Result<Pac> {
        let v = self.post("/Desktop/rule", Value::Object(Default::default())).await?;
        let data = v
            .get("bean")
            .and_then(|b| b.get("data"))
            .and_then(|d| d.as_str())
            .ok_or_else(|| anyhow!("规则响应缺少 data"))?;
        let pac: Pac = serde_json::from_str(data).context("分流规则格式错误")?;
        Ok(pac)
    }

    pub async fn login(&self, account: &str, password: &str, hostname: &str, os_type: &str) -> Result<(String, String)> {
        // 与官方客户端一致：邮箱登录不发 phone 字段，手机号登录不发 email 字段
        // （官方 JS 里字段为 undefined 时会被 JSON 序列化丢弃）
        let is_member = account.contains('#');
        let (path, body) = if is_member {
            (
                "/Desktop/memberLogin",
                serde_json::json!({
                    "account": account,
                    "password": password,
                    "deviceId": self.device_id,
                    "name": hostname,
                    "type": os_type
                }),
            )
        } else if account.contains('@') {
            (
                "/Desktop/login",
                serde_json::json!({
                    "email": account,
                    "password": password,
                    "deviceId": self.device_id,
                    "name": hostname,
                    "type": os_type
                }),
            )
        } else {
            (
                "/Desktop/login",
                serde_json::json!({
                    "phone": account,
                    "password": password,
                    "deviceId": self.device_id,
                    "name": hostname,
                    "type": os_type
                }),
            )
        };
        let v = self.post(path, body).await?;
        let bean = v.get("bean").cloned().ok_or_else(|| anyhow!("登录响应无数据"))?;
        let data = bean
            .get("data")
            .and_then(|d| d.as_str())
            .ok_or_else(|| anyhow!("登录响应无 token"))?;
        let ty = bean
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or("token");
        Ok((data.to_string(), ty.to_string()))
    }
}

/// 与浏览器 `(new Date).toString()` 等价的时区字符串（服务端只用于展示）
fn chrono_like_timezone() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("ts={now}")
}
