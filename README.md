# veee-cli

Veee 加速器的命令行客户端，**后台服务架构**。

```
veee connect / status / disconnect ──IPC(socket)──> launchd 后台服务（常驻）
                                                       ├─ Veee 内核（连接时启动）
                                                       ├─ 系统代理自动设置/清理
                                                       └─ 连接状态
```

## 特性

- **一次安装，常驻后台**：首次执行 `veee connect` / `veee start` 时自动把服务安装到
  launchd（`~/Library/LaunchAgents/com.veee-cli.daemon.plist`），开机自启、
  崩溃自动拉起。
- **关窗口不断线**：`veee connect` 只是给后台服务下命令，命令返回后连接保持。
- **系统代理全自动**：连接时自动设置所有网络服务的 HTTP/HTTPS/SOCKS 代理，
  断开/停止时自动恢复——无需任何手动操作。
- **状态随时可查**：`veee status` 显示线路、节点、端口、系统代理、运行时长。
- **救援**：`veee proxy-off` 一键恢复系统代理（极端情况下代理残留时使用）。

## 依赖

- Rust 1.85+（构建用）
- Veee 官方内核：首次运行自动从 Veee.app 复制到 `~/.local/share/veee-cli/`
  （复制后即使卸载 Veee.app 也能用）

## 构建安装

```sh
cargo build --release
cp target/release/veee-cli ~/.local/bin/veee
```

## 使用

```sh
# 登录（Veee 账号为手机号，邮箱路径服务端不支持）
veee login --phone 13800138000 --password '******'

# 连接（自动安装并启动后台服务；默认 smart 智能分流）
veee connect --line 香港
veee connect --line 397 --mode global
veee connect --port 17890

# 本机直连域名（不走代理，后缀匹配含子域名；连接中修改会自动重连生效）
veee direct add dmit.io
veee direct list
veee direct remove dmit.io

# 批量应用仓库内的直连清单（direct-domains.txt，纯域名每行一个；当前为钉钉相关域名）
xargs veee direct add < direct-domains.txt

# 状态
veee status

# 断开连接（恢复系统代理，后台服务继续运行）
veee disconnect

# 服务管理
veee start      # 安装/启动后台服务
veee stop       # 停止后台服务（同时恢复系统代理）

# 其他
veee info       # 账号 / 会员 / 到期
veee lines      # 线路列表
veee export --line 397 --format vmess   # 临时导出节点
veee device     # 设备指纹
```

连接后代理地址：HTTP `127.0.0.1:17890`，SOCKS5 `127.0.0.1:17891`。
系统代理已自动设置，浏览器无需任何配置。

## 文件位置

| 内容 | 路径 |
|---|---|
| 配置（token、设备指纹） | `~/Library/Application Support/veee-cli/config.json`（600） |
| IPC socket | `~/Library/Application Support/veee-cli/daemon.sock` |
| 内核 | `~/.local/share/veee-cli/{Veee,geoip.dat,geosite.dat}` |
| launchd 服务 | `~/Library/LaunchAgents/com.veee-cli.daemon.plist` |
| 日志 | `~/Library/Logs/veee-cli/daemon.log` / `daemon.err.log` |

## 原理备忘（逆向自 Veee 客户端 3.0.2）

- API 明文 JSON；无 `bean` 字段的响应用固定字符置换 + base64。
- 无周期性心跳；`linkKey` 只在 `linkBegin` 下发、`linkEnd` 回传。
- 设备指纹 = `"m" + IOPlatformUUID`（去横线小写），与官方客户端一致。
- 节点参数每次 `linkBegin` 动态生成（入口 IP、UUID 会变），无法长期导出订阅。
- 节点协议：VMess over WebSocket over TLS（ALPN http/1.1），入口为国内中转。
- 服务端会校验客户端特征，mihomo 等第三方内核会被拒绝（TLS 指纹差异），
  因此默认使用 Veee 官方内核。

本工具仅复用你已付费的 Veee 账号服务。
