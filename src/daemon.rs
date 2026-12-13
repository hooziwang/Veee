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
        let global = Config::load().map(|c| c.auto_switch).unwrap_or(true);
        let conn_no_switch = self
            .conn
            .as_ref()
            .and_then(|c| c["no_switch"].as_bool())
            .unwrap_or(false);
        json!({
            "connected": self.conn.is_some(),
            "conn": self.conn,
            "http_port": self.http_port,
            "socks_port": self.socks_port,
            "system_proxy": self.sysproxy.is_some(),
            "auto_switch": global && !conn_no_switch,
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
                    "no_switch": cfg.last_conn_no_switch,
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
                        let ns = Config::load()
                            .map(|c| c.last_conn_no_switch)
                            .unwrap_or(false);
                        match connect(&mut s, json!({"no_switch": ns})).await {
                            Ok(_) => log("内核退出后自动重连成功"),
                            Err(e) => log(&format!("内核退出后自动重连失败: {e:#}")),
                        }
                    }
                }
            }
        });
    }

    // 线路健康监控：连接中但代理不可用时，自动热切换到可用线路
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut failures: u32 = 0;
            let mut last_switch = Instant::now() - Duration::from_secs(300);
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                // 短锁取端口
                let port = {
                    let s = st.lock().await;
                    if s.conn.is_none() {
                        failures = 0;
                        continue;
                    }
                    s.http_port
                };
                // 不持锁探测
                let ok = probe_via_proxy(port).await;
                let mut s = st.lock().await;
                if s.conn.is_none() {
                    failures = 0;
                    continue;
                }
                if ok {
                    if failures > 0 {
                        log("线路探测恢复正常");
                    }
                    failures = 0;
                    continue;
                }
                failures += 1;
                if failures < 2 {
                    log("线路探测失败（1/2），继续观察");
                    continue;
                }
                // 自动切换开关检查（全局设置 + 本次连接覆盖）
                let cfg_now = Config::load().unwrap_or_default();
                let conn_no_switch = s
                    .conn
                    .as_ref()
                    .and_then(|c| c["no_switch"].as_bool())
                    .unwrap_or(false);
                if !cfg_now.auto_switch || conn_no_switch {
                    if failures == 2 {
                        log("线路不可用（自动切换已禁用，保持当前线路）");
                    }
                    continue;
                }
                if last_switch.elapsed() < Duration::from_secs(90) {
                    log("线路仍不可用，但切换冷却中");
                    continue;
                }
                log(&format!("线路连续 {failures} 次探测失败，开始自动切换"));
                let t0 = Instant::now();
                match switch_line(&mut s).await {
                    Ok(name) => {
                        log(&format!(
                            "已自动切换到线路：{name}（耗时 {:.1}s）",
                            t0.elapsed().as_secs_f64()
                        ));
                        failures = 0;
                    }
                    Err(e) => log(&format!("自动切换失败：{e:#}")),
                }
                last_switch = Instant::now();
            }
        });
    }

    // 后台线路测速：每 3 分钟测一条推荐线路的延迟（临时内核，不打断主连接）
    {
        let st = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let mut idx = 0usize;
            loop {
                let (port, cur_id) = {
                    let s = st.lock().await;
                    if s.conn.is_none() {
                        continue;
                    }
                    (
                        s.http_port,
                        s.conn.as_ref().and_then(|c| c["line_id"].as_u64()),
                    )
                };
                if !probe_via_proxy(port).await {
                    continue;
                }
                let cfg = match Config::load() {
                    Ok(c) => c,
                    Err(_) => continue,
                };
                if cfg.token.is_empty() {
                    continue;
                }
                let api = match Api::new(
                    &cfg.base_url,
                    &cfg.device_id,
                    &cfg.os_version,
                    Some(cfg.token.clone()),
                ) {
                    Ok(a) => a,
                    Err(_) => continue,
                };
                let lines = match api.lines().await {
                    Ok(l) => l,
                    Err(_) => continue,
                };
                let candidates: Vec<_> = lines
                    .iter()
                    .filter(|l| l.auto || l.recommend)
                    .filter(|l| Some(l.id) != cur_id)
                    .cloned()
                    .collect();
                if candidates.is_empty() {
                    continue;
                }
                let line = candidates[idx % candidates.len()].clone();
                idx += 1;
                match measure_line(&api, &cfg, &line).await {
                    Ok(rtt) => {
                        let mut t = crate::latency::Table::load();
                        t.record_ok(line.id, rtt);
                        t.save();
                        log(&format!("测速：{} RTT {}ms", line.display_name(), rtt));
                    }
                    Err(e) => {
                        let mut t = crate::latency::Table::load();
                        t.record_fail(line.id);
                        t.save();
                        log(&format!("测速：{} 不可用（{e:#}）", line.display_name()));
                    }
                }
                tokio::time::sleep(Duration::from_secs(180)).await;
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
    let no_switch = args
        .get("no_switch")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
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
    k.connect(&node, global, pac.as_ref(), &api_host, socks, port)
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
        "no_switch": no_switch,
    }));

    // 记录最近使用的线路、模式和连接状态（供自动重连）
    cfg.last_line = Some(line.id);
    cfg.last_link_key = Some(node.link_key.clone());
    cfg.mix_port = Some(port);
    cfg.last_mode = Some(if global { "global".into() } else { "smart".into() });
    cfg.last_conn_no_switch = no_switch;
    cfg.was_connected = true;
    let _ = cfg.save();

    Ok(state.status())
}

/// 通过本地代理探测外网连通性（目标在代理规则内，必定走代理）。
/// 用系统 curl 而非 reqwest：reqwest 的代理实现与 Veee 内核的 CONNECT 入站不兼容，
/// 会导致探测永远失败（实测）；curl 与手动测试行为一致。
async fn probe_via_proxy(port: u16) -> bool {
    let out = tokio::process::Command::new("curl")
        .args([
            "-x",
            &format!("http://127.0.0.1:{port}"),
            "-s",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            "--max-time",
            "5",
            "https://www.google.com/generate_204",
        ])
        .output()
        .await;
    match out {
        Ok(o) => {
            let code = String::from_utf8_lossy(&o.stdout).trim().to_string();
            code == "204" || code == "200"
        }
        Err(_) => false,
    }
}

/// 用临时内核测一条线路的 RTT（不影响主连接）
async fn measure_line(
    api: &Api,
    cfg: &Config,
    line: &crate::api::Line,
) -> Result<u64> {
    let node = api.link_begin(line.id, &cfg.model).await?;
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
    let res = async {
        k.connect(&node, true, None, &api_host, 25457, 25456).await?;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let mut rtts: Vec<u64> = Vec::new();
        for _ in 0..3 {
            let t0 = Instant::now();
            if probe_via_proxy(25456).await {
                rtts.push(t0.elapsed().as_millis() as u64);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        if rtts.is_empty() {
            anyhow::bail!("探测全部失败");
        }
        rtts.sort();
        Ok(rtts[rtts.len() / 2])
    }
    .await;
    let _ = k.stop().await;
    let _ = api.link_end(&node.link_key).await;
    res
}

/// 带重试的探测（新链路建立需要时间，单次失败不足以判定）
async fn probe_with_retry(port: u16, attempts: u32) -> bool {
    for i in 0..attempts {
        if probe_via_proxy(port).await {
            return true;
        }
        if i + 1 < attempts {
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }
    false
}

/// 自动切换：按官方推荐优先的顺序尝试候选线路，内核热切换（不重启内核、端口不变）
async fn switch_line(state: &mut State) -> Result<String> {
    let mut cfg = Config::load()?;
    let api = Api::new(
        &cfg.base_url,
        &cfg.device_id,
        &cfg.os_version,
        Some(cfg.token.clone()),
    )?;
    let lines = api.lines().await?;
    let current_id = state
        .conn
        .as_ref()
        .and_then(|c| c["line_id"].as_u64());
    let mode = state
        .conn
        .as_ref()
        .and_then(|c| c["mode"].as_str())
        .unwrap_or("smart")
        .to_string();
    let global = mode == "global";
    let pac = if global {
        None
    } else {
        api.rules().await.ok()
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
    let (port, socks) = (state.http_port, state.socks_port);
    let old_link_key = cfg.last_link_key.clone();
    let old_line_id = current_id;

    // 候选排序：质量表实测 RTT（最快优先）> 推荐+自动 > 自动 > 其他 > 最近失败
    let table = crate::latency::Table::load();
    let mut candidates: Vec<crate::api::Line> = lines
        .iter()
        .filter(|l| Some(l.id) != current_id)
        .cloned()
        .collect();
    candidates.sort_by_key(|l| {
        if let Some(rtt) = table.fresh_rtt(l.id) {
            (0u64, rtt)
        } else if table.recently_failed(l.id) {
            (4u64, 0u64)
        } else if l.recommend && l.auto {
            (1u64, 0u64)
        } else if l.auto {
            (2u64, 0u64)
        } else {
            (3u64, 0u64)
        }
    });

    let kernel = state
        .kernel
        .as_mut()
        .ok_or_else(|| anyhow::anyhow!("内核未运行"))?;

    let mut last_err = String::from("无候选线路");
    for line in candidates.iter().take(2) {
        let node = match api.link_begin(line.id, &cfg.model).await {
            Ok(n) => n,
            Err(e) => {
                last_err = format!("{}: {e:#}", line.display_name());
                continue;
            }
        };
        // 内核不支持在已连接状态下直接 connect：先断开旧节点再连新节点
        let _ = kernel.rpc_disconnect().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Err(e) = kernel
            .connect(&node, global, pac.as_ref(), &api_host, socks, port)
            .await
        {
            last_err = format!("{}: {e:#}", line.display_name());
            continue;
        }
        // 内核已连上新节点：先乐观更新状态（即使探测尚未通过，状态也要与实际一致）
        state.conn = Some(json!({
            "line_id": line.id,
            "line_name": line.display_name(),
            "node": format!("{}:{}", node.server(), node.server_port()),
            "mode": if global { "global" } else { "smart" },
            "since": now_secs(),
        }));
        cfg.last_line = Some(line.id);
        cfg.last_link_key = Some(node.link_key.clone());
        cfg.last_mode = Some(if global { "global".into() } else { "smart".into() });
        cfg.was_connected = true;
        let _ = cfg.save();

        // 新链路建立需要时间：等待 + 最多 4 次探测
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if !probe_with_retry(port, 4).await {
            last_err = format!("{}: 切换后探测未通过（状态已更新，继续尝试）", line.display_name());
            continue;
        }
        // 异步结束旧会话（不影响切换）
        if let Some(key) = old_link_key {
            if Some(line.id) != old_line_id {
                let api2 = Api::new(
                    &cfg.base_url,
                    &cfg.device_id,
                    &cfg.os_version,
                    Some(cfg.token.clone()),
                );
                if let Ok(a) = api2 {
                    tokio::spawn(async move {
                        let _ = a.link_end(&key).await;
                    });
                }
            }
        }
        let rtt_note = table
            .fresh_rtt(line.id)
            .map(|r| format!("，RTT {r}ms"))
            .unwrap_or_default();
        return Ok(format!("{}{}", line.display_name(), rtt_note));
    }
    bail!("{last_err}")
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
