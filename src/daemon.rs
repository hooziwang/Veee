//! 常驻后台服务：管理内核、系统代理和连接状态，通过 IPC 接受 CLI 命令。

use crate::api::Api;
use crate::config::Config;
use crate::ipc::{self, Request, Response};
use crate::proxy::SystemProxy;
use crate::engine::{self, LocalProxyHandle, RuleInput, UpstreamProxy};
use anyhow::{bail, Context, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// 规则库更新互斥锁（手动 `veee rules update` 与后台自动更新共用）
static RULES_UPDATE_LOCK: Mutex<()> = Mutex::const_new(());

struct State {
    engine: Option<LocalProxyHandle>,
    sysproxy: Option<SystemProxy>,
    conn: Option<Value>,
    http_port: u16,
    socks_port: u16,
    started: Instant,
}

impl State {
    fn new() -> Self {
        Self {
            engine: None,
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
    let listener = ipc::IpcListener::bind().await?;
    #[cfg(not(windows))]
    eprintln!(
        "[daemon] listening on {} (pid {})",
        ipc::socket_path().display(),
        std::process::id()
    );
    #[cfg(windows)]
    eprintln!(
        "[daemon] listening on 127.0.0.1:{} (pid {})",
        ipc::IPC_PORT,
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
            // 启动时的 3 次快速重试都失败后，转为后台按更长间隔继续重试
            spawn_reconnect_retry(st.clone(), "启动时");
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
                if s.conn.is_some()
                    && let Some(p) = s.sysproxy.as_ref() {
                        let (hp, sp) = p.info();
                        if !crate::proxy::is_active(hp) {
                            log("检测到系统代理被外部关闭，正在恢复");
                            let _ = crate::proxy::apply(hp, sp);
                        }
                    }
                let dead = match s.engine.as_ref() {
                    Some(e) => !e.is_alive(),
                    None => false,
                };
                if !dead {
                    continue;
                }
                log("本地代理引擎已退出，清理连接状态");
                let _ = disconnect(&mut s, false, false).await;
                let should_reconnect = Config::load()
                    .map(|c| c.was_connected)
                    .unwrap_or(false);
                drop(s);
                if should_reconnect {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    let res = {
                        let cfg = match Config::load() {
                            Ok(c) => c,
                            Err(_) => continue,
                        };
                        let mode = cfg.last_mode.unwrap_or_else(|| "smart".into());
                        let mut s = st.lock().await;
                        if s.conn.is_none() {
                            Some(connect(&mut s, json!({ "mode": mode })).await)
                        } else {
                            None
                        }
                    };
                    match res {
                        Some(Ok(_)) => log("代理引擎退出后自动重连成功"),
                        Some(Err(e)) => {
                            log(&format!("代理引擎退出后自动重连失败: {e:#}"));
                            spawn_reconnect_retry(st.clone(), "代理引擎退出后");
                        }
                        None => {}
                    }
                }
            }
        });
    }

    // 规则库自动更新：每分钟检查一次配置与时间点（每次重新读 Config，改配置无需重启）
    {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut last_attempt: Option<Instant> = None;
            let mut last_invalid_at: Option<String> = None;
            loop {
                if let Ok(cfg) = Config::load()
                    && cfg.rules_enabled && cfg.rules_auto_update {
                        match crate::rules::parse_hhmm(&cfg.rules_update_at) {
                            None => {
                                if last_invalid_at.as_deref()
                                    != Some(cfg.rules_update_at.as_str())
                                {
                                    log(&format!(
                                        "rules_update_at 配置无效：{}（应为 HH:MM）",
                                        cfg.rules_update_at
                                    ));
                                    last_invalid_at = Some(cfg.rules_update_at.clone());
                                }
                            }
                            Some((h, m)) => {
                                last_invalid_at = None;
                                let now = chrono::Local::now();
                                let sched = crate::rules::last_scheduled_at(now, h, m);
                                let updated_at = crate::rules::load_updated_at();
                                let due = updated_at < sched.timestamp() as u64;
                                if due {
                                    // 失败后 30 分钟内不重试
                                    let backoff_ok = last_attempt
                                        .map(|t| t.elapsed() >= Duration::from_secs(1800))
                                        .unwrap_or(true);
                                    if backoff_ok {
                                        last_attempt = Some(Instant::now());
                                        log(&format!(
                                            "开始自动更新规则库（计划时间 {}）",
                                            cfg.rules_update_at
                                        ));
                                        match update_rules(&st, cfg.rules_auto_apply).await {
                                            Ok(v) => {
                                                let note = if v["reconnected"].as_bool().unwrap_or(false) {
                                                    "（已重连生效）".to_string()
                                                } else if let Some(err) = v["reconnect_error"].as_str() {
                                                    format!("（重连失败，将自动重试: {err}）")
                                                } else {
                                                    "（下次连接生效）".to_string()
                                                };
                                                log(&format!(
                                                    "自动更新规则库成功：直连域名 {} / 代理域名 {} / 直连 IP {}{}",
                                                    v["direct_domains"],
                                                    v["proxy_domains"],
                                                    v["direct_ips"],
                                                    note
                                                ))
                                            }
                                            Err(e) => log(&format!(
                                                "自动更新规则库失败（30 分钟后重试）: {e:#}"
                                            )),
                                        }
                                    }
                                } else {
                                    last_attempt = None;
                                }
                            }
                        }
                    }
                tokio::time::sleep(Duration::from_secs(60)).await;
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
                        Ok(stream) => {
                            let st = state.clone();
                            tokio::spawn(async move {
                                if let Err(e) = handle(stream, st).await {
                                    eprintln!("[daemon] 处理请求失败: {e:#}");
                                }
                            });
                        }
                        Err(e) => {
                            eprintln!("[daemon] accept 失败: {e}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        loop {
            match listener.accept().await {
                Ok(stream) => {
                    let st = state.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle(stream, st).await {
                            eprintln!("[daemon] 处理请求失败: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("[daemon] accept 失败: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    eprintln!("[daemon] 正在清理并退出…");
    {
        let mut s = state.lock().await;
        // 退出清理不改变 was_connected，供重启后自动重连
        let _ = disconnect(&mut s, true, false).await;
    }
    listener.cleanup();
    Ok(())
}

async fn handle(stream: Box<dyn ipc::IpcStream>, state: Arc<Mutex<State>>) -> Result<()> {
    let (r, mut w) = tokio::io::split(stream);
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
        "rules_update" => {
            let apply = req
                .args
                .get("apply")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            match update_rules(&state, apply).await {
                Ok(v) => Response::ok(v),
                Err(e) => Response::err(format!("{e:#}")),
            }
        }
        "shutdown" => {
            let mut s = state.lock().await;
            let _ = disconnect(&mut s, true, false).await;
            eprintln!("[daemon] shutdown 命令，退出");
            std::process::exit(0);
        }
        other => Response::err(format!("未知命令：{other}")),
    }
}

/// 连接意外中断/重连失败后，在后台按退避间隔继续重试恢复。
/// 仅在配置仍标记为「应保持连接」（was_connected）时执行，用户主动断开则不重试。
fn spawn_reconnect_retry(state: Arc<Mutex<State>>, label: &'static str) {
    tokio::spawn(async move {
        const DELAYS: &[u64] = &[5, 10, 20, 30, 60];
        for (i, secs) in DELAYS.iter().enumerate() {
            tokio::time::sleep(Duration::from_secs(*secs)).await;
            let cfg = match Config::load() {
                Ok(c) => c,
                Err(_) => return,
            };
            if !cfg.was_connected {
                return;
            }
            let mode = cfg.last_mode.clone().unwrap_or_else(|| "smart".into());
            let mut s = state.lock().await;
            if s.conn.is_some() {
                return;
            }
            match connect(&mut s, json!({ "mode": mode })).await {
                Ok(_) => {
                    log(&format!("{label}自动重连成功（第 {} 次重试）", i + 1));
                    return;
                }
                Err(e) => log(&format!(
                    "{label}自动重连失败（第 {} 次重试）: {e:#}",
                    i + 1
                )),
            }
        }
        log(&format!("{label}自动重连多次失败，停止重试"));
    });
}

/// 更新公开规则库；apply=true 且当前已连接时自动重连使新规则生效
async fn update_rules(state: &Arc<Mutex<State>>, apply: bool) -> Result<Value> {
    let _guard = RULES_UPDATE_LOCK.lock().await;
    let data = crate::rules::update().await?;
    let mut reconnected = false;
    let mut reconnect_error: Option<String> = None;
    if apply {
        let mut s = state.lock().await;
        if s.conn.is_some() {
            let mode = Config::load()
                .map(|c| c.last_mode.unwrap_or_else(|| "smart".into()))
                .unwrap_or_else(|_| "smart".into());
            match connect(&mut s, json!({ "mode": mode })).await {
                Ok(_) => reconnected = true,
                Err(e) => {
                    reconnect_error = Some(format!("{e:#}"));
                    log(&format!("规则库已更新，但自动重连失败: {e:#}"));
                    drop(s);
                    spawn_reconnect_retry(state.clone(), "规则库更新后");
                }
            }
        }
    }
    Ok(json!({
        "direct_domains": data.direct_domains.len(),
        "proxy_domains": data.proxy_domains.len(),
        "direct_ips": data.direct_ips.len(),
        "proxy_ips": data.proxy_ips.len(),
        "updated_at": data.updated_at,
        "reconnected": reconnected,
        "reconnect_error": reconnect_error,
    }))
}

fn platform_os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(windows) {
        "Windows"
    } else {
        "Linux"
    }
}

async fn connect(state: &mut State, args: Value) -> Result<Value> {
    if state.engine.is_some() {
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
    // 与浏览器扩展一致：linkNode 取节点列表 → linkStart 返回带 Basic 认证的 HTTPS 代理入口
    let nodes = api
        .pac_link_node(line.id, &cfg.model, platform_os_name(), &cfg.os_version)
        .await?;
    if nodes.is_empty() {
        bail!("线路 {} 没有可用节点", line.display_name());
    }
    let speed_payload: Vec<Value> = nodes
        .iter()
        .map(|n| json!({ "ip": n.url, "cost": 200, "size": 5120 }))
        .collect();
    let speed = serde_json::to_string(&speed_payload)?;
    let proxy_info = api.pac_link_start(&speed).await?;
    if proxy_info.domain.is_empty() || proxy_info.port == 0 {
        bail!("linkStart 未返回有效的代理入口");
    }
    let link_key = proxy_info.link_key.clone();
    let auth = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", proxy_info.username, proxy_info.password));
    let upstream = UpstreamProxy {
        host: proxy_info.domain.clone(),
        port: proxy_info.port,
        auth_header: format!("Basic {auth}"),
    };

    let res: Result<Value> = async {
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

        let pac_rule_domains = if global {
            Vec::new()
        } else {
            match api.pac_rules().await {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("[daemon] 扩展分流域名拉取失败: {e:#}");
                    Vec::new()
                }
            }
        };

        let rules = if cfg.rules_enabled {
            crate::rules::load_for_connect()
        } else {
            None
        };
        if let Some(r) = rules.as_ref() {
            eprintln!(
                "[daemon] 使用规则库：直连域名 {} / 代理域名 {} / 直连 IP {}",
                r.direct_domains.len(),
                r.proxy_domains.len(),
                r.direct_ips.len()
            );
        }

        let route_rules = engine::build_route_rules(RuleInput {
            manual_direct: &cfg.direct_domains,
            manual_proxy: &cfg.proxy_domains,
            api_host: &api_host,
            pac: pac.as_ref(),
            global,
            rules: rules.as_ref(),
            pac_rule_domains: &pac_rule_domains,
        });
        eprintln!(
            "[daemon] 本地代理引擎启动：直连域名 {} / 代理域名 {}，上游 {}:{}",
            route_rules.direct_domains.len(),
            route_rules.proxy_domains.len(),
            proxy_info.domain,
            proxy_info.port
        );
        let handle = engine::start(port, socks, upstream, route_rules).await?;

        let sysproxy = match SystemProxy::set(port, socks) {
            Ok(p) => Some(p),
            Err(e) => {
                eprintln!("[daemon] 系统代理设置失败: {e:#}");
                None
            }
        };

        state.engine = Some(handle);
        state.sysproxy = sysproxy;
        state.http_port = port;
        state.socks_port = socks;
        state.conn = Some(json!({
            "line_id": line.id,
            "line_name": line.display_name(),
            "node": format!("{}:{}", proxy_info.domain, proxy_info.port),
            "mode": if global { "global" } else { "smart" },
            "since": now_secs(),
        }));

        // 记录最近使用的线路、模式和连接状态（供自动重连）
        cfg.last_line = Some(line.id);
        cfg.last_link_key = Some(link_key.clone());
        cfg.mix_port = Some(port);
        cfg.last_mode = Some(if global { "global".into() } else { "smart".into() });
        cfg.was_connected = true;
        let _ = cfg.save();

        Ok(state.status())
    }
    .await;

    if res.is_err() {
        // 连接失败时结束服务端会话，避免残留占用设备连接数
        let _ = api.pac_link_end().await;
    }
    res
}

async fn disconnect(state: &mut State, notify_server: bool, user_requested: bool) -> Result<()> {
    if let Some(e) = state.engine.take() {
        e.stop().await;
    }
    if let Some(p) = state.sysproxy.as_mut() {
        p.clear();
    }
    state.sysproxy = None;
    state.conn = None;

    if notify_server
        && let Ok(cfg) = Config::load()
            && !cfg.token.is_empty()
                && let Ok(api) = Api::new(
                    &cfg.base_url,
                    &cfg.device_id,
                    &cfg.os_version,
                    Some(cfg.token.clone()),
                )
                {
                    let _ = api.pac_link_end().await;
                }

    // 用户主动断开 → 关闭自动重连；进程信号退出（更新/崩溃）→ 保留标记
    if user_requested
        && let Ok(mut cfg) = Config::load() {
            cfg.was_connected = false;
            let _ = cfg.save();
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
