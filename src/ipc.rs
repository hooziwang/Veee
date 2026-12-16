//! CLI 与后台服务之间的 IPC（每行一个 JSON）。
//!
//! Unix（macOS / Linux）使用 Unix domain socket；
//! Windows 使用 127.0.0.1 上的本地 TCP 端口。

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

#[cfg(target_os = "macos")]
pub const LABEL: &str = "com.veee-cli.daemon";
#[cfg(windows)]
pub const IPC_PORT: u16 = 17892;

pub trait IpcStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> IpcStream for T {}

pub enum IpcListener {
    #[cfg(not(windows))]
    Unix(tokio::net::UnixListener),
    #[cfg(windows)]
    Tcp(tokio::net::TcpListener),
}

impl IpcListener {
    pub async fn bind() -> Result<Self> {
        #[cfg(not(windows))]
        {
            let sock = socket_path();
            if let Some(dir) = sock.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let _ = std::fs::remove_file(&sock);
            let listener = tokio::net::UnixListener::bind(&sock)
                .with_context(|| format!("无法监听 {}", sock.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
            }
            Ok(Self::Unix(listener))
        }
        #[cfg(windows)]
        {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", IPC_PORT))
                .await
                .with_context(|| format!("无法监听 127.0.0.1:{IPC_PORT}"))?;
            Ok(Self::Tcp(listener))
        }
    }

    pub async fn accept(&self) -> Result<Box<dyn IpcStream>> {
        #[cfg(not(windows))]
        {
            match self {
                Self::Unix(l) => {
                    let (stream, _) = l.accept().await?;
                    Ok(Box::new(stream))
                }
            }
        }
        #[cfg(windows)]
        {
            match self {
                Self::Tcp(l) => {
                    let (stream, _) = l.accept().await?;
                    let _ = stream.set_nodelay(true);
                    Ok(Box::new(stream))
                }
            }
        }
    }

    pub fn cleanup(&self) {
        #[cfg(not(windows))]
        {
            let _ = std::fs::remove_file(socket_path());
        }
    }
}

#[cfg(not(windows))]
pub fn socket_path() -> std::path::PathBuf {
    crate::config::Config::path()
        .parent()
        .map(|d| d.join("daemon.sock"))
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp/veee-cli-daemon.sock"))
}

async fn stream_connect() -> Result<Box<dyn IpcStream>> {
    #[cfg(not(windows))]
    {
        let stream = tokio::net::UnixStream::connect(socket_path())
            .await
            .context("无法连接后台服务（可能未运行），请先执行 veee start")?;
        Ok(Box::new(stream))
    }
    #[cfg(windows)]
    {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", IPC_PORT))
            .await
            .context("无法连接后台服务（可能未运行），请先执行 veee start")?;
        let _ = stream.set_nodelay(true);
        Ok(Box::new(stream))
    }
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
    let mut stream = stream_connect().await?;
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

/// 确保后台服务已安装并运行
pub async fn ensure_daemon() -> Result<()> {
    if ping().await {
        return Ok(());
    }
    install()?;
    for _ in 0..100 {
        if ping().await {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    bail!("后台服务启动失败，请检查系统服务日志或 veee daemon 前台输出")
}

// ---------- macOS：launchd ----------

#[cfg(target_os = "macos")]
pub fn plist_path() -> std::path::PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

#[cfg(target_os = "macos")]
fn uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(target_os = "macos")]
fn launchctl(args: &[&str]) -> std::process::Output {
    std::process::Command::new("launchctl")
        .args(args)
        .output()
        .expect("launchctl 执行失败")
}

#[cfg(target_os = "macos")]
pub fn is_loaded() -> bool {
    launchctl(&["print", &format!("gui/{}/{LABEL}", uid())]).status.success()
}

#[cfg(target_os = "macos")]
pub fn install() -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let logs_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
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
        if msg.contains("already") || msg.contains("37") {
            return Ok(());
        }
        last_err = msg.trim().to_string();
        std::thread::sleep(std::time::Duration::from_millis(400 * (attempt + 1)));
    }
    bail!("launchctl bootstrap 失败: {last_err}")
}

/// 停止并卸载 launchd 服务（daemon 收到 SIGTERM 会清理系统代理）
#[cfg(target_os = "macos")]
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

// ---------- Linux：systemd 用户服务 ----------

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> std::process::Output {
    std::process::Command::new("systemctl")
        .args(args)
        .output()
        .expect("systemctl 执行失败")
}

#[cfg(target_os = "linux")]
pub fn is_loaded() -> bool {
    systemctl(&["--user", "is-active", "--quiet", "veee-cli.service"])
        .status
        .success()
}

#[cfg(target_os = "linux")]
pub fn install() -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let unit_dir = dirs::home_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join(".config/systemd/user");
    std::fs::create_dir_all(&unit_dir)?;
    let unit = unit_dir.join("veee-cli.service");
    let content = format!(
        "[Unit]\nDescription=Veee CLI daemon\n\n[Service]\nExecStart={} daemon\nRestart=always\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n",
        exe.display()
    );
    std::fs::write(&unit, content)?;
    let _ = systemctl(&["--user", "daemon-reload"]);
    let out = systemctl(&["--user", "enable", "--now", "veee-cli.service"]);
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        bail!("systemctl --user 启动 veee-cli 失败: {}", msg.trim());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<()> {
    let out = systemctl(&["--user", "disable", "--now", "veee-cli.service"]);
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        if !msg.contains("not loaded") && !msg.contains("not found") && !msg.contains("No such file") {
            bail!("systemctl --user 停止 veee-cli 失败: {}", msg.trim());
        }
    }
    Ok(())
}

// ---------- Windows：后台进程（无服务管理器） ----------

#[cfg(windows)]
pub fn install() -> Result<()> {
    const TASK: &str = "veee-cli-daemon";
    fn create(tr: &str, extra: &[&str]) -> std::process::Output {
        let mut cmd = std::process::Command::new("schtasks");
        cmd.args(["/Create", "/TN", TASK, "/TR", tr, "/F"]);
        cmd.args(extra);
        cmd.output().expect("schtasks 执行失败")
    }
    let exe = std::env::current_exe().context("无法获取当前可执行文件路径")?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let exe_s = exe.display().to_string();
    let tr = if exe_s.contains(' ') {
        format!("\"{exe_s}\" daemon")
    } else {
        format!("{exe_s} daemon")
    };
    // 计划任务让 daemon 脱离 SSH 会话存活；优先登录时自启，失败则退回一次性任务
    let out = create(&tr, &["/SC", "ONLOGON", "/RL", "LIMITED"]);
    if !out.status.success() {
        let out2 = create(&tr, &["/SC", "ONCE", "/ST", "00:00"]);
        if !out2.status.success() {
            bail!(
                "创建后台任务失败: {}",
                String::from_utf8_lossy(&out2.stderr).trim()
            );
        }
    }
    let out = std::process::Command::new("schtasks")
        .args(["/Run", "/TN", TASK])
        .output()
        .context("启动后台任务失败")?;
    if !out.status.success() {
        bail!("启动后台任务失败: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

#[cfg(windows)]
pub fn is_loaded() -> bool {
    use std::net::TcpStream;
    TcpStream::connect_timeout(
        &"127.0.0.1:17892".parse().unwrap(),
        std::time::Duration::from_millis(300),
    )
    .is_ok()
}

#[cfg(windows)]
pub fn uninstall() -> Result<()> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    if let Ok(mut stream) = TcpStream::connect_timeout(
        &"127.0.0.1:17892".parse().unwrap(),
        std::time::Duration::from_secs(1),
    ) {
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
        let _ = stream.write_all(b"{\"cmd\":\"shutdown\",\"args\":null}\n");
        let mut buf = [0u8; 256];
        let _ = stream.read(&mut buf);
    }
    let _ = std::process::Command::new("schtasks")
        .args(["/End", "/TN", "veee-cli-daemon"])
        .output();
    Ok(())
}

// 非 macOS/Linux/Windows 平台占位，保证编译
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn is_loaded() -> bool { false }
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn install() -> Result<()> { bail!("当前平台不支持自动安装后台服务") }
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn uninstall() -> Result<()> { Ok(()) }
