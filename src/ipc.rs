//! CLI 与后台服务之间的 IPC（Unix domain socket + 每行一个 JSON）。

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

pub const LABEL: &str = "com.veee-cli.daemon";

pub fn socket_path() -> PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|d| d.join("daemon.sock"))
        .unwrap_or_else(|| PathBuf::from("/tmp/veee-cli-daemon.sock"))
}

#[derive(Serialize, Deserialize)]
pub struct Request {
    pub cmd: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl Response {
    pub fn ok(data: Value) -> Self {
        Self { ok: true, error: None, data: Some(data) }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, error: Some(msg.into()), data: None }
    }
}

/// IPC 请求的默认响应超时，避免 daemon 异常卡住时 CLI 永久等待
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// 向后台服务发送一条命令并等待响应
pub async fn call(cmd: &str, args: Option<Value>) -> Result<Value> {
    tokio::time::timeout(CALL_TIMEOUT, call_inner(cmd, args))
        .await
        .map_err(|_| anyhow!("后台服务响应超时（{cmd}）"))?
}

async fn call_inner(cmd: &str, args: Option<Value>) -> Result<Value> {
    let mut stream = UnixStream::connect(socket_path())
        .await
        .context("无法连接后台服务（可能未运行），请先执行 veee start")?;
    let req = Request { cmd: cmd.to_string(), args: args.unwrap_or(Value::Null) };
    let mut buf = serde_json::to_vec(&req)?;
    buf.push(b'\n');
    stream.write_all(&buf).await?;
    stream.flush().await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let resp: Response = serde_json::from_str(line.trim()).context("后台服务响应格式错误")?;
    if resp.ok {
        Ok(resp.data.unwrap_or(Value::Null))
    } else {
        bail!("{}", resp.error.unwrap_or_else(|| "未知错误".into()))
    }
}

/// 探测后台服务是否存活
pub async fn ping() -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_millis(800),
            call("ping", None)
        )
        .await,
        Ok(Ok(_))
    )
}

// ---------- launchd ----------

pub fn plist_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

fn launchctl(args: &[&str]) -> std::process::Output {
    std::process::Command::new("launchctl")
        .args(args)
        .output()
        .expect("launchctl 执行失败")
}

pub fn is_loaded() -> bool {
    launchctl(&["print", &format!("gui/{}/{LABEL}", uid())]).status.success()
}

/// 安装（或更新）launchd 服务并启动
pub fn install() -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let logs_dir = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Library/Logs/veee-cli");
    std::fs::create_dir_all(&logs_dir)?;
    let plist = plist_path();
    if let Some(dir) = plist.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let log_out = logs_dir.join("daemon.log");
    let log_err = logs_dir.join("daemon.err.log");
    let content = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{out}</string>
    <key>StandardErrorPath</key>
    <string>{err}</string>
</dict>
</plist>
"#,
        label = LABEL,
        exe = exe.display(),
        out = log_out.display(),
        err = log_err.display(),
    );
    std::fs::write(&plist, content)?;

    // 已加载则先卸载，保证使用最新 plist
    if is_loaded() {
        let _ = launchctl(&["bootout", &format!("gui/{}/{LABEL}", uid())]);
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    let mut last_err = String::new();
    for attempt in 0..4 {
        let out = launchctl(&[
            "bootstrap",
            &format!("gui/{}", uid()),
            plist.to_str().unwrap_or_default(),
        ]);
        if out.status.success() {
            return Ok(());
        }
        let msg = String::from_utf8_lossy(&out.stderr).to_string();
        // 已加载（竞争条件）视为成功
        if msg.contains("already") || msg.contains("37") {
            return Ok(());
        }
        last_err = msg.trim().to_string();
        // bootout 后 launchd 清理需要时间，退避重试
        std::thread::sleep(std::time::Duration::from_millis(400 * (attempt + 1)));
    }
    anyhow::bail!("launchctl bootstrap 失败: {last_err}")
}

/// 停止并卸载 launchd 服务（daemon 收到 SIGTERM 会清理系统代理）
pub fn uninstall() -> Result<()> {
    let out = launchctl(&["bootout", &format!("gui/{}/{LABEL}", uid())]);
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        if !msg.contains("No such process") && !msg.contains("113") {
            bail!("launchctl bootout 失败: {}", msg.trim());
        }
    }
    Ok(())
}

/// 确保后台服务已安装并运行
pub async fn ensure_daemon() -> Result<()> {
    if ping().await {
        return Ok(());
    }
    install()?;
    for _ in 0..50 {
        if ping().await {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    bail!(
        "后台服务启动失败。请查看日志：~/Library/Logs/veee-cli/daemon.err.log"
    )
}
