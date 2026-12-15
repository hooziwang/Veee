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

# 批量应用仓库内的直连清单（direct-domains.txt，纯域名每行一个；当前含钉钉相关域名与 agentx.plus）
xargs veee direct add < direct-domains.txt

# 手工代理域名（强制走代理，优先于公开规则库）
veee proxy add example.com
veee proxy list
veee proxy remove example.com

# 公开分流规则库（默认 Loyalsoldier/clash-rules，每日自动更新）
veee rules update    # 手动下载/更新规则库并缓存（连接中会自动重连生效）
veee rules status    # 查看规则条数、更新时间与下次自动更新时间
veee rules on        # 启用公开规则库（默认启用）
veee rules off       # 停用（仅用手工列表与服务端规则）

# 自动更新（默认开启：每天 00:00，由后台服务执行）
veee rules auto              # 查看自动更新配置
veee rules auto on           # 开启自动更新
veee rules auto off          # 关闭自动更新
veee rules auto --at 03:30   # 修改每天更新时间（本地时间 HH:MM）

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

## 分流规则优先级

`veee rules update` 从 [Loyalsoldier/clash-rules](https://github.com/Loyalsoldier/clash-rules)
下载公开规则库（direct / proxy / gfw / private / cncidr / lancidr）并缓存到
`~/Library/Application Support/veee-cli/rules.json`，连接时传给 Veee 内核：

1. **手工直连**（`veee direct add`）——最高优先级
2. **手工代理**（`veee proxy add`）——会屏蔽覆盖它的公共直连后缀
   （例如手工代理 `myip.ipip.net` 会屏蔽公共直连规则 `ipip.net`）
3. 服务端下发的规则与 API 域名
4. **公开规则库**（`veee rules`）

内核在同一域名同时命中直连与代理时优先直连，因此 veee-cli 在提交规则前会
把与手工代理冲突的直连条目从 `directDomains` 中剔除。

## 规则库配置（config.json）

| 字段 | 默认值 | 说明 |
|---|---|---|
| `rules_enabled` | `true` | 是否启用公开规则库 |
| `rules_auto_update` | `true` | 后台服务是否每天自动更新规则库 |
| `rules_update_at` | `"00:00"` | 每天自动更新的本地时间（HH:MM） |
| `rules_auto_apply` | `true` | 更新成功后自动重连使新规则立即生效；`false` 则下次连接时生效 |

后台服务每分钟重新读取一次配置，直接修改配置文件无需重启 daemon。
错过的时间点（如机器睡眠/关机）会在下次检查时自动补更；下载失败时保留旧缓存，
30 分钟后重试。手动 `veee rules update` 与自动更新由后台服务串行执行，不会冲突。

## 文件位置

| 内容 | 路径 |
|---|---|
| 配置（token、设备指纹） | `~/Library/Application Support/veee-cli/config.json`（600） |
| 公开规则库缓存 | `~/Library/Application Support/veee-cli/rules.json` |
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
