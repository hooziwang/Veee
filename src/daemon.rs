//! 常驻后台服务：管理内核、系统代理和连接状态，通过 IPC 接受 CLI 命令。

use crate::api::Api;
use crate::config::Config;
use crate::ipc::{self, Request, Response};
use crate::proxy::SystemProxy;
use crate::veee_kernel::{self, VeeeKernel};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

struct State {
    kernel: Option<VeeeKernel>,
    sysproxy: Option<SystemProxy>,
    conn: Option<Value>,
    http_port: u16,
    socks_port: u16,
    started: Instant,
}

impl State {
    fn new() -> Self {
        Self {
            kernel: None,
            sysproxy: None,
            conn: None,
            http_port: 17890,
            socks_port: 17891,
            started: Instant::now(),
        }
    }

    fn status(&self) -> Value {
        json!({
            "connected": self.conn.is_some(),
            "conn": self.conn,
            "http_port": self.http_port,
            "socks_port": self.socks_port,
            "system_proxy": self.sysproxy.is_some(),
            "daemon_uptime": self.started.elapsed().as_secs(),
        })
    }
}

pub async fn run() -> Result<()> {
    let sock = ipc::socket_path();
    if let Some(dir) = sock.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)
        .with_context(|| format!("无法监听 {}", sock.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));
    }
    eprintln!(
        "[daemon] listening on {} (pid {})",
        sock.display(),
        std::process::id()
    );

    let state = Arc::new(Mutex::new(State::new()));

    // 自动重连：daemon 重启/系统重启后，若上次退出时处于连接状态则自动恢复
    {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(1200)).await;
            for attempt in 1..=3 {
                let cfg = match Config::load() {
                    Ok(c) => c,
                    Err(_) => return,
                };
                if !cfg.was_connected {
                    return;
                }
                {
                    let s = st.lock().await;
                    if s.conn.is_some() {
                        return;
                    }
                }
                let args = json!({
                    "line": cfg.last_line.map(|v| v.to_string()).unwrap_or_default(),
                    "mode": cfg.last_mode.clone().unwrap_or_else(|| "smart".into()),
                });
                let mut s = st.lock().await;
                match connect(&mut s, args).await {
                    Ok(_) => {
                        eprintln!("[daemon] 自动重连成功");
                        return;
                    }
                    Err(e) => {
                        eprintln!("[daemon] 自动重连失败（第 {attempt} 次）: {e:#}");
                    }
                }
                drop(s);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }

    // 内核存活监控：内核意外退出（如睡眠唤醒、网络重置）时清理状态并尝试自动恢复
    {
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(8)).await;
                let mut s = st.lock().await;
                // 系统代理被外部重置（系统网络事件/VPN 状态变化等）→ 自动恢复
                if s.conn.is_some() {
                    if let Some(p) = s.sysproxy.as_ref() {
                        let (hp, sp) = p.info();
                        if !crate::proxy::is_active(hp) {
                            log("检测到系统代理被外部关闭，正在恢复");
                            let _ = crate::proxy::apply(hp, sp);
                        }
                    }
                }
                let dead = match s.kernel.as_mut() {
                    Some(k) => !k.is_alive(),
                    None => false,
                };
                if !dead {
                    continue;
                }
                log("内核进程已退出，清理连接状态");
                let _ = disconnect(&mut s, false, false).await;
                let should_reconnect = Config::load()
                    .map(|c| c.was_connected)
                    .unwrap_or(false);
                drop(s);
                if should_reconnect {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let mut s = st.lock().await;
                    if s.conn.is_none() {
                        match connect(&mut s, json!({})).await {
                            Ok(_) => log("内核退出后自动重连成功"),
                            Err(e) => log(&format!("内核退出后自动重连失败: {e:#}")),
                        }
                    }
                }
            }
        });
    }

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate())?;
        let mut int = signal(SignalKind::interrupt())?;
        let mut hup = signal(SignalKind::hangup())?;
        loop {
            tokio::select! {
                _ = term.recv() => { eprintln!("[daemon] SIGTERM"); break; }
                _ = int.recv() => { eprintln!("[daemon] SIGINT"); break; }
                _ = hup.recv() => { eprintln!("[daemon] SIGHUP"); break; }
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let st = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle(stream, st).await {
                                    eprintln!("[daemon] 处理请求失败: {e:#}");
                                }
                            });
                        }
                        Err(e) => eprintln!("[daemon] accept 失败: {e}"),
                    }
                }
            }
        }
    }

    eprintln!("[daemon] 正在清理并退出…");
    {
        let mut s = state.lock().await;
        // 退出清理不改变 was_connected，供重启后自动重连
        disconnect(&mut s, true, false).await;
    }
    let _ = std::fs::remove_file(&sock);
    Ok(())
}

async fn handle(stream: UnixStream, state: Arc<Mutex<State>>) -> Result<()> {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Ok(());
    }
    let req: Request = serde_json::from_str(line.trim()).context("请求格式错误")?;
    let resp = dispatch(req, state).await;
    let mut buf = serde_json::to_vec(&resp)?;
    buf.push(b'\n');
    w.write_all(&buf).await?;
    Ok(())
}

async fn dispatch(req: Request, state: Arc<Mutex<State>>) -> Response {
    match req.cmd.as_str() {
        "ping" => Response::ok(json!({"pong": true, "pid": std::process::id()})),
        "status" => {
            let s = state.lock().await;
            Response::ok(s.status())
        }
        "connect" => {
            let mut s = state.lock().await;
            match connect(&mut s, req.args).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(format!("{e:#}")),
            }
        }
        "disconnect" => {
            let mut s = state.lock().await;
            match disconnect(&mut s, true, true).await {
                Ok(_) => Response::ok(json!({"disconnected": true})),
                Err(e) => Response::err(format!("{e:#}")),
            }
        }
        "shutdown" => {
            let mut s = state.lock().await;
            disconnect(&mut s, true, false).await;
            eprintln!("[daemon] shutdown 命令，退出");
            std::process::exit(0);
        }
        other => Response::err(format!("未知命令：{other}")),
    }
}

async fn connect(state: &mut State, args: Value) -> Result<Value> {
    if state.kernel.is_some() {
        let _ = disconnect(state, true, false).await;
    }
    let mut cfg = Config::load()?;
    if cfg.token.is_empty() {
        bail!("尚未登录，请先运行：veee login --phone <手机号> --password <密码>");
    }
    let api = Api::new(
        &cfg.base_url,
        &cfg.device_id,
        &cfg.os_version,
        Some(cfg.token.clone()),
    )?;

    let line_sel = args
        .get("line")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let mode = args
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("smart")
        .to_string();
    let port = args
        .get("port")
        .and_then(|v| v.as_u64())
        .map(|v| v as u16)
        .or(cfg.mix_port)
        .unwrap_or(17890);
    let socks = port.saturating_add(1);

    // 端口占用检查
    for p in [port, socks] {
        if tokio::net::TcpStream::connect(("127.0.0.1", p)).await.is_ok() {
            bail!("本地端口 {p} 已被占用，请用 --port 指定其他端口");
        }
    }

    let line = api.pick_line(line_sel.as_deref(), cfg.last_line).await?;
    let node = api.link_begin(line.id, &cfg.model).await?;

    let global = mode == "global";
    let pac = if global {
        None
    } else {
        match api.rules().await {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[daemon] 分流规则拉取失败（回退全局）: {e:#}");
                None
            }
        }
    };
    let global = global || pac.is_none();
    let api_host = cfg
        .base_url
        .split("://")
        .nth(1)
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_string();

    let vbin = veee_kernel::find_veee_kernel(None)?;
    let mut k = VeeeKernel::start(&vbin).await?;
    let ver = k.version().await.unwrap_or_default();
    k.connect(
        &node,
        global,
        pac.as_ref(),
        &api_host,
        &cfg.direct_domains,
        socks,
        port,
    )
    .await?;
    let st = k.status().await.unwrap_or(-1);
    if st != 1 {
        let _ = k.stop().await;
        bail!("内核连接失败（状态 {st}）");
    }

    let sysproxy = match SystemProxy::set(port, socks) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("[daemon] 系统代理设置失败: {e:#}");
            None
        }
    };

    state.kernel = Some(k);
    state.sysproxy = sysproxy;
    state.http_port = port;
    state.socks_port = socks;
    state.conn = Some(json!({
        "line_id": line.id,
        "line_name": line.display_name(),
        "node": format!("{}:{}", node.server(), node.server_port()),
        "mode": if global { "global" } else { "smart" },
        "since": now_secs(),
        "kernel_version": ver,
    }));

    // 记录最近使用的线路、模式和连接状态（供自动重连）
    cfg.last_line = Some(line.id);
    cfg.last_link_key = Some(node.link_key.clone());
    cfg.mix_port = Some(port);
    cfg.last_mode = Some(if global { "global".into() } else { "smart".into() });
    cfg.was_connected = true;
    let _ = cfg.save();

    Ok(state.status())
}

async fn disconnect(state: &mut State, notify_server: bool, user_requested: bool) -> Result<()> {
    if let Some(k) = state.kernel.as_mut() {
        let _ = k.stop().await;
    }
    state.kernel = None;
    if let Some(p) = state.sysproxy.as_mut() {
        p.clear();
    }
    state.sysproxy = None;
    state.conn = None;

    if notify_server {
        if let Ok(cfg) = Config::load() {
            if let Some(key) = cfg.last_link_key.as_deref() {
                if !cfg.token.is_empty() {
                    if let Ok(api) = Api::new(
                        &cfg.base_url,
                        &cfg.device_id,
                        &cfg.os_version,
                        Some(cfg.token.clone()),
                    ) {
                        let _ = api.link_end(key).await;
                    }
                }
            }
        }
    }

    // 用户主动断开 → 关闭自动重连；进程信号退出（更新/崩溃）→ 保留标记
    if user_requested {
        if let Ok(mut cfg) = Config::load() {
            cfg.was_connected = false;
            let _ = cfg.save();
        }
    }
    Ok(())
}

fn log(msg: &str) {
    let t = chrono::Local::now().format("%H:%M:%S");
    eprintln!("[{t}] [daemon] {msg}");
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
