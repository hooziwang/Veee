use crate::api::Node;

/// 生成 mihomo 配置（YAML）
pub fn build_config(node: &Node, port: u16, pac: Option<&crate::api::Pac>, global: bool) -> String {
    let server = node.server();
    let sport = node.server_port();
    let host = if node.domain.is_empty() {
        String::new()
    } else {
        node.domain.clone()
    };
    let path = if node.path.is_empty() {
        "/".to_string()
    } else {
        node.path.clone()
    };
    let mut ws_headers = String::new();
    if !host.is_empty() {
        ws_headers = format!("      headers:\n        Host: {host}\n");
    }
    let tls_lines = if host.is_empty() {
        "    tls: true\n".to_string()
    } else {
        format!("    tls: true\n    servername: {host}\n")
    };
    let skip_verify = if node.insecure {
        "    skip-cert-verify: true\n"
    } else {
        ""
    };
    // Veee 内核的 ClientHello 只带 http/1.1；nginx 的 h2 不支持 WebSocket 升级
    let alpn = "    alpn:\n      - http/1.1\n";

    let (mode, rules) = if global {
        ("rule".to_string(), "  - MATCH,PROXY\n".to_string())
    } else if let Some(pac) = pac {
        let mut r = String::new();
        let push = |r: &mut String, group: &crate::api::PacGroup, action: &str| {
            for s in &group.suffix {
                r.push_str(&format!("  - DOMAIN-SUFFIX,{s},{action}\n"));
            }
            for k in &group.keyword {
                r.push_str(&format!("  - DOMAIN-KEYWORD,{k},{action}\n"));
            }
            for ip in &group.ip {
                r.push_str(&format!("  - IP-CIDR,{ip},{action},no-resolve\n"));
            }
        };
        push(&mut r, &pac.reject, "REJECT");
        // 直连优先，其余走代理
        push(&mut r, &pac.direct, "DIRECT");
        push(&mut r, &pac.proxy, "PROXY");
        r.push_str("  - MATCH,PROXY\n");
        ("rule".to_string(), r)
    } else {
        ("rule".to_string(), "  - MATCH,PROXY\n".to_string())
    };

    let rules_section = if rules.is_empty() {
        String::new()
    } else {
        format!("rules:\n{rules}")
    };

    // 目前观测到的节点均为 VMess over WebSocket（alterId 默认 4）
    format!(
        r#"mixed-port: {port}
allow-lan: false
mode: {mode}
log-level: debug
ipv6: false
proxies:
  - name: veee
    type: vmess
    server: {server}
    port: {sport}
    uuid: {uuid}
    alterId: 0
    cipher: auto
{tls_lines}{skip_verify}{alpn}    network: ws
    ws-opts:
      path: {path}
{ws_headers}    udp: true
proxy-groups:
  - name: PROXY
    type: select
    proxies: [veee]
{rules_section}"#,
        port = port,
        mode = mode,
        server = server,
        sport = sport,
        uuid = node.password,
        tls_lines = tls_lines,
        skip_verify = skip_verify,
        alpn = alpn,
        path = path,
        ws_headers = ws_headers,
        rules_section = rules_section,
    )
}

