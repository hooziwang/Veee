# veee-cli

Veee 加速器的命令行客户端，**不依赖 Veee 官方内核**，支持 macOS / Windows / Linux。

```
veee connect / status / disconnect ──IPC──> 后台服务（常驻）
                                               ├─ 本地 HTTP / SOCKS5 代理引擎（Rust 实现）
                                               ├─ 上游 Veee HTTPS 代理（/Pac/linkStart 下发）
                                               ├─ 规则分流（手工 + 公开规则库 + 服务端规则）
                                               └─ 系统代理自动设置/清理（按平台）
```

原理：浏览器扩展（Veee.crx）使用 `/Pac/linkNode` → `/Pac/linkStart` 接口拿到一个带
Basic 认证的 **HTTPS 代理网关**（`domain:port` + 用户名密码），再通过 PAC + 代理认证
上网。veee-cli 在本地实现 HTTP / SOCKS5 代理并在 Rust 内完成分流，直连目标直接
连接，需要代理的目标通过 TLS 连接上游代理并发 `CONNECT` 隧道，从而彻底脱离官方
x86_64 Mach-O 内核。

## 特性

- **跨平台**：macOS（launchd）、Linux（systemd --user）、Windows（任务计划）
- **一次安装，常驻后台**：`veee connect` / `veee start` 自动安装并启动后台服务
- **系统代理全自动**：macOS `networksetup`、Windows WinINet 注册表；断开/停止时恢复
  （Linux 无统一系统代理，使用 `127.0.0.1:17890` / `17891` 或环境变量）
- **分流规则**：手工直连/代理 + Loyalsoldier 公开规则库（每日自动更新）+ 服务端规则
- **状态随时可查**：`veee status` 显示线路、上游节点、端口、系统代理、运行时长
- **救援**：`veee proxy-off` 一键恢复系统代理

## 构建安装

```sh
# macOS 本机
cargo build --release
cp target/release/veee-cli ~/.local/bin/veee

# 交叉编译 Linux / Windows（本机装有 rustup target、cargo-zigbuild、mingw）
cargo zigbuild --release --target x86_64-unknown-linux-gnu
cargo build --release --target x86_64-pc-windows-gnu
```

> 构建时若 crates.io 走本地代理失败，可临时清空代理环境变量。

## 使用

```sh
# 登录（Veee 账号为手机号或邮箱；token 与设备绑定，每台设备需单独登录）
veee login --email you@example.com
veee login --phone 13800138000 --password '******'

# 连接（自动安装并启动后台服务；默认 smart 智能分流）
veee connect --line 香港
veee connect --line 397 --mode global
veee connect --port 17890

# 本机直连域名（不走代理，后缀匹配含子域名；连接中修改会自动重连生效）
veee direct add dmit.io
veee direct list
veee direct remove dmit.io

# 批量应用仓库内的直连清单（direct-domains.txt，纯域名每行一个；含钉钉及常用服务域名）
xargs veee direct add < direct-domains.txt

# 批量应用仓库内的代理域名清单（proxy-domains.txt；当前含被 DNS 污染需走代理的 grsai.com）
xargs veee proxy add < proxy-domains.txt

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
veee export --line 397 --format vmess   # 临时导出节点（已连接时会拒绝）
veee device     # 设备指纹
```

连接后代理地址：HTTP `127.0.0.1:17890`，SOCKS5 `127.0.0.1:17891`。
macOS / Windows 上系统代理会自动设置；Linux 上可在需要代理的命令里指定
`-x http://127.0.0.1:17890` 或设置 `HTTP_PROXY` / `HTTPS_PROXY` / `ALL_PROXY`。

## 平台差异

| 平台 | 后台服务 | 系统代理 | IPC |
|---|---|---|---|
| macOS | launchd（`com.veee-cli.daemon`） | `networksetup` 全部网络服务 | Unix socket |
| Linux | systemd --user（`veee-cli.service`） | 无全局设置（用端口/环境变量） | Unix socket |
| Windows | 计划任务 `veee-cli-daemon` | WinINet 注册表（`ProxyEnable` / `ProxyServer`） | `127.0.0.1:17892` |

## 分流规则优先级

`veee rules update` 从 [Loyalsoldier/clash-rules](https://github.com/Loyalsoldier/clash-rules)
下载公开规则库（direct / proxy / gfw / private / cncidr / lancidr）并缓存到
`config.json` 同目录的 `rules.json`：

1. **手工直连**（`veee direct add`）——最高优先级
2. **手工代理**（`veee proxy add`）——会屏蔽覆盖它的公共直连后缀
   （例如手工代理 `myip.ipip.net` 会屏蔽公共直连规则 `ipip.net`）
3. 服务端下发的规则与 API 域名
4. **公开规则库**（`veee rules`）

smart 模式下服务端 `/Desktop/rule` 与扩展 `/Pac/rule` 的代理域名列表共同生效，
未命中规则时默认直连；global 模式默认走上游代理，直连规则与 IP 段（cncidr/lancidr）
命中时直连。同一域名同时命中直连和代理时直连优先。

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
| 配置（token、设备指纹） | macOS：`~/Library/Application Support/veee-cli/config.json`；Linux：`~/.config/veee-cli/config.json`；Windows：`%APPDATA%\veee-cli\config.json`（Unix 下权限 600） |
| 公开规则库缓存 | 与 `config.json` 同目录的 `rules.json` |
| IPC | macOS/Linux：同目录 `daemon.sock`；Windows：`127.0.0.1:17892` |
| 日志 | macOS：`~/Library/Logs/veee-cli/daemon.err.log`；Linux：`journalctl --user -u veee-cli`；Windows：`%APPDATA%\veee-cli\daemon.log` |

> 旧版使用的 Veee 官方内核文件（`~/.local/share/veee-cli/Veee` 等）已不再需要。

## 原理备忘

- 桌面 API：`/Desktop/*`（登录、`linkList`、`linkBegin` 等），明文 JSON；
  无 `bean` 字段的响应用固定字符置换 + base64。
- 浏览器扩展 API（`os: Pac`、`appId: com.veee`、`channelId: pac-googlePlay`）：
  - `POST /Pac/linkNode` `{lineId, model, platform:"BROWSER", os, deviceId, osVersion}`
    → 节点列表 `[{ip, url, speedTest}]`
  - `POST /Pac/linkStart` `{speed: JSON字符串, deviceId}`，其中 speed 为
    `[{"ip": url, "cost": 200, "size": 5120}]` → 返回 `{domain, port, username, password, linkKey}`
  - 上游代理是 `HTTPS domain:port`，需要 `Proxy-Authorization: Basic base64(username:password)`，
    支持向任意端口发 `CONNECT` 以及 absolute-form HTTP 请求
  - `POST /Pac/linkEnd` `{deviceId}` 结束会话
  - `POST /Pac/rule` → `bean.data` 为 JSON 数组字符串（扩展智能分流域名列表）
- 设备指纹：macOS = `"m" + IOPlatformUUID`（去横线小写）；Linux 取 `/etc/machine-id`；
  Windows 取注册表 `MachineGuid`；token 与设备绑定，同一设备标识同时只允许一个活跃会话。
- 官方内核是 macOS x86_64 Mach-O，且服务端校验客户端特征拒绝第三方内核；本实现改用
  扩展的 HTTPS 代理入口，不依赖官方内核。

本工具仅复用你已付费的 Veee 账号服务。
