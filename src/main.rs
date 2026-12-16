mod api;
mod config;
mod daemon;
mod engine;
mod ipc;
mod kernel;
mod proxy;
mod rules;

use anyhow::{anyhow, bail, Context, Result};
use api::{Api, Line, Node};
use base64::Engine;
use clap::{Parser, Subcommand};
use config::Config;
use kernel::build_config;

#[derive(Parser)]
#[command(
    name = "veee",
    version = env!("VEEE_VERSION"),
    about = "Veee 代理命令行客户端（后台服务模式）",
    disable_version_flag = true
)]
struct Cli {
    /// 打印版本号
    #[arg(short = 'v', long = "version", action = clap::ArgAction::Version, help = "打印版本号")]
    version: Option<bool>,
    /// 兼容大写 -V
    #[arg(short = 'V', action = clap::ArgAction::Version, hide = true)]
    version_upper: Option<bool>,
    /// 覆盖 API 地址（默认 https://cdn.kisslucky.com:9527）
    #[arg(long, global = true, env = "VEEE_BASE")]
    base: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 连接线路（自动启动后台服务，关闭窗口不会断开）
    #[command(visible_aliases = ["c", "up"])]
    Connect {
        /// 线路 ID 或名称关键词
        #[arg(short, long)]
        line: Option<String>,
        /// 本地 HTTP 代理端口（SOCKS 用 port+1）
        #[arg(short, long)]
        port: Option<u16>,
        /// 分流模式：smart（默认，按官方规则）/ global
        #[arg(long, default_value = "smart")]
        mode: String,
    },
    /// 断开连接并恢复系统代理（后台服务继续运行）
    #[command(visible_aliases = ["d", "down"])]
    Disconnect,
    /// 查看后台服务与连接状态
    #[command(visible_aliases = ["s", "st"])]
    Status,
    /// 启动后台服务（安装到 launchd，开机自启）
    #[command(visible_aliases = ["on", "serve"])]
    Start,
    /// 停止后台服务并恢复系统代理
    #[command(visible_aliases = ["off", "halt"])]
    Stop,
    /// 退出登录（断开连接并清除本地 token）
    #[command(visible_aliases = ["lo", "out"])]
    Logout,
    /// 登录（手机号 + 密码），或导入已有 token
    #[command(visible_alias = "l")]
    Login {
        #[arg(long)]
        email: Option<String>,
        #[arg(long)]
        phone: Option<String>,
        #[arg(long)]
        password: Option<String>,
        #[arg(long)]
        token: Option<String>,
    },
    /// 查看账号信息
    #[command(visible_alias = "i")]
    Info,
    /// 列出可用线路
    #[command(visible_aliases = ["ls", "list"])]
    Lines {
        #[arg(long)]
        json: bool,
    },
    /// 导出节点（临时有效）
    #[command(visible_aliases = ["x", "ex"])]
    Export {
        #[arg(short, long)]
        line: Option<String>,
        #[arg(long, default_value = "vmess")]
        format: String,
    },
    /// 显示本机设备指纹
    #[command(visible_alias = "dev")]
    Device,
    /// 强制恢复系统代理（异常残留时使用）
    #[command(visible_aliases = ["po", "cleanup"])]
    ProxyOff,
    /// 管理本机直连域名（这些域名不走代理，直接连接）
    #[command(visible_alias = "bypass")]
    Direct {
        #[command(subcommand)]
        action: DirectAction,
    },
    /// 管理手工代理域名（强制走代理，优先于公共规则库）
    #[command(visible_alias = "px")]
    Proxy {
        #[command(subcommand)]
        action: DirectAction,
    },
    /// 管理公开分流规则库（默认 Loyalsoldier/clash-rules，每日更新）
    Rules {
        #[command(subcommand)]
        action: RulesAction,
    },
    /// 内部：后台服务进程
    #[command(hide = true)]
    Daemon,
}

#[derive(Subcommand)]
enum DirectAction {
    /// 添加域名（后缀匹配，同时覆盖其子域名；如 dmit.io）
    Add { domains: Vec<String> },
    /// 移除域名（别名 rm）
    #[command(visible_alias = "rm")]
    Remove { domains: Vec<String> },
    /// 列出所有域名
    List,
}

#[derive(Subcommand)]
enum RulesAction {
    /// 从 GitHub 下载/更新公开规则库并缓存（连接中会自动重连生效）
    Update,
    /// 查看规则库状态
    Status,
    /// 启用公开规则库
    On,
    /// 停用公开规则库（仅用手工列表与服务端规则）
    Off,
    /// 自动更新开关与时间：veee rules auto [on|off] [--at HH:MM]
    Auto {
        /// on 或 off（省略则只查看/修改时间）
        state: Option<String>,
        /// 每天更新时间（本地 HH:MM，如 00:00）
        #[arg(long)]
        at: Option<String>,
    },
}

fn base_of(base: &Option<String>, cfg: &Config) -> String {
    base.clone().unwrap_or_else(|| cfg.base_url.clone())
}

fn api_of(cfg: &Config, base: &str) -> Result<Api> {
    Api::new(base, &cfg.device_id, &cfg.os_version, Some(cfg.token.clone()))
}

#[cfg(windows)]
fn init_windows_console() {
    // rpassword 等组件直接向控制台写入 UTF-8 字节，Windows PowerShell 默认
    // 代码页是 GBK(936)，会把中文提示显示成乱码；切到 UTF-8(65001) 修复。
    unsafe extern "system" {
        fn SetConsoleOutputCP(code_page: u32) -> i32;
    }
    unsafe {
        SetConsoleOutputCP(65001);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    #[cfg(windows)]
    init_windows_console();
    #[cfg(unix)]
    unsafe {
        // 让 `veee lines | head` 之类的管道提前关闭时不 panic
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let base = cli.base;
    match cli.cmd {
        Cmd::Connect { line, port, mode } => cmd_connect(&base, line, port, &mode).await,
        Cmd::Disconnect => cmd_disconnect().await,
        Cmd::Status => cmd_status().await,
        Cmd::Start => {
            ipc::ensure_daemon().await?;
            let mgr = if cfg!(target_os = "macos") {
                "launchd"
            } else if cfg!(target_os = "linux") {
                "systemd --user"
            } else {
                "后台进程"
            };
            println!("后台服务已启动（{mgr} 管理）");
            Ok(())
        }
        Cmd::Stop => cmd_stop().await,
        Cmd::Daemon => daemon::run().await,
        Cmd::Logout => cmd_logout().await,
        Cmd::Login { email, phone, password, token } => {
            cmd_login(&base, email, phone, password, token).await
        }
        Cmd::Info => cmd_info(&base).await,
        Cmd::Lines { json } => cmd_lines(&base, json).await,
        Cmd::Export { line, format } => cmd_export(&base, line, &format).await,
        Cmd::Device => cmd_device(),
        Cmd::ProxyOff => proxy::clear_all(),
        Cmd::Direct { action } => cmd_domain_list(action, true).await,
        Cmd::Proxy { action } => cmd_domain_list(action, false).await,
        Cmd::Rules { action } => cmd_rules(action).await,
    }
}

// ---------- 后台服务 ----------

async fn cmd_connect(
    base: &Option<String>,
    line: Option<String>,
    port: Option<u16>,
    mode: &str,
) -> Result<()> {
    if let Some(b) = base {
        let mut cfg = Config::load()?;
        if cfg.base_url != *b {
            cfg.base_url = b.clone();
            cfg.save()?;
        }
    }
    let cfg = Config::load()?;
    require_token(&cfg)?;
    ipc::ensure_daemon().await?;
    let mut args = serde_json::json!({ "mode": mode });
    if let Some(l) = line {
        args["line"] = serde_json::json!(l);
    }
    if let Some(p) = port {
        args["port"] = serde_json::json!(p);
    }
    let st = ipc::call("connect", Some(args)).await?;
    print_status(&st);
    println!("\n后台服务在运行，关闭本窗口不影响连接。");
    println!("  查看状态：veee status");
    println!("  断开连接：veee disconnect");
    println!("  停止服务：veee stop");
    Ok(())
}

async fn cmd_disconnect() -> Result<()> {
    if !ipc::ping().await {
        bail!("后台服务未运行（veee start 启动，veee status 查看）");
    }
    ipc::call("disconnect", None).await?;
    println!("已断开，系统代理已恢复（后台服务继续运行）");
    Ok(())
}

async fn cmd_status() -> Result<()> {
    // 直接发送 status 请求（带超时）：daemon 正忙于重连/更新规则库时，
    // 800ms 的 ping 探测可能超时，不能据此误报「后台服务未运行」。
    match tokio::time::timeout(
        std::time::Duration::from_secs(45),
        ipc::call("status", None),
    )
    .await
    {
        Ok(Ok(st)) => {
            print_status(&st);
            Ok(())
        }
        Ok(Err(e)) => {
            let msg = format!("{e:#}");
            if msg.contains("无法连接后台服务") {
                println!("后台服务未运行。执行 veee start 或 veee connect 启动。");
                Ok(())
            } else {
                Err(e)
            }
        }
        Err(_) => {
            println!("后台服务响应超时（可能正在重连或更新规则库），请稍后重试。");
            Ok(())
        }
    }
}

async fn cmd_stop() -> Result<()> {
    ipc::uninstall()?;
    // 等 launchd 服务真正卸载完成（bootout 是异步的，否则紧接着的 on 会撞上时序）
    for _ in 0..50 {
        if !ipc::is_loaded() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    for _ in 0..30 {
        if !ipc::ping().await {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // 只停止服务，保留连接状态标记：更新后 vee on 会自动恢复连接。
    // 若确实不想再连接，请先 vee d 断开（会清除标记）。
    println!("后台服务已停止，系统代理已恢复");
    println!("（连接状态已保留：veee on 会自动恢复；如需彻底断开请先 vee d）");
    Ok(())
}

fn print_status(s: &serde_json::Value) {
    if s["connected"].as_bool().unwrap_or(false) {
        let c = &s["conn"];
        println!("● 已连接");
        println!(
            "  线路    : {} (id {})",
            c["line_name"].as_str().unwrap_or("?"),
            c["line_id"].as_u64().unwrap_or(0)
        );
        println!("  节点    : {}", c["node"].as_str().unwrap_or("?"));
        println!(
            "  模式    : {}",
            if c["mode"].as_str() == Some("global") { "全局" } else { "智能分流" }
        );
        println!(
            "  代理    : HTTP 127.0.0.1:{} / SOCKS5 127.0.0.1:{}",
            s["http_port"], s["socks_port"]
        );
        println!(
            "  系统代理: {}",
            if s["system_proxy"].as_bool().unwrap_or(false) { "已设置" } else { "未设置" }
        );
        if let Some(since) = c["since"].as_u64() {
            let dt = chrono::DateTime::from_timestamp(since as i64, 0)
                .map(|d| d.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            println!("  连接于  : {dt}");
        }
    } else {
        println!("○ 未连接（后台服务运行中）");
        println!("  开始连接：veee connect");
    }
    if let Some(up) = s["daemon_uptime"].as_u64() {
        println!("  服务运行: {}", human_duration(up));
    }
}

fn human_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分 {} 秒", secs / 60, secs % 60)
    } else {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

// ---------- 直接命令（不经过后台服务） ----------

async fn cmd_login(
    base: &Option<String>,
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    token: Option<String>,
) -> Result<()> {
    let mut cfg = Config::load()?;
    let base = base_of(base, &cfg);

    if let Some(t) = token {
        cfg.token = t;
        cfg.base_url = base;
        cfg.save()?;
        let api = api_of(&cfg, &cfg.base_url.clone())?;
        match api.info().await {
            Ok(_) => println!("登录态已保存并验证通过"),
            Err(e) => println!("警告：token 已保存，但验证失败：{e}"),
        }
        return Ok(());
    }

    let is_email = email.is_some();
    let account = phone
        .or(email)
        .ok_or_else(|| anyhow!("请用 --phone（推荐）或 --email 指定账号"))?;
    // 密码不落命令行：--password > VEEE_PASSWORD > 交互式隐藏输入
    let password = match password {
        Some(p) if !p.is_empty() => p,
        _ => match std::env::var("VEEE_PASSWORD") {
            Ok(p) if !p.is_empty() => p,
            _ => {
                use std::io::IsTerminal;
                if !std::io::stdin().is_terminal() {
                    bail!("非交互环境无法输入密码，请设置 VEEE_PASSWORD 环境变量");
                }
                rpassword::prompt_password("密码（输入不回显）: ")
                    .context("读取密码失败")?
            }
        },
    };
    let api = Api::new(&base, &cfg.device_id, &cfg.os_version, None)?;
    let hostname = config::hostname();
    let os_type = format!("macOS {}", cfg.os_version);
    let (tok, ty) = match api.login(&account, &password, &hostname, &os_type).await {
        Ok(v) => v,
        Err(e) if is_email && e.to_string().contains("手机号") => {
            bail!("邮箱登录不被服务端支持，请改用 --phone 138xxxxxxxx 登录");
        }
        Err(e) => return Err(e),
    };
    cfg.token = tok;
    cfg.base_url = base;
    cfg.save()?;
    println!("登录成功（{ty}），登录态已保存到 {}", Config::path().display());
    Ok(())
}

async fn cmd_logout() -> Result<()> {
    // 有后台连接则先断开（恢复系统代理、结束服务端会话）
    if ipc::ping().await {
        let _ = ipc::call("disconnect", None).await;
    }
    let mut cfg = Config::load()?;
    if cfg.token.is_empty() {
        println!("当前未登录");
        return Ok(());
    }
    cfg.token.clear();
    cfg.last_link_key = None;
    cfg.last_line = None;
    cfg.save()?;
    println!("已退出登录，本地 token 已清除（设备指纹保留）");
    Ok(())
}

async fn cmd_info(base: &Option<String>) -> Result<()> {
    let cfg = Config::load()?;
    require_token(&cfg)?;
    let api = api_of(&cfg, &base_of(base, &cfg))?;
    let info = api.info().await?;
    let id = info.get("id").and_then(|v| v.as_u64());
    let is_vip = info.get("isVip").and_then(|v| v.as_i64()).unwrap_or(0);
    let expire = info.get("expire").and_then(|v| v.as_i64()).unwrap_or(0);
    let expired = info.get("expired").and_then(|v| v.as_bool()).unwrap_or(false);
    let ipinfo = info.get("ipInfo").cloned().unwrap_or(serde_json::Value::Null);
    println!("账号 ID : {}", id.map(|v| v.to_string()).unwrap_or_else(|| "-".into()));
    println!(
        "会员    : {}",
        match is_vip {
            1 => "VIP",
            2 => "SVip",
            _ => "免费",
        }
    );
    if expire > 0 {
        let dt = chrono::DateTime::from_timestamp(expire, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "-".into());
        println!("到期    : {dt}{}", if expired { "（已过期）" } else { "" });
    }
    let ip = ipinfo.get("ip").and_then(|v| v.as_str()).unwrap_or("-");
    let country = ipinfo.get("countryName").and_then(|v| v.as_str()).unwrap_or("-");
    println!("出口 IP : {} ({})", ip, country);
    Ok(())
}

async fn cmd_lines(base: &Option<String>, json: bool) -> Result<()> {
    let cfg = Config::load()?;
    require_token(&cfg)?;
    let api = api_of(&cfg, &base_of(base, &cfg))?;
    let lines = api.lines().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&lines)?);
        return Ok(());
    }
    // 按显示宽度对齐（中文占 2 列），列宽自适应
    fn pad(s: &str, width: usize) -> String {
        let w = unicode_width::UnicodeWidthStr::width(s);
        if w >= width {
            s.to_string()
        } else {
            format!("{}{}", s, " ".repeat(width - w))
        }
    }
    let id_w = 5;
    let name_w = lines
        .iter()
        .map(|l| unicode_width::UnicodeWidthStr::width(l.display_name().as_str()))
        .max()
        .unwrap_or(8)
        .max(6);
    let country_w = 4;
    println!(
        "{} {} {} 标记",
        pad("ID", id_w),
        pad("线路", name_w),
        pad("地区", country_w)
    );
    for l in &lines {
        let mut marks = Vec::new();
        if l.recommend {
            marks.push("推荐");
        }
        if l.auto {
            marks.push("自动");
        }
        if l.svip {
            marks.push("SVip");
        }
        println!(
            "{} {} {} {}",
            pad(&l.id.to_string(), id_w),
            pad(&l.display_name(), name_w),
            pad(&l.country.to_uppercase(), country_w),
            marks.join(",")
        );
    }
    println!("\n共 {} 条线路", lines.len());
    Ok(())
}

async fn cmd_export(base: &Option<String>, line: Option<String>, format: &str) -> Result<()> {
    let mut cfg = Config::load()?;
    require_token(&cfg)?;
    // 同一设备新的 linkBegin 会使正在使用的连接在服务端失效，已连接时禁止导出
    if let Ok(Ok(st)) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        ipc::call("status", None),
    )
    .await
        && st["connected"].as_bool().unwrap_or(false) {
            bail!("当前已连接 veee，导出节点会打断正在使用的连接；请先执行 veee disconnect 再导出");
        }
    let api = api_of(&cfg, &base_of(base, &cfg))?;
    let line = api.pick_line(line.as_deref(), cfg.last_line).await?;
    let node = api.link_begin(line.id, &cfg.model).await?;
    // 导出后结束会话，避免占用连接数
    api.link_end(&node.link_key).await.ok();
    cfg.last_line = Some(line.id);
    cfg.save()?;
    match format {
        "vmess" => println!("{}", vmess_url(&line, &node)),
        "clash" | "mihomo" => print!("{}", build_config(&node, 17890, None, true)),
        "json" => println!("{}", serde_json::to_string_pretty(&node)?),
        other => bail!("未知格式 {other}（支持 vmess / clash / json）"),
    }
    Ok(())
}

fn cmd_device() -> Result<()> {
    let cfg = Config::load()?;
    println!("deviceId : {}", cfg.device_id);
    println!("model    : {}", cfg.model);
    println!("osVersion: {}", cfg.os_version);
    println!("hostname : {}", config::hostname());
    println!("config   : {}", Config::path().display());
    Ok(())
}

/// 规范化用户输入的域名：小写、去掉协议/路径/端口，再按规则的域名校验逻辑处理
fn normalize_domain(raw: &str) -> Option<String> {
    let s = raw.trim().to_lowercase();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(&s)
        .to_string();
    let s = s.split('/').next().unwrap_or("");
    let s = s.split(':').next().unwrap_or("");
    rules::normalize_domain(s)
}

async fn cmd_domain_list(action: DirectAction, is_direct: bool) -> Result<()> {
    let mut cfg = Config::load()?;
    let label = if is_direct { "直连" } else { "代理" };
    let cmd = if is_direct { "direct" } else { "proxy" };
    let example = if is_direct { "dmit.io" } else { "example.com" };
    match action {
        DirectAction::List => {
            let list = if is_direct { &cfg.direct_domains } else { &cfg.proxy_domains };
            if list.is_empty() {
                println!("（未设置{label}域名）");
            } else {
                for d in list {
                    println!("{d}");
                }
                println!("\n共 {} 个{label}域名", list.len());
            }
            return Ok(());
        }
        DirectAction::Add { domains } => {
            if domains.is_empty() {
                bail!("请指定要添加的域名，例如：veee {cmd} add {example}");
            }
            let list = if is_direct { &mut cfg.direct_domains } else { &mut cfg.proxy_domains };
            let mut added = Vec::new();
            for raw in &domains {
                let d = normalize_domain(raw).ok_or_else(|| anyhow!("无效域名：{raw}"))?;
                if !list.contains(&d) {
                    list.push(d.clone());
                    added.push(d);
                }
            }
            if added.is_empty() {
                println!("这些域名已在{label}列表中，无需修改");
                return Ok(());
            }
            cfg.save()?;
            println!("已添加{label}域名：{}", added.join(", "));
        }
        DirectAction::Remove { domains } => {
            if domains.is_empty() {
                bail!("请指定要移除的域名，例如：veee {cmd} remove {example}");
            }
            let list = if is_direct { &mut cfg.direct_domains } else { &mut cfg.proxy_domains };
            let mut removed = Vec::new();
            for raw in &domains {
                let Some(d) = normalize_domain(raw) else {
                    continue;
                };
                if let Some(pos) = list.iter().position(|x| *x == d) {
                    list.remove(pos);
                    removed.push(d);
                }
            }
            if removed.is_empty() {
                println!("{label}列表中没有这些域名，无需修改");
                return Ok(());
            }
            cfg.save()?;
            println!("已移除{label}域名：{}", removed.join(", "));
        }
    }
    // 正在连接时立即重连，让新规则生效
    if let Err(e) = reconnect_if_connected().await {
        println!("提示：重连失败（{e}），可手动执行 veee connect 使规则生效");
    }
    Ok(())
}

async fn cmd_rules(action: RulesAction) -> Result<()> {
    match action {
        RulesAction::Update => {
            let cfg = Config::load()?;
            let enabled = cfg.rules_enabled;
            println!("正在下载公开规则库（Loyalsoldier/clash-rules）…");
            if ipc::ping().await {
                let v = ipc::call(
                    "rules_update",
                    Some(serde_json::json!({ "apply": enabled })),
                )
                .await?;
                println!(
                    "规则库已更新：直连域名 {} 条 / 代理域名 {} 条 / 直连 IP {} 条",
                    v["direct_domains"], v["proxy_domains"], v["direct_ips"]
                );
                if !enabled {
                    println!("公开规则库当前已停用，新规则将在 veee rules on 启用后生效");
                } else if v["reconnected"].as_bool().unwrap_or(false) {
                    println!("已重新连接，新规则已生效");
                } else if let Some(e) = v["reconnect_error"].as_str() {
                    println!("提示：重连失败（{e}），可手动执行 veee connect 使规则生效");
                } else {
                    println!("当前未连接，新规则将在下次连接时生效");
                }
            } else {
                let data = rules::update().await?;
                println!(
                    "规则库已更新：直连域名 {} 条 / 代理域名 {} 条 / 直连 IP {} 条",
                    data.direct_domains.len(),
                    data.proxy_domains.len(),
                    data.direct_ips.len()
                );
                if !enabled {
                    println!("公开规则库当前已停用，新规则将在 veee rules on 启用后生效");
                } else {
                    println!("后台服务未运行，新规则将在下次连接时生效");
                }
            }
        }
        RulesAction::Status => {
            let cfg = Config::load()?;
            let data = rules::load()?;
            println!(
                "公开规则库  : {}",
                if cfg.rules_enabled { "已启用" } else { "已停用" }
            );
            if cfg.rules_auto_update {
                match rules::parse_hhmm(&cfg.rules_update_at) {
                    Some((h, m)) => {
                        let now = chrono::Local::now();
                        let updated_at = data.as_ref().map(|d| d.updated_at).unwrap_or(0);
                        let sched = rules::last_scheduled_at(now, h, m);
                        if updated_at < sched.timestamp() as u64 {
                            println!(
                                "自动更新    : 开启（每天 {:02}:{:02}，当前待更新）",
                                h, m
                            );
                        } else {
                            let next = rules::next_scheduled_at(now, h, m);
                            println!(
                                "自动更新    : 开启（每天 {:02}:{:02}，下次 {}）",
                                h,
                                m,
                                next.format("%m-%d %H:%M")
                            );
                        }
                    }
                    None => println!(
                        "自动更新    : 开启（时间格式无效：{}，应为 HH:MM）",
                        cfg.rules_update_at
                    ),
                }
            } else {
                println!("自动更新    : 关闭");
            }
            println!(
                "更新生效    : {}",
                if cfg.rules_auto_apply {
                    "更新后自动重连"
                } else {
                    "下次连接时生效"
                }
            );
            match data {
                None => {
                    println!("尚未下载，请运行：veee rules update");
                }
                Some(d) => {
                    let dt = chrono::DateTime::from_timestamp(d.updated_at as i64, 0)
                        .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                        .unwrap_or_else(|| "-".into());
                    println!("更新时间    : {dt}");
                    println!("来源        : Loyalsoldier/clash-rules (GitHub)");
                    println!("直连域名    : {} 条", d.direct_domains.len());
                    println!("代理域名    : {} 条", d.proxy_domains.len());
                    println!("直连 IP     : {} 条", d.direct_ips.len());
                    println!("代理 IP     : {} 条", d.proxy_ips.len());
                    if !d.raw_counts.is_empty() {
                        let raw: Vec<String> = d
                            .raw_counts
                            .iter()
                            .map(|(k, v)| format!("{k}={v}"))
                            .collect();
                        println!("原始条目    : {}", raw.join(", "));
                    }
                    println!("缓存文件    : {}", rules::cache_path().display());
                }
            }
            println!("手工直连    : {} 条（veee direct list）", cfg.direct_domains.len());
            println!("手工代理    : {} 条（veee proxy list）", cfg.proxy_domains.len());
        }
        RulesAction::On | RulesAction::Off => {
            let on = matches!(action, RulesAction::On);
            let mut cfg = Config::load()?;
            cfg.rules_enabled = on;
            cfg.save()?;
            println!("公开规则库已{}", if on { "启用" } else { "停用" });
            if let Err(e) = reconnect_if_connected().await {
                println!("提示：重连失败（{e}），可手动执行 veee connect 使规则生效");
            }
        }
        RulesAction::Auto { state, at } => {
            let mut cfg = Config::load()?;
            let mut changed = false;
            if let Some(s) = state.as_deref() {
                match s.to_ascii_lowercase().as_str() {
                    "on" | "enable" | "true" => {
                        cfg.rules_auto_update = true;
                        changed = true;
                    }
                    "off" | "disable" | "false" => {
                        cfg.rules_auto_update = false;
                        changed = true;
                    }
                    other => bail!(
                        "无效参数：{other}（用法：veee rules auto on|off [--at HH:MM]）"
                    ),
                }
            }
            if let Some(t) = at.as_deref() {
                let (h, m) = rules::parse_hhmm(t)
                    .ok_or_else(|| anyhow!("无效时间：{t}（格式应为 HH:MM，如 00:00）"))?;
                cfg.rules_update_at = format!("{h:02}:{m:02}");
                changed = true;
            }
            if changed {
                cfg.save()?;
                println!(
                    "自动更新已设置为：{}，每天 {}",
                    if cfg.rules_auto_update { "开启" } else { "关闭" },
                    cfg.rules_update_at
                );
                println!("后台服务会在 1 分钟内按新配置执行（无需重启）");
            } else {
                println!(
                    "自动更新    : {}",
                    if cfg.rules_auto_update { "开启" } else { "关闭" }
                );
                println!("更新时间    : 每天 {}", cfg.rules_update_at);
                println!(
                    "更新生效    : {}",
                    if cfg.rules_auto_apply {
                        "更新后自动重连"
                    } else {
                        "下次连接时生效"
                    }
                );
                println!("配置文件    : {}", Config::path().display());
            }
        }
    }
    Ok(())
}

/// 后台服务已连接时，按当前线路与模式重连一次以应用最新分流规则
async fn reconnect_if_connected() -> Result<()> {
    if !ipc::ping().await {
        return Ok(());
    }
    let st = ipc::call("status", None).await?;
    if !st["connected"].as_bool().unwrap_or(false) {
        return Ok(());
    }
    let cfg = Config::load()?;
    let mode = cfg.last_mode.clone().unwrap_or_else(|| "smart".into());
    ipc::call("connect", Some(serde_json::json!({ "mode": mode }))).await?;
    println!("已重新连接，分流规则已生效");
    Ok(())
}

fn require_token(cfg: &Config) -> Result<()> {
    if cfg.token.is_empty() {
        bail!("尚未登录，请先运行：veee login --phone <手机号> --password <密码>");
    }
    Ok(())
}

fn vmess_url(line: &Line, node: &Node) -> String {
    let obj = serde_json::json!({
        "v": "2",
        "ps": line.display_name(),
        "add": node.server(),
        "port": node.server_port(),
        "id": node.password,
        "aid": 4,
        "scy": "auto",
        "net": "ws",
        "type": "none",
        "host": node.domain,
        "path": node.path,
        "tls": "tls",
        "sni": node.domain
    });
    let raw = serde_json::to_string(&obj).unwrap_or_default();
    let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
    format!("vmess://{b64}")
}
