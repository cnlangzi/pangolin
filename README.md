# 🦔 Pangolin — 面向 SEO 的自建CDN系统

[English](./README.en-US.md)

为站点运营者和 SEO 从业者打造的自托管多站点网关/自建CDN系统 —— 一个运行在你自己机器上的反向代理。两种部署形态都支持：不挂 CDN 时独立顶在最前面做**一级网关**，挂在 Cloudflare 等 CDN 后面做**二级网关** —— 这种形态下分工明确：CDN 扛 DDoS，Pangolin 防 CC。网关按域名把流量分发到本机的多个站点。

Pangolin 在本机终结 HTTP/HTTPS，按域名分发到各个站点。转发之前，它会先回答三个只有运营者才关心的问题：来访的是不是真正的搜索引擎爬虫？这个来源 IP 是不是已经把本站打满了？这次访问是从哪个外部网站过来的？**限速防 CC** 按真实访客 IP 计算，不会误杀 CDN 节点和已验证的搜索引擎爬虫。所有判断、限速和记录都发生在这台机器上，数据不出你的基础设施。

## 你是不是也遇到过这些问题？

- **「Googlebot 和百度蜘蛛昨晚来过没有？抓了哪几页、各拿到什么状态码？」** Google Search Console 和百度站长平台的数据要滞后一两天，还各只看得到自家引擎；Cloudflare 不给逐请求的爬虫明细。想拿到今天的爬虫日志，要么手工 `grep` 自己的 access.log，要么花钱买工具做事后解析。
- **「我想开限速防 CC，又怕误伤真蜘蛛、把收录掉光。」** WAF 或 JS 挑战误拦 Baiduspider 导致收录暴跌，是站长圈众所周知的事故：防护越狠，收录掉得越快。挂在 CDN 后面更尴尬 —— 所有请求都来自 CDN 节点，按对端 IP 限速等于封 Cloudflare。
- **「一台服务器跑好几个站，CDN 又只能把域名指到一个 IP，多站点怎么搞？」** 剩下的域名分发和证书，只能靠自己维护一堆 nginx server 块。
- **「源站 IP 一旦泄露，谁都能绕过 CDN 直接打源站。」** 机房和扫描器天天在收集源站地址；一旦泄露，CDN 那层防护就形同虚设。

## 这是什么

Pangolin 是一个反向代理网关：终结 HTTP/HTTPS，按域名把请求分发到本机各站点。两种部署形态共用同一套爬虫识别、限速和日志：

```
一级网关：访客 → Pangolin（防 CC） → 站点 A / 站点 B / 站点 C
二级网关：访客 → Cloudflare / 任意 CDN（防 DDoS） → Pangolin（防 CC） → 站点 A / 站点 B / 站点 C
```

它不是一个只会转发的代理：转发之前，先认出爬虫、算好限速、记下引荐来源。三条记录通道里，爬虫日志和引荐日志按 UTC 日期每日轮转，落成 JSONL 文件，存在你自己的磁盘上。

## 四个能力

### 爬虫日志：谁来过、看了哪一页

**痛点：** Google Search Console 和百度站长平台的数据各滞后一两天，还只看得到自家引擎；Cloudflare 没有逐请求的爬虫明细。

**答案：** 网关自己做**爬虫日志分析** —— 每条记录落进 `bot-YYYY-MM-DD.jsonl`，管理界面的 `/logs/bots` 页面**实时**推送，带 host、路径、状态码、User-Agent 和命中的爬虫名。只有通过身份验证的爬虫才会进这份日志。

![管理界面的 /logs/bots 页面：按爬虫统计的命中数、URL 数和最后状态码](./docs/images/bots-log-admin.png)

### 限速防 CC：算真实访客的账，不误杀 CDN 和爬虫

**痛点：** 想开限速防 CC，又怕把真蜘蛛挡在门外、收录掉光；挂在 CDN 后面时，按来源 IP 限速，打满的全是 CDN 节点，等于把 CDN 封掉。

**答案：** 二级网关形态下各管一层 —— DDoS 洪水由 CDN 扛，CC 由 Pangolin 挡。限速按**真实访客 IP** 计：无论挂在哪家 CDN 后面还是直连，网关认的都是访客本人，CDN 节点永远不进限速名单。爬虫身份过**双重验证** —— User-Agent 命中已知爬虫，**且**来源 IP 落在厂商公布的网段内，两条同时成立才算数；伪造 UA 的请求按普通访客照常计限速。**已验证爬虫**默认不计入站点限速，你也可以点名把某个爬虫重新纳入，而不会顺手放行伪造流量。

### 引荐归因：外链带来的流量，攥在自己手里

**痛点：** 想知道哪些外链带来了流量，但后端只看得到 `Referer` 头 —— 爬虫和纯 API 客户端根本不执行 JavaScript。

**答案：** 网关在服务端采集**引荐归因**，爬虫和 API 客户端同样计数，不依赖 JS beacon；结果按站点写入 `referer-YYYY-MM-DD.jsonl`，文件在你手里，`jq`、DuckDB 直接就能查。

### 一台机器多个站点，证书自动签发

**痛点：** 一台服务器跑多个站，CDN 只能把域名指到一个 IP；源站 IP 一泄露，谁都能绕过 CDN 直打源站。

**答案：** 网关按域名把流量分发到本机各站点，每个域名的**证书**自动签发、自动续期（逐域名开关）；**源站守卫**为每个站点维护一份允许名单（手工填写的网段 ∪ 该站点前置 CDN 公布的网段），来源不在名单内的请求直接回 `403` —— CDN 的 DDoS 防护谁也别想绕过。

## 30 秒跑起来

**首选：一键安装脚本**

每次只安装一个组件：`ngx` 是网关，`tun` 是隧道节点，两者通常部署在不同服务器上。

```bash
# 网关服务器
curl -fsSL https://github.com/cnlangzi/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# 隧道节点服务器
curl -fsSL https://github.com/cnlangzi/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

安装 `ngx` 后：

- 程序位于 `/usr/local/pangolin`，配置放在同一目录（`ngx.yml` 权限为 `0600`）；
- Linux 上 `pangolin-ngx` 会注册为 systemd 服务并启动，监听 `80` / `443`；
- 管理界面位于 `http://<host>:9081/`，默认账号 `admin`，默认密码 `pangolin`。

安装 `tun` 后，只会得到 `pangolin-tun` 和 `tun.yml`，且不会自动启动。请先在网关管理界面的 Tunnels 页面创建 `(name, token)`，修改 `tun.yml` 后再执行 `sudo systemctl enable --now pangolin-tun`。

脚本会自动识别平台和组件、下载对应归档并按 `SHA256SUMS.txt` 校验摘要，然后创建 `pangolin` 系统用户并安装所选组件。安装 `ngx` 时还会改写生产配置（端口、管理密码、ACME 邮箱、日志级别）并启动服务；安装 `tun` 时会保持停止状态，等待你完成配置。**校验失败不会写入任何文件**，可以直接重试。

**安装网关后务必修改**：默认密码 `pangolin` 是公开值，管理界面默认监听 `0.0.0.0:9081`（对整个网络开放）。完整清单见 [安装与上线](./docs/getting-started.md)。

**其次：RPM 仓库安装（RHEL / Rocky / Alma）**

仓库由项目托管并签名，后续可以通过 `dnf upgrade` 随版本升级。先添加仓库源：

```bash
sudo tee /etc/yum.repos.d/pangolin.repo > /dev/null <<'EOF'
[pangolin]
name=Pangolin
baseurl=https://cnlangzi.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://cnlangzi.github.io/pangolin/pangolin-archive-keyring.asc
EOF
```

安装网关（安装后不会自动启动；修改配置后执行 `sudo systemctl start pangolin-ngx`）：

```bash
sudo dnf install pangolin-ngx
```

隧道节点是独立软件包，通常安装在前置 CDN 或其他服务器上：

```bash
sudo dnf install pangolin-tun
```

**Debian / Ubuntu（APT）** 也可以使用同一个签名仓库：

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://cnlangzi.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://cnlangzi.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
sudo apt install pangolin-ngx
sudo apt install pangolin-tun
```

`pangolin-tun` 安装后同样不会自动启用或启动。请先在网关管理界面的 Tunnels 页面创建 `(name, token)`，再编辑 `/etc/pangolin/tun.yml`：`server` 填写网关的 `tunnel.addr`（默认端口 `9001`），并填入相同的 `token` 和节点 `name`，然后执行：

```bash
sudo systemctl enable --now pangolin-tun
```

同时请在网关防火墙放行该端口的 TCP（WebSocket 回退）和 UDP（QUIC）。完整步骤见 [用包管理器安装](./docs/packaging.md)。

**再次：Docker 镜像**（适合不想在主机上安装软件包的情况）

镜像支持多架构（`linux/amd64` / `linux/arm64`），包含与 deb 包相同的二进制和配置：

```bash
# 网关
docker pull ghcr.io/cnlangzi/pangolin-ngx:latest

# 隧道节点
docker pull ghcr.io/cnlangzi/pangolin-tun:latest
```

如需固定版本，请把 `latest` 换成对应的 release tag（例如 `v0.0.4`）。需要挂载哪些 volume、映射哪些端口以及如何配置 `tun.yml`，见 [安装与上线](./docs/getting-started.md)。

**备选：手动归档安装**（适合指定版本、离线环境或 Windows `.zip`）

以下以 `v0.0.4` 为例，按需替换版本号：

```bash
VERSION=v0.0.4
curl -fsSLO "https://github.com/cnlangzi/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -fsSLO "https://github.com/cnlangzi/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"
sha256sum --ignore-missing -c SHA256SUMS.txt
sudo mkdir -p /usr/local/pangolin && sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

解包后启动网关：

```bash
cd /usr/local/pangolin && ./pangolin-ngx
```

管理界面位于 `http://127.0.0.1:9081/`（默认账号和密码均为 `admin`）。归档里也包含 `pangolin-tun` 和 `tun.yml`；创建 `(name, token)` 并修改配置后，用 `./pangolin-tun --config ./tun.yml` 启动隧道节点。

归档自带的 `ngx.yml` 是**开发默认配置**，上线前需要修改端口、管理密码和路径；`tun.yml` 中的 token 也要替换为真实值。完整步骤和上线清单见 [安装与上线](./docs/getting-started.md)。

## 和 nginx / Cloudflare 差在哪

| 能力 | nginx | Cloudflare | Pangolin |
| --- | --- | --- | --- |
| **爬虫日志明细** | 无，只能自己解析日志 | 免费版只给汇总数据 | 逐请求落盘，管理界面实时可查 |
| **限速防 CC，不误伤爬虫** | 不识别爬虫 | Verified Bot 只是个规则字段，WAF 误封爬虫的事故屡见不鲜 | 按真实访客 IP 计数，CDN 节点不背锅；UA + 官方网段双重验证，通过者不计入限速 |
| **服务端引荐归因** | 无，只透传 `Referer` 头 | 有（Web Analytics 的 `Referer` 维度），但依赖 JS beacon | 网关侧采集，爬虫与 API 客户端同样计数 |

完整引用矩阵见 [docs/comparison.md](./docs/comparison.md) —— 每一行都指向对方自己的官方文档，并标注了核对日期。

## 文档

全部文档见 [`docs/README.md`](./docs/README.md)。数据库十三张表的逐字段说明见 [表结构](./docs/schema.md)，迁移机制与版本历史见 [数据库迁移](./docs/migrations.md)。

## 开发

需要 **Rust 1.96**。提交前请跑 `make lint`；贡献代码前请读 [`AGENTS.md`](./AGENTS.md) —— 里面是规则清单，每条规则都指向说明细节的文档（索引见 [`docs/`](./docs/README.md)）。
