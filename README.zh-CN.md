<div align="center">

<img src="./assets/logo.png" alt="Pangolin" width="128" height="128">

# Pangolin：带爬虫日志的自托管反向代理

**Pangolin by KynoCDN**

</div>

[English](./README.md)

Pangolin 是开源的自托管反向代理。一台网关可以按域名将请求转发到不同后端，自动申请 TLS 证书，并通过浏览器管理多个站点。网关既能直接对公网提供服务，也能部署在 Cloudflare、其他 CDN 或负载均衡器之后。

做技术 SEO 或排查抓取问题时，可以在网关查看经过验证的 Googlebot、Baiduspider 等爬虫请求，了解它们访问了哪些 URL、收到了什么状态码。Pangolin 支持按站点、按客户端 IP 限速，默认不对已验证的爬虫限速。

## 适用场景

- **为多个域名提供 HTTPS。** 支持精确或通配域名，后端可以是 HTTP、HTTPS 服务或本机静态文件。见[生产网关配置示例](./docs/configuration.md#b-single-host-production-https--acme-http-01)。
- **分析搜索引擎抓取日志。** 实时查看到达网关的爬虫请求，按 URL 和状态码排查，也可查询历史 JSONL 日志。它能补充 [Google Search Console 的抓取统计](https://support.google.com/webmasters/answer/9679690?hl=zh-Hans)，不提供收录或排名数据。
- **在 CDN 后按客户端 IP 限速。** 配好服务商及其可信请求头后，按原始客户端 IP 计数，而不是按 CDN 节点地址计数。请求数和不同 URL 数可分别设置上限，静态资源不计入这两项限制。见[限速规则](./docs/design/rate-limit.md)。
- **限制对 CDN 后方网关的直连访问。** 源站防护用连接对端 IP 匹配 CDN 公布及手工配置的网段；允许名单为空时放行。见[服务商与源站防护](./docs/design/provider.md)。
- **通过自建隧道访问内网后端。** 在后端所在网络运行 `pangolin-tun`，由客户端主动连接网关；优先使用 QUIC，必要时回退到未加密的 WebSocket over TCP。见[隧道配置与传输选项](./docs/design/tunnel.md)。
- **在服务端查看流量和引荐来源。** 提供实时访问日志、请求速率、延迟分位数和基于 HTTP `Referer` 头的引荐记录，无需在网页中加入统计脚本。网关也支持缓存静态资源。见[功能详解](./docs/features.md)。

## 日志

| 通道 | 回答什么问题 | 落在哪里 | 管理界面 |
| --- | --- | --- | --- |
| 访问日志 | 现在有什么正在打网关；昨天谁在打 | `access-YYYY-MM-DD.jsonl`，按 UTC 日轮转 | `/logs` |
| 爬虫日志 | 哪些爬虫抓了什么、用的什么 User-Agent | `bot-YYYY-MM-DD.jsonl`，按 UTC 日轮转 | `/logs/bots` |
| 引荐日志 | 哪些外部站点引来了流量、带来多少 | `referer-YYYY-MM-DD.jsonl`，按 UTC 日轮转 | `/logs/referers` |
| 隧道日志 | 隧道这一侧发生了什么：转发了什么、在哪一步失败 | 内存环形缓冲，重启即失 | `/logs/tun` |

## 一分钟看懂模型

四个词撑起整个模型：

| 词 | 是什么 |
| --- | --- |
| **site** | 站点。`sites` 表里的一行，用 `name` 标识；一个后端，一个或多个域名。 |
| **domain** | 域名。绑定到一个 site，是外部访问的入口；可以是带**一个**前导 `*` 标签的通配。 |
| **backend** | 后端地址，格式 `[tun_name:]url`。 |
| **tun_name** | 隧道节点名；它就是 `backend` 里的前缀，用来指定流量走哪个隧道节点。 |

**domain** 可以是精确主机名，也可以是只有一个前导 `*` 标签的通配：`*.example.com` 接受，`*.*.example.com` 与 `foo.*.com` 不接受。

**backend** 写作 `[tun_name:]url`：以 scheme（`http://`、`https://`、`file:///`）开头的串没有前缀，其余的按**第一个**冒号切分 —— `home:https://10.0.0.5:443` 表示隧道节点 `home` 和地址 `https://10.0.0.5:443`。scheme 有 `http://`、`https://`（反向代理到该地址）和 `file:///`（网关自己读本地目录并返回静态文件 —— 只能走直连路径）。`file://` 后端挂在隧道后面会被拒绝，返回 `501`：隧道是把字节转给一个主机加一个端口，本地文件两样都不是。

请求的解析方式：先把 `Host` 头归一化（去掉端口、转小写），**精确**查一次；查不到就**通配**逐级向左走：`foo.bar.example.com` 依次试 `*.bar.example.com`、`*.example.com`、`*.com`。第一个命中为准，所以更长的后缀优先。证书这一侧更严：裸 TLD 的通配（`*.com`）永远不会被链接到证书，所以这样的域名能被路由，但拿不到 TLS。

- 设计文档：[docs/design/routing-and-index.md](./docs/design/routing-and-index.md)；`backend` 字段格式见 [docs/features.md](./docs/features.md)

## 网关替你做的事

以下列出各项功能在管理界面中的位置及对应文档。

### 一、认人（来访的是谁）

#### 1. 爬虫双重验证与按站点豁免

验证爬虫需要同时满足两项条件：`User-Agent` 中的标记匹配（区分大小写、检查词边界），且客户端 IP 通过该爬虫对应的网段或反向 DNS 校验。仅匹配 `User-Agent` 的请求无法确认身份，按普通请求处理。已验证的爬虫默认不计入站点限速，可在站点编辑页单独将指定爬虫纳入限速。

- 管理界面：站点编辑页的爬虫清单；`/logs/bots` 的验证状态面板
- 设计文档：[docs/design/knownbots.md](./docs/design/knownbots.md)

#### 2. 爬虫日志

日志仅记录已验证的请求，也含监控探针等非搜索引擎机器人。文件保存在 `log.bot.dir`，命名为 `bot-YYYY-MM-DD.jsonl`，按 UTC 日期轮转。每行包含 `timestamp`、`host`、`method`、`path`、`status`、`duration_ms`、`backend`、`client_ip`、`bot_name`、`bot_vendor`、`bot_category` 和 `ua`；请求带 `Referer` 头时还会记录 `referer`。

- 管理界面：`/logs/bots`（实时 SSE 推送 + 概要 + 爬虫排行 + 验证状态面板）、`/logs/bots/history`、`/logs/bots/stats`
- 设计文档：[docs/design/bot-log.md](./docs/design/bot-log.md)

#### 3. 网关请求头

网关给后端加四个自己的头：`P-Known-Bot`（已验证爬虫的 registry id，不是爬虫时是空字符串）、`P-Client-Ip`、`P-Client-Country`、`P-Client-Region`；值永远在（可能为空），客户端自己伪造的同名头被无条件剥掉，所以后端拿到的永远是网关写的值。`/settings` 的总开关关掉之后，四个头不再发送 —— 但名字照样剥掉。

- 管理界面：`/settings` 的总开关
- 设计文档：[docs/design/gateway-headers.md](./docs/design/gateway-headers.md)

### 二、防打（挡住打满的人）

#### 4. 按站点的限速

两个互相独立的维度：每个窗口内的请求数（`req_limit` / `req_window_secs`）、每个窗口内的不同页面数（`page_limit` / `page_window_secs`，「页面」= 路径 + 查询串），任一维超限即超限；按客户端 IP 计数；静态资源两个维度都不计数。IP 允许 / 阻止规则匹配单个地址或 CIDR，可全局也可只对某站点生效，最长前缀优先，同长度下允许压过阻止。超限回 `429`（带 `Retry-After`），命中黑名单回 `403`，各站点可自带 HTML 正文；IP 信誉判定可以把 `429` 升级成 `403`，已验证的爬虫不被升级。

**按真实访客 IP 计还是按对端计，取决于 provider。** 站点（或全局默认）的 provider 设成注册表里的前置 CDN / 负载均衡器（`cloudflare`、`custom_lb` 等，取值见 [docs/design/provider.md](./docs/design/provider.md)）时，网关读的是该 CDN 送来的**真实访客 IP**，CDN 节点因此不进限速名单；默认的 `direct` 则按 TCP 对端地址计 —— 挂在 CDN 后面却没改 provider，就等于按 CDN 节点计限速。

前提是这个头本身可信：有的 provider 要在 CDN 侧打开对应开关（Fastly 的 geo header、CloudFront 的 AllViewer、Akamai 的 Send True Client IP Header、阿里云 ESA 的 Managed Transform），有的不覆盖客户端送来的头（Fastly），有的把访客地址降级到 /24 粒度（CDN77）—— 逐条的坑与对策见 [docs/design/provider.md](./docs/design/provider.md)。

- 管理界面：`/ratelimit`（被拒最多的客户端表格：国家、地区、状态、次数、首次被拒时间）；首页的「实时封禁客户端」卡片
- 设计文档：[docs/design/rate-limit.md](./docs/design/rate-limit.md)

#### 5. 源站防护

每个站点一份允许名单：手工填写的网段 ∪ 该站点前置 CDN 公布的网段；判定用 **TCP 对端地址**，不是来访者 IP（那个能伪造）；允许名单为空时放行（fail-open）并告警；不在名单内的请求回 `403`，不打到后端，也不进访问日志。

- 管理界面：`/settings`（总开关 + 累计拒绝数）、站点编辑页的三态选择（继承 / 关 / 开）与手工网段输入框
- 设计文档：[docs/design/provider.md](./docs/design/provider.md)

### 三、看清（谁在打、抓了什么、从哪来）

#### 6. 实时访问日志、流量面板与隧道日志

`/logs` 是内存环形缓冲 + SSE 实时推送，每个被代理的请求另外会在 `access-YYYY-MM-DD.jsonl` 里留一行；`/traffic` 给出 RPS、启动以来请求数、出站 / 入站字节数、错误率、p50 / p95 / p99 延迟、在途请求数，直连 / 隧道 / 静态文件 / 边缘缓存各自的请求数与字节数，TLS / 流式 / WebSocket / 未知 Host 计数，2xx–5xx 分布，以及按 Host 和按 Path 的表；`/logs/tun` 记录隧道转发了什么、在哪一步失败。流量面板和隧道日志只在内存里，重启即失；访问日志另外还落盘，重启后仍在。

- 管理界面：`/logs`、`/traffic`、`/logs/tun`
- 设计文档：[docs/design/access-log.md](./docs/design/access-log.md)、[docs/design/traffic.md](./docs/design/traffic.md)、[docs/design/tun-log.md](./docs/design/tun-log.md)

#### 7. 引荐归因

只统计顶层文档导航：请求带 `Sec-Fetch-Dest: document`，没有该头时看 `Accept` 里有没有 `text/html`；同一站点内部的跳转算内部流量，不记录。落盘在 `log.referer.dir` 下，文件名 `referer-YYYY-MM-DD.jsonl`，按 UTC 日轮转，每行记去掉查询串、fragment 与 userinfo 之后的来源 URL。爬虫与纯 API 客户端同样计数，不依赖 JS beacon。

- 管理界面：`/logs/referers`（实时 + 概要 + 来源 Top 10）、`/logs/referers/history`、`/logs/referers/stats`
- 设计文档：[docs/design/referer-log.md](./docs/design/referer-log.md)

### 四、送达（站点、证书、隧道、缓存）

#### 8. 证书自动签发

每个域名可单独开启 `auto_issue` 并选择 ACME 验证方式：自动（配置了 DNS 服务商时使用 `dns-01`，否则使用 `http-01`）、`http-01`、`dns-01` 或 `dns-persist-01`。通配域名不能使用 `http-01`。证书保存在 `acme.cert_dir`：ECDSA 文件名为 `{domain}`，RSA 为 `{domain}+rsa`，文件权限为 `0600`。独立节点直接通过 ACME 申请证书；集群模式由中央面板协调申请，节点执行 ACME 流程并安装下发的证书。

- 管理界面：`/certs`（状态与失败原因、手工上传、重试）
- 设计文档：[docs/design/cert-link.md](./docs/design/cert-link.md)（证书与域名的链接）；开关与挑战方式见 [docs/schema.md](./docs/schema.md)

#### 9. 自建隧道

字节拼接：网关写入 `CONNECT <host>:<port>`，tun 回 `OK` 或 `ERR <原因>`，之后原样转发字节。两条传输：QUIC 主用、WebSocket / TCP 回退；`transport: auto` 先试 QUIC，握手超时 5 秒退回 WebSocket / TCP，10 分钟内不再探测 QUIC。QUIC 用网关自签证书 + 首次连接信任，指纹存在 tun 侧按网关命名的 pin 文件里（一个网关一个文件）。认证是 `(name, token)`：握手把 token 哈希成 SHA-256 摘要比对，无匹配行回 `401`、被禁用回 `403`。一个 tun 进程可同时连多个网关（`tun.yml` 的 `gateways` 列表），节点身份是 `(server, name)`。

- 管理界面：`/tun`（隧道节点与 `(name, token)` 行）
- 设计文档：[docs/design/tunnel.md](./docs/design/tunnel.md)

#### 10. 边缘缓存

默认开启：内存层 64 MB 在前、磁盘层 1 GB 在后；只存静态资源扩展名；热度阈值是第 2 次请求才存（`min_uses` = 2，热度半衰期 1 小时）；默认 TTL 1 小时；单对象上限 10 MB，内存层单对象上限 1 MB。

- 管理界面：首页的缓存卡片 + `/cache/clear` 清空（POST）
- 设计文档：[docs/design/cache.md](./docs/design/cache.md)

## 公网边缘的 HTTP/3

网关自己终结 HTTP/3 —— **走 UDP，和 `addr.https` 用同一个端口号**：端口号本身不是一个单独的设置项。只有 provider 为 `direct` 的站点会被服务：挂在前置 CDN 后面的站点根本见不到客户端，这类握手会被拒绝。开关是 `tls.enable_h3`（默认 `true`）；`addr.https` 没带端口时，这个端点根本不会启动。

`tls.alt_svc_port` **默认不填**，也就意味着网关**完全不发 `Alt-Svc` 头**。网关不知道客户端实际连的是哪个端口（前置负载均衡器可能改过），填错端口会让每个客户端先去撞一个死端点，才回落到 TCP。填上客户端真正到达的 UDP 端口，整条通告就是一个响应头：

```
Alt-Svc: h3=":443"; ma=300
```

- 设计文档：[docs/design/http3.md](./docs/design/http3.md)

## 不停机重载

`systemctl reload pangolin-ngx`（或 `pangolin-ngx --reload`）给 supervisor 发 `SIGUSR2`：supervisor 启动**第二代**进程，等它把每个监听点都绑好，才让在跑的那一代排空退场 —— 端口全程都有主。默认预算是 30 秒等新的一代就绪、20 秒让旧的一代排空。交接失败时，正在跑的网关原样不动。有一种情况会让交接一直不成功：默认 `tls.enable_h3: true` 时，新的一代还必须绑上 HTTP/3 端点，绑不到那个 UDP 端口对它就是致命的（全新启动只告警）。绑不了该 UDP 端口的主机需要设 `tls.enable_h3: false`。

`pangolin-ngx --check` 离线校验配置：不绑端口、不启动服务、不写 PID 文件，而且**校验通过时什么也不打印 —— 退出码就是答案**。但它**不是只读操作**：它走的是真实启动那条路，因此会打开数据库（并应用待执行的迁移）、把磁盘上的证书对进 `certs` 表。请在网关停下时、在服务的工作目录下运行 —— 数据库就在那里。

PID 文件默认取配置文件自身路径推导出来的路径：`ngx.yml` 对应 `ngx.pid`。打包部署会显式写死（`/var/lib/pangolin/pangolin-ngx.pid`），因为它的配置放在服务用户无权写入的目录里。

- 设计文档：[docs/design/graceful-reload.md](./docs/design/graceful-reload.md)

## 接入中央面板（可选）

中央面板用于集中管理多个网关，单独部署网关不需要它。在 `/settings` 切换到集群模式，填入面板地址及面板签发的访问令牌。节点密钥由网关生成，也可在本地管理界面轮换。网关主动连接中央面板，同步配置与证书状态，不会为此另开入站管理端口。中央面板协调集群内的证书签发和分发。

- 设计文档：[docs/design/dashboard-channel.md](./docs/design/dashboard-channel.md)、[docs/design/cert-central.md](./docs/design/cert-central.md)

## 管理界面逐页导览

管理界面是节点自己的浏览器界面，监听 `admin.addr`（默认 `0.0.0.0:9081`）。导航里有十三个条目，日志页各自还带历史与统计视图：

| 页面 | 用来做什么 |
| --- | --- |
| `/` | 概览：流量、边缘缓存、快捷操作和近期活动 |
| `/sites` | 站点及其限速、CDN 或负载均衡器、源站防护和爬虫设置 |
| `/domains` | 绑定到站点的域名 |
| `/tun` | 隧道节点与它们的 `(name, token)` 行 |
| `/certs` | 证书状态、失败原因、手工上传与重试 |
| `/dns` | `dns-01` 挑战需要的 DNS provider 凭证 |
| `/logs` | 实时访问日志，以及它的历史（`/logs/access/history`）与统计（`/logs/access/stats`）视图 |
| `/logs/bots` | 爬虫日志，以及 `/logs/bots/history` 与 `/logs/bots/stats` |
| `/logs/referers` | 引荐日志，以及 `/logs/referers/history` 与 `/logs/referers/stats` |
| `/logs/tun` | 隧道日志 |
| `/traffic` | 流量面板 |
| `/ratelimit` | 被拒最多的客户端与允许 / 阻止规则 |
| `/settings` | 网关设置（`P-*` 请求头、源站防护和拒绝计数）、IP 信誉及中央面板连接 |

界面提供**英文与简体中文**两种语言。语言选择记在 `pangolin_lang` cookie 里，取不到时回落到浏览器的 `Accept-Language` 头；`GET /lang/{code}` 负责切换。

## 端口一览

| 端口 | 是什么 |
| --- | --- |
| `80` / `443` | 代理的 HTTP 与 HTTPS 监听端口 —— 一键安装脚本与打包配置用的就是这两个值。仓库里的开发版 `ngx.yml` 用的是 `8000` / `8443`，这样 `make start-ngx` 不需要 sudo |
| `9081` | 管理界面与管理 API（`admin.addr`） |
| `9001` | 隧道端点（`tunnel.addr`）—— 这个端口号上**TCP**（WebSocket 回退）和 **UDP**（QUIC）都要放行 |

HTTPS 监听端口的 UDP 端口要和 TCP 端口一起放行，否则客户端会静默地回落到 HTTP/1.1 与 HTTP/2。隧道端口同理。

## 安装 Pangolin

### 一键安装脚本

每次只安装一个组件：`ngx` 是网关，`tun` 是隧道节点，两者通常部署在不同服务器上。

```bash
# 网关服务器
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# 隧道节点服务器
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

脚本识别平台和组件、下载归档、按 `SHA256SUMS.txt` 校验摘要、创建 `pangolin` 系统用户、安装所选组件；装 `ngx` 时还把 `addr.http` / `addr.https` 改写为 `0.0.0.0:80` / `0.0.0.0:443`、写入公开的默认管理密码 `pangolin`、ACME 邮箱与日志级别，并启动 systemd 服务 `pangolin-ngx`；装 `tun` 时保持停止，等你改完 `tun.yml`。**校验失败不会写入任何文件**，可以直接重试。

装 `ngx` 后：程序在 `/usr/local/pangolin`，`ngx.yml` 权限 `0600`，管理界面在 `http://<host>:9081/`，默认账号 `admin`、默认密码 `pangolin`。装 `tun` 后：安装目录下只有 `pangolin-tun` 与 `tun.yml`；先在网关管理界面的 Tunnels 页面创建 `(name, token)`，把 `tun.yml` 里 `gateways` 列表那一项的 `token` 换成真值，再执行 `sudo systemctl enable --now pangolin-tun`。

**装完网关先改两处**：默认密码 `pangolin` 是公开值；管理界面默认监听 `0.0.0.0:9081`，对整个网络开放。完整清单见 [安装与上线](./docs/getting-started.md)。

### RPM 仓库（RHEL / Rocky / Alma）

仓库由项目托管并签名，后续 `dnf upgrade` 随版本升级。先添加仓库源：

```bash
sudo tee /etc/yum.repos.d/pangolin.repo > /dev/null <<'EOF'
[pangolin]
name=Pangolin
baseurl=https://kynocdn.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://kynocdn.github.io/pangolin/pangolin-archive-keyring.asc
EOF
```

安装网关（安装后不会自动启动；改完配置执行 `sudo systemctl start pangolin-ngx`）：

```bash
sudo dnf install pangolin-ngx
```

隧道客户端是独立软件包，安装在能够访问后端服务的主机上：

```bash
sudo dnf install pangolin-tun
```

**Debian / Ubuntu（APT）** 也可以使用同一个签名仓库：

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
sudo apt install pangolin-ngx
sudo apt install pangolin-tun
```

隧道节点包安装后同样不会自动启用或启动。请先在网关管理界面的 Tunnels 页面创建 `(name, token)`，再编辑 `/etc/pangolin/tun.yml` 的 `gateways` 列表（一个网关一项）：`server` 填网关的 `tunnel.addr`（默认端口 `9001`），`token` 填入相同的 token，`name` 填节点名，然后执行：

```bash
sudo systemctl enable --now pangolin-tun
```

同时请在网关防火墙放行该端口的 TCP（WebSocket 回退）与 UDP（QUIC）。

**包里的管理界面默认账号密码都是 `admin`，默认监听 `0.0.0.0:9081`** —— 上线前两个都要改。完整步骤见 [用包管理器安装](./docs/packaging.md)。

### Docker 镜像

适合不想在主机上安装软件包的情况。镜像支持多架构（`linux/amd64` / `linux/arm64`），包含与 deb 包相同的二进制和配置：

```bash
# 网关
docker pull ghcr.io/kynocdn/pangolin-ngx:latest

# 隧道节点
docker pull ghcr.io/kynocdn/pangolin-tun:latest
```

网关镜像里的配置是**打包版**模板，落在 `/etc/pangolin/ngx.yml`（权限 `0640`），所以默认管理账号是 `admin`、默认密码是 `admin` —— 和 deb / rpm 包一致。一键安装脚本是唯一的例外：它写进去的密码是 `pangolin`。

如需固定版本，请把 `latest` 换成对应的 release tag（例如 `v0.4.0`）。需要挂载哪些 volume、映射哪些端口以及如何配置 `tun.yml`，见 [安装与上线](./docs/getting-started.md)。

### 手动归档安装

适合指定版本、离线环境或 Windows `.zip`。Linux / macOS 的 tarball 里是四个文件：`pangolin-ngx`、`pangolin-tun`、`ngx.yml` 和 `tun.yml`。Windows 的 `.zip` **只有隧道节点**（`pangolin-tun.exe` 与 `tun.yml`）—— 没有 Windows 版网关，pingora 0.9 需要 Unix 专有的 API。以下以 `v0.4.0` 为例，按需替换版本号：

```bash
VERSION=v0.4.0
curl -fsSLO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -fsSLO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"
sha256sum --ignore-missing -c SHA256SUMS.txt
sudo mkdir -p /usr/local/pangolin && sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

解包后启动网关：

```bash
cd /usr/local/pangolin && ./pangolin-ngx
```

管理界面在 `http://<host>:9081/`（默认账号密码都是 `admin`）；归档里也有 `pangolin-tun` 与 `tun.yml`，创建 `(name, token)` 并改完配置后，用 `./pangolin-tun --config ./tun.yml` 启动隧道节点。

归档自带的 `ngx.yml` 是**开发默认配置**，上线前要改端口、管理密码与路径；`tun.yml` 里的 token 换成真值。完整步骤和上线清单见 [安装与上线](./docs/getting-started.md)。

## 文档

- [安装与上线](./docs/getting-started.md)：安装方式、生产配置和日志位置。
- [功能详解](./docs/features.md)：域名路由、爬虫验证、限速、引荐日志和隧道。
- [Pangolin、NGINX 和 Cloudflare 对比](./docs/comparison.md)：如何选择，以及何时在 CDN 后部署 Pangolin。
- [配置参考](./docs/configuration.md)与[不停机重载](./docs/design/graceful-reload.md)。
- [文档索引](./docs/README.md)：完整的运维指南和工程参考资料。

## 开发

需要 **Rust 1.96**。提交前请跑 `make lint`；贡献代码前请读 [`AGENTS.md`](./AGENTS.md) —— 里面是规则清单，每条规则都指向说明细节的文档（索引见 [`docs/`](./docs/README.md)）。

## 许可证

Pangolin 以 [Apache License 2.0](./LICENSE) 发布。
