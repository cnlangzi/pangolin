# 安装与上线

[English](./getting-started.en-US.md)

这份文档带一个站点运营者从零到上线：三条安装路径、上线前必须逐条改的清单、以及日常运维要知道的配置位置。网关到底能替你做什么，见 [features.md](./features.md)。

## 快速开始

### 用包管理器安装

Linux 上的推荐路径：仓库自己托管 apt / yum 源，包在仓库里签名，`apt upgrade` / `dnf upgrade` 跟着版本走。

```bash
sudo apt install pangolin-ngx     # Debian / Ubuntu
sudo dnf install pangolin-ngx     # RHEL / Rocky / Alma
```

先加源：

```bash
# Debian / Ubuntu
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
sudo apt update
```

```ini
# RHEL / Rocky / Alma —— /etc/yum.repos.d/pangolin.repo
[pangolin]
name=Pangolin
baseurl=https://kynocdn.github.io/pangolin/rpm/
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=https://kynocdn.github.io/pangolin/pangolin-archive-keyring.asc
```

安装**不会启动服务** —— 网关只是被 enable 了，改完配置再起：

```bash
sudo systemctl start pangolin-ngx
```

隧道节点是另一个包（`sudo apt install pangolin-tun`），它连 enable 都不做：它得先在网关的管理界面里建好 `(name, token)` 行才能连上。

完整流程 —— 公钥指纹、受支持的发行版、升级、卸载、从 `/usr/local/pangolin` 迁移、故障排查 —— 见 [用包管理器安装](./packaging.md)。

### 用容器镜像安装

不想在机器上装包，直接用官方镜像（`linux/amd64` 和 `linux/arm64` 都有）：

```bash
docker pull ghcr.io/kynocdn/pangolin-ngx:v0.3.0
```

> **镜像换了命名空间。** 镜像现在发布在 `ghcr.io/kynocdn/` 下。旧的命名空间
> `ghcr.io/cnlangzi/` 冻结在 `v0.0.7`：旧命令 `docker pull
> ghcr.io/cnlangzi/pangolin-ngx:latest` 仍然拉得到镜像，但拉到的是过期版本，而且
> 不报错。换用 `ghcr.io/kynocdn/pangolin-ngx`。

镜像里的二进制和配置和 deb 包**完全一样**（配置在 `/etc/pangolin/ngx.yml`，端口是 `80` / `443`），只是换了个运行方式。跑起来：

```bash
docker run -d --name pangolin-ngx \
  -p 80:80 -p 443:443 -p 9081:9081 \
  -p 9001:9001/udp -p 9001:9001 \
  -v pangolin-data:/var/lib/pangolin \
  -v pangolin-logs:/var/log/pangolin \
  -v pangolin-cache:/var/cache/pangolin \
  ghcr.io/kynocdn/pangolin-ngx:v0.3.0
```

三个 volume 分别对应数据库、证书和日志、爬虫缓存 —— **不挂 volume，容器删了数据就没了**。

隧道节点是另一个镜像：

```bash
docker run -d --name pangolin-tun \
  -v pangolin-tun-data:/var/lib/pangolin-tun \
  ghcr.io/kynocdn/pangolin-tun:v0.3.0
```

隧道节点**不需要任何入站端口** —— 它主动去连网关的 `tunnel.addr`（默认 `0.0.0.0:9001`），连接建立后网关在这条连接上反向开流。所以只要这个容器能**出站**连到网关的 9001 就行。

镜像以 **root** 运行：打包版配置绑的是 `80` / `443` 特权端口，非 root 绑不了。容器本身就是隔离边界。

⚠ **上生产之前**（完整清单见[上线前必改](#上线前必改)）：

- [ ] **`admin.password` 换掉。** 镜像里的配置默认是 `admin`，这是公开值，网关**不会**对它告警。
- [ ] **`admin.addr` 收窄。** 默认 `0.0.0.0:9081`，等于把管理界面对整个网络开放。
- [ ] **`acme.email` 填真的邮箱。** 默认是空字符串。
- [ ] **改配置就挂自己的文件。** 把改好的 `ngx.yml` 挂到 `/etc/pangolin/ngx.yml`，容器启动时读挂进来的那份 —— 镜像里那份不承诺不可变，和 deb 包的 conffile 语义一致。
- [ ] **隧道节点要先在网关管理界面里建 `(name, token)` 行**，再把 token 填进挂进去的 `tun.yml`，否则握手被拒。

镜像契约和发布流程见 [release 流程](release.md)。

### 从源码构建

需要 Rust 1.96。

```bash
git clone https://github.com/kynocdn/pangolin.git
cd pangolin
make build
```

`make build` 会产出两个二进制：

```
./bin/pangolin-ngx
./bin/pangolin-tun
```

第一个是网关，第二个是隧道节点。它会顺带构建管理界面的 CSS（`make build-css`，需要联网下载一次 Tailwind CLI），否则管理界面会没有样式。

用仓库自带的开发配置跑起来：

```bash
make start-ngx
```

网关会读当前目录的 `./ngx.yml`，监听 `8000` / `8443`，管理界面在 `http://127.0.0.1:9081/`（默认账号密码都是 `admin`）。**上生产之前请先看[上线前必改](#上线前必改)。**

### 一键安装

一键安装脚本按组件安装（支持 Linux x86_64 / arm64 和 macOS Apple Silicon / Intel）。网关和隧道节点通常部署在不同机器上，脚本每次只安装你指定的那个组件：

```bash
# 网关
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- ngx

# 隧道节点
curl -fsSL https://github.com/kynocdn/pangolin/releases/latest/download/install.sh | sudo sh -s -- tun
```

脚本按以下顺序执行：

1. 识别平台（`uname -s` / `uname -m`）和组件（`ngx` / `tun`），确定对应的发布归档；
2. 解析版本：默认跟随 `releases/latest` 使用**最新稳定版**，也可以通过 `PANGOLIN_VERSION=v0.3.0` 固定版本；
3. 下载归档、`SHA256SUMS.txt` 和所选组件的 systemd unit，并逐一校验 SHA-256 摘要；
4. 校验通过后才写入磁盘：解包到 `/usr/local/pangolin`，只安装所选组件的二进制（权限 `0755`）和配置（权限 `0600`）；安装网关时还会创建 `certs/`、`logs/bots/`、`logs/referers/` 和 `logs/access/` 目录；
5. 安装网关时会改写 `ngx.yml` 中的五项生产配置（端口、管理密码、ACME 邮箱、日志级别）；`tun.yml` 保持原样；
6. 在 Linux 上创建 `pangolin` 系统用户并安装所选组件的 systemd unit：网关会被启用并启动；隧道节点安装后保持停止，等配置好 `(name, token)` 和 `tun.yml` 后再执行 `systemctl enable --now pangolin-tun`。

如果摘要校验失败，脚本会在**写入任何文件之前**退出，安装目录不会留下残留文件。重复执行也是安全的：已有的 `ngx.yml` / `tun.yml` 会保留，旧二进制和 systemd unit 会先改名为 `.bak` 再替换；正在运行的网关会自动重启并切换到新二进制。

安装网关后，`/usr/local/pangolin` 下就是可以直接运行的网关：Linux 上 `pangolin-ngx` 已作为 systemd 服务启动，监听 `80` / `443`；管理界面位于 `http://<host>:9081/`（默认账号 `admin`，默认密码 `pangolin`）。

脚本支持的参数与环境变量：

| 参数 / 变量 | 默认值 | 说明 |
| --- | --- | --- |
| 第一个参数 / `PANGOLIN_COMPONENT` | 必填 | 要安装的组件：`ngx`（网关）或 `tun`（隧道节点）。推荐写成 `... \| sudo sh -s -- ngx`，也可以设置环境变量 `PANGOLIN_COMPONENT=tun` |
| `PANGOLIN_VERSION` | 空（最新稳定版） | 固定要安装的版本，`0.3.0` 和 `v0.3.0` 均可。仅支持**包含打包配置（`ngx.yml` / `tun.yml`）和 systemd unit 的版本**；更早的版本请参考下方的手动安装 |
| `PANGOLIN_INSTALL_DIR` | `/usr/local/pangolin` | 安装目录（必须是绝对路径） |
| `PANGOLIN_BASE_URL` | `https://github.com/kynocdn/pangolin/releases/download` | 下载地址前缀 |
| `PANGOLIN_LATEST_URL` | `https://github.com/kynocdn/pangolin/releases/latest` | 最新版本的解析地址 |
| `PANGOLIN_NO_SERVICE` | 未设置 | 设为 `1` 时跳过创建系统用户、安装 unit 以及所有 `systemctl` 调用 |
| `PANGOLIN_SYSTEMD_DIR` | `/etc/systemd/system` | systemd unit 的安装目录 |

macOS 没有 systemd：脚本只写入文件（安装网关时会改写配置），然后输出所选组件的启动命令。`80` / `443` 是特权端口，请以 root 运行网关，或将 `addr.http` / `addr.https` 改回 `8000` / `8443`。

### 手动安装

每次发布会在 GitHub Releases 上按平台放一组归档和一份校验和。Linux（`linux_amd64` / `linux_arm64`）和 macOS（`macos_arm64` / `macos_x64`）是 `.tar.gz`，里面有四个文件：

| 文件 | 说明 |
| --- | --- |
| `pangolin-ngx` | 网关二进制 |
| `pangolin-tun` | 隧道节点二进制 |
| `ngx.yml` | 网关配置模板（含管理密码，权限 0600） |
| `tun.yml` | 隧道节点配置模板（含 bearer token，权限 0600） |

Windows（`windows_amd64` / `windows_arm64`）是 `.zip`，只含 `pangolin-tun.exe` 和 `tun.yml` —— 网关依赖 Unix-only API，没有 Windows 版。

下载、校验、解包（下面用 `v0.3.0` 举例，把它换成你要安装的版本号）：

```bash
VERSION=v0.3.0
curl -LO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/pangolin_${VERSION}_linux_amd64.tar.gz"
curl -LO "https://github.com/kynocdn/pangolin/releases/download/${VERSION}/SHA256SUMS.txt"

sha256sum -c SHA256SUMS.txt

sudo mkdir -p /usr/local/pangolin
sudo tar -xzf "pangolin_${VERSION}_linux_amd64.tar.gz" -C /usr/local/pangolin
```

（`v0.0.2` 及更早的归档里只有两个二进制，没有这两个配置文件。）

解包之后，`/usr/local/pangolin` 里就是上表那四个文件。跑起来：

```bash
cd /usr/local/pangolin
./pangolin-ngx
```

归档里的 `ngx.yml` / `tun.yml` 是**开发默认值**，不是生产配置 —— 端口、管理密码、路径、token 全都要改，清单见[上线前必改](#上线前必改)。

> 上面是 Linux amd64 的例子；其他平台把文件名里的 `linux_amd64` 换成 `linux_arm64` / `macos_arm64` / `macos_x64` 即可。Windows 的 `.zip` 用资源管理器或 `tar -xf pangolin_${VERSION}_windows_amd64.zip` 解包。完整产物清单和平台策略见 [release 流程](release.md)。

## 上线前必改

发布归档里的配置是为了让 `make start-ngx` 在开发机上不用提权就能跑起来的。**它不能原样上生产。** 一键安装已经替你做掉了一部分，剩下的逐条改 —— 每条都有原因：

### 一键安装已经替你做了

（手动安装归档的话，下面这几条要自己改。）

- [x] **`addr.http` / `addr.https` → `0.0.0.0:80` / `0.0.0.0:443`。** 归档里是 `8000` / `8443`（开发默认值）。80 和 443 是特权端口，需要 root 或者 `CAP_NET_BIND_SERVICE` —— 仓库里打包好的 systemd unit 已经授予了后者，非特权用户也能绑。
- [x] **`admin.password` → `pangolin`。** 归档里是 `admin`。**但 `pangolin` 是公开值，还是得换 —— 见下面。**
- [x] **`acme.email` → `pangolin@<主机名>.local`。** 归档里是空字符串。**但这不是真邮箱，还是得换 —— 见下面。**
- [x] **`log.level` → `info`。** 归档里是 `debug`。嘈杂的部署可以再降到 `warn`。
- [x] **落盘权限**：二进制 `0755`，`ngx.yml` / `tun.yml` `0600`（里面是管理密码和 bearer token）。
- [x] **运行目录**：`certs/`、`logs/bots/`、`logs/referers/`、`logs/access/`。
- [x] **`pangolin` 系统用户、systemd unit、启动网关**（Linux；macOS 上没有 systemd，改为打印启动命令）。

### 仍然要手工做的

- [ ] **`admin.password` 换掉。** 脚本写的是 `pangolin`，这是公开值。网关**不会**对这个默认值发任何告警，日志里也看不出来。
- [ ] **`admin.addr` 收窄。** 归档里是 `0.0.0.0:9081`，等于把管理界面暴露在整个网络上。改成 `127.0.0.1:9081`（走 SSH 端口转发访问）或者放到只对内网开放的地址上。
- [ ] **`acme.email` 填真的邮箱。** 脚本写的是 `pangolin@<主机名>.local` —— 这只是个占位，不是能收信的地址。
- [ ] **`acme.cert_dir`、`log.file`、`log.bot.dir`、`log.referer.dir`、`log.access_log_dir` 全部改成绝对路径。** 归档里是相对路径（`./certs`、`./logs/bots`、`./logs/referers`、`./logs/access`），跟着**工作目录**走。systemd unit 的工作目录是 `/usr/local/pangolin`，日志会散落在你没想到的地方。`log.file` 默认是空字符串（只写 stderr，不落盘），要留文件的话给一个绝对路径，例如 `/var/log/pangolin/pangolin.log`。
- [ ] **`tunnel.addr` 改成对外地址，并且 UDP 9001 必须可达。** QUIC 和 WebSocket/TCP 回退**共用同一个端口号** —— 一个走 UDP、一个走 TCP。只放行 TCP 的防火墙规则会让 QUIC 握手失败，隧道被迫退回到未加密的回退路径上。
- [ ] **UDP 443 必须可达。** 网关的 HTTP/3 端点**和 HTTPS 监听器共用同一个端口号** —— 一个走 UDP（QUIC）、一个走 TCP。只放行 TCP 的防火墙规则会让 HTTP/3 握手失败，客户端回落到 HTTP/2 和 HTTP/1.1（功能正常，只是少了 h3）。不想在公网上开 UDP 的话，把配置里的 `[tls] enable_h3` 设成 `false` —— **而且要设**：端点绑不上 UDP 端口的时候，接管（reload）会直接失败，因为少一个端点就等于把所有的 h3 客户端永久推回 TCP。
- [ ] **想让浏览器发现 HTTP/3，就填 `[tls] alt_svc_port`。** 端点默认是开着的，但网关不知道客户端看到的是哪个端口（前置负载均衡可能改过），所以默认**不**发 `Alt-Svc` 响应头 —— 填了这个键，响应里才会有 `Alt-Svc: h3=":443"; ma=300`。
- [ ] **`tun.yml` 的 `gateways` 列表里的 `server`、`token`、`name` 全部换掉。** 归档里分别是 `127.0.0.1:9001`、`dev`、`local`。`server` 要指向网关的 `tunnel.addr`；`token` 必须是一个真 token；`name` 是这个隧道节点的名字。要连多个网关就往列表里再加一项 —— 每个网关一条独立会话。
- [ ] **在管理界面里创建对应的 `(name, token)` 行。** 网关**不会**自动注册隧道节点 —— 握手时拿不到匹配的行就直接拒绝。这一行必须在 tun 连上来之前就建好。建好之后 `systemctl enable --now pangolin-tun` 才起得来。

另外：`ngx.yml` 和 `tun.yml` 里都有密钥，权限保持 `0600`；一键安装和归档都已经是这个权限了。

## 运维

### 配置文件位置

| 程序 | 默认路径 | 覆盖方式 |
| --- | --- | --- |
| `pangolin-ngx` | 当前工作目录下的 `./ngx.yml` | `--config <path>`（短写 `-c`） |
| `pangolin-tun` | 当前工作目录下的 `./tun.yml` | `--config <path>`（短写 `-c`） |

**没有搜索路径** —— 只读你给的那一个路径，不存在"先找 `./` 再找 `/etc/`"这种回退。仓库里打包好的 systemd unit 用的是 `WorkingDirectory=/usr/local/pangolin` 加 `ExecStart=/usr/local/pangolin/pangolin-ngx --config /usr/local/pangolin/ngx.yml`。

### 环境变量覆盖

两个配置文件都用 `figment` 加载，环境变量在 YAML 之上**逐字段**覆盖：

- 前缀：`NGX_` 对应 `ngx.yml`，`TUN_` 对应 `tun.yml`；
- 嵌套键的分隔符是**双下划线** `__`；
- 变量名按小写匹配配置键；
- **列表整体覆盖** —— 环境变量没法指向列表里的某一项，所以 tun 的 `gateways` 列表由 `TUN_GATEWAYS` 整个替换。

```bash
NGX_ADDR__HTTP=":8080" ./pangolin-ngx
NGX_ADMIN__PASSWORD=secret ./pangolin-ngx
NGX_ACME__CERT_DIR=/etc/pangolin/certs ./pangolin-ngx
TUN_GATEWAYS='[{server="gw.example.com:9001",token="abc123",name="office"}]' ./pangolin-tun
TUN_LOG__LEVEL=debug ./pangolin-tun
```

优先级：shell 里已经 export 的环境变量 > `.env` 文件 > YAML 里的值。加载器不会去扫 YAML 文本里的 `$VAR` 占位符。完整字段表见 [`configuration.md`](./configuration.md)。

### 日志与 JSONL 输出

| 键 | 默认值 | 说明 |
| --- | --- | --- |
| `log.level` | `info` | `trace` / `debug` / `info` / `warn` / `error`。归档里是 `debug`。 |
| `log.file` | 空 | 空字符串 = 只写 stderr，不落盘。 |
| `log.bot.dir` | `./logs/bots` | 爬虫 JSONL 目录，文件名 `bot-YYYY-MM-DD.jsonl`。 |
| `log.bot.cache_dir` | `./logs/bots/cache` | knownbots 的地址列表缓存根目录。 |
| `log.referer.dir` | `./logs/referers` | 引荐 JSONL 目录，文件名 `referer-YYYY-MM-DD.jsonl`。 |
| `log.access_log_dir` | `./logs/access` | 访问日志 JSONL 目录，文件名 `access-YYYY-MM-DD.jsonl`，每个被代理的请求一行。 |

三个 JSONL 都**按 UTC 日轮转**。访问日志也在落盘：每个被代理的请求在 `log.access_log_dir` 下留一行，写盘由后台任务完成，**不会拖慢转发**。流量统计仍然只在内存里。

数据库是 SQLite，文件固定在**当前工作目录下的 `pangolin.db`** —— 这个路径**没有配置项，也没有命令行开关**，想换目录就换一个工作目录跑二进制。十四张表的逐字段说明见 [表结构](./schema.md)；迁移机制、版本历史与数据库位置见 [数据库迁移](./migrations.md)。
