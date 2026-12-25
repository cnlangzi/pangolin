# 用包管理器安装

[English](./packaging.en-US.md)

Linux 上推荐使用 Pangolin 的签名软件包仓库。先为对应的发行版添加仓库，再用 `apt` 或 `dnf` 安装和升级。

```bash
sudo apt install pangolin-ngx     # Debian / Ubuntu
sudo dnf install pangolin-ngx     # RHEL / Rocky / Alma
```

Linux 和 macOS 也可以用[一键安装脚本](./getting-started.md#一键安装)（`curl … | sudo sh`）或[手动安装发布归档](./getting-started.md#手动安装)。这两种方式都需要自行管理升级。

[容器镜像](./getting-started.md#用容器镜像安装)使用软件包中的二进制和配置：`ghcr.io/kynocdn/pangolin-ngx` 是网关，`ghcr.io/kynocdn/pangolin-tun` 是隧道客户端。例如 `docker pull ghcr.io/kynocdn/pangolin-ngx:v0.3.0`。

## 装之前

### 支持的发行版

包的依赖里写着**实测**的 glibc 下限 —— 不是写死的常量，是构建时从要打包的那个二进制里读出来的最高 `GLIBC_x.y` 符号版本。当前是 **2.34**。

| 发行版 | glibc | 支持 |
| --- | --- | --- |
| Debian 12 / 13 | 2.36 / 2.41 | 是 |
| Ubuntu 22.04 / 24.04 | 2.35 / 2.39 | 是 |
| Rocky 9 / Alma 9 / RHEL 9 | 2.34 | 是 |
| Debian 11 | 2.31 | 否 |
| RHEL 8 / CentOS 7 | 2.28 / 2.17 | 否 |

glibc 比下限低的机器上，`apt` / `dnf` 会直接拒绝安装并说明版本不满足 —— 不会装出一个跑不起来的二进制。

### 架构

`amd64` 和 `arm64` 都有。仓库里两个架构共用同一份 rpm 元数据，`dnf` 自己按架构挑包。

## Debian / Ubuntu

### 1. 装公钥

仓库的元数据是签名的，apt 得先知道用哪把公钥验签。

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
```

### 2. 加源

```bash
echo "deb [signed-by=/etc/apt/keyrings/pangolin-archive-keyring.gpg] https://kynocdn.github.io/pangolin stable main" \
  | sudo tee /etc/apt/sources.list.d/pangolin.list
```

### 3. 装

```bash
sudo apt update
sudo apt install pangolin-ngx
```

软件包会启用网关服务以便开机启动，但不会立即启动。先修改 `/etc/pangolin/ngx.yml`，更换管理密码、收窄管理界面监听地址并填写 ACME 联系邮箱。见[上线前必改](./getting-started.md#上线前必改)。

```bash
sudo systemctl start pangolin-ngx
```

在能访问内网后端的主机上单独安装隧道客户端：

```bash
sudo apt install pangolin-tun
```

安装后不会启用 `pangolin-tun` 服务。请先在网关管理界面注册隧道节点，把匹配的 `(name, token)` 凭证填入 `/etc/pangolin/tun.yml`，再启动服务。

## RHEL / Rocky / Alma

### 1. 加源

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

`gpgcheck=1` 验包签名，`repo_gpgcheck=1` 验仓库元数据签名 —— 两个都开。

### 2. 装

```bash
sudo dnf install pangolin-ngx
```

启动网关前，先编辑 `/etc/pangolin/ngx.yml`。见[上线前必改](./getting-started.md#上线前必改)。

```bash
sudo systemctl start pangolin-ngx
```

## 公钥指纹

运营者可以离线核对仓库公钥是不是真的那把：

```bash
gpg --show-keys --with-fingerprint /etc/apt/keyrings/pangolin-archive-keyring.gpg
```

```
pub   rsa4096 2026-12-15 [SC]
      8F20 3336 C201 90AA B01D  4C36 2181 D83D 6610 8B18
uid                      Pangolin Archive Key <noreply@github.com>
```

**指纹：`8F203336C20190AAB01D4C362181D83D66108B18`**

这把归档密钥用于签署 apt 和 RPM 仓库元数据及仓库中的 RPM 包，不用于签署发布归档，也不属于任何个人。轮换流程见[发布流程](./release.md#packages-and-the-repository)。

## 包里有什么

> 包元数据里的维护者地址目前是占位的 `Pangolin maintainers <noreply@github.com>` —— 发布前要换成真实的联系邮箱。

| 包 | 装什么 |
| --- | --- |
| `pangolin-ngx` | 网关：`/usr/bin/pangolin-ngx`、systemd unit、`/etc/pangolin/ngx.yml` |
| `pangolin-tun` | 隧道客户端：`/usr/bin/pangolin-tun`、systemd unit、`/etc/pangolin/tun.yml` |

网关的运行期目录：

| 路径 | 权限 / 属主 | 装什么 |
| --- | --- | --- |
| `/var/lib/pangolin/` | 0750 pangolin:pangolin | `pangolin.db`（SQLite）、`certs/`（ACME 证书） |
| `/var/log/pangolin/bots/` | 0750 pangolin:pangolin | Bot 日志 JSONL |
| `/var/log/pangolin/referers/` | 0750 pangolin:pangolin | 引荐日志 JSONL |
| `/var/log/pangolin/access/` | 0750 pangolin:pangolin | 访问日志 JSONL |
| `/var/cache/pangolin/bots/` | 0750 pangolin:pangolin | knownbots 的地址列表缓存 |
| `/var/cache/pangolin/cache/` | 0750 pangolin:pangolin | 边缘缓存的磁盘层（静态资源缓存，见 [design/cache.md](design/cache.md)） |
| `/etc/tmpfiles.d/pangolin.conf` | 0644 root:root | 创建三个日志目录；保留期由网关自己管（`system_config` 行上的保留天数，issue #406） |

隧道客户端将首次连接信任的指纹和 QUIC 失败记录保存在 `/var/lib/pangolin-tun/`。日志写入 stderr，由 systemd 收入日志系统，不单独写日志文件。

**运行期状态一律不在包里。** 包里只有二进制、unit、配置模板和空目录骨架 —— 数据库、证书、日志都是服务自己写的。包管理器拥有它们的话，每次升级都会被覆盖掉。

只需要隧道的内网后端主机只需安装 `pangolin-tun`。隧道客户端向外发起连接，不监听 80 或 443。网关默认用 TCP 80 提供 HTTP、用 TCP 443 提供 HTTPS，直接部署站点的 HTTP/3 使用 UDP 443。网关的隧道监听器默认使用 UDP 9001 提供 QUIC，并使用 TCP 9001 提供 WebSocket/TCP 回退。端口开放条件见[上线前必改](./getting-started.md#上线前必改)。

### 配置文件是 conffile

软件包将 `/etc/pangolin/ngx.yml` 和 `/etc/pangolin/tun.yml` 标记为配置文件（软件包定义中的 `config|noreplace`）。如果包管理器提示用新模板替换，请保留本地配置，并单独检查新模板。

> **从旧版隧道客户端配置升级。** `tun.yml` 原来是扁平的
> `server:` / `token:` / `name:`，现在是 `gateways:` 列表（一个网关
> 一项）。新版二进制无法读取保留下来的旧格式（`missing field gateways`）。
> 升级时，postinstall 检测到该格式就会停止隧道客户端，并列出需要迁移的字段。改完再
> `systemctl start pangolin-tun`。迁移的完整说明见
> [`configuration.md`](./configuration.md#migrating-from-the-flat-format)。

### 版本号

包版本来自发布 tag：`v` 前缀去掉，Debian revision 是 `1`。

| tag | deb | rpm |
| --- | --- | --- |
| `v0.3.0` | `0.3.0-1` | `0.3.0-1`（Version 0.3.0 / Release 1） |
| `v1.2.3-rc1` | `1.2.3~rc1-1` | `1.2.3~rc1-1` |

预发布版本使用 `~`，因此排序早于对应的正式版本：`1.2.3~rc1-1 < 1.2.3-1`。

二进制自己的 `--version` 输出的是另一个来源 —— `v0.3.0` 形态，来自编译进二进制的 workspace 版本。两者对得上，但不是同一个字符串。

## 升级

> **源地址变了。** 本仓库 2026 年 12 月从 `cnlangzi` 迁到了 `kynocdn`，旧的源地址
> `https://cnlangzi.github.io/pangolin` 已经不再提供这个包仓库。升级前先把源地址改成
> `https://kynocdn.github.io/pangolin`：
>
> - Debian / Ubuntu：编辑 `/etc/apt/sources.list.d/pangolin.list`
> - RHEL / Rocky / Alma：编辑 `/etc/yum.repos.d/pangolin.repo`
>
> 不改的话，`apt update` 会报 404，`dnf upgrade` 会找不到包。

```bash
sudo apt update && sudo apt upgrade        # Debian / Ubuntu
sudo dnf upgrade                           # RHEL / Rocky / Alma
```

升级会替换二进制和 systemd unit。正常情况下，`systemctl try-restart` 重启已运行的服务，不启动已停止的服务。正在运行的隧道客户端若使用旧的扁平配置，会被停止以便迁移。要手动重启网关：

```bash
sudo systemctl restart pangolin-ngx
```

升级不会改动 unit 的 enable 状态：你手动 `systemctl disable` 过的服务，升级后仍然是关的。

## 卸载

```bash
sudo apt remove pangolin-ngx               # Debian / Ubuntu
sudo dnf remove pangolin-ngx               # RHEL / Rocky / Alma
```

卸载会停服务、把 unit 从开机序列里摘掉，但**不删运行期数据** —— `/var/lib/pangolin/` 里的数据库和证书还在。确认不要了再手工删：

```bash
sudo rm -rf /var/lib/pangolin
```

在 Debian 和 Ubuntu 上，`apt remove` 会保留 `/etc/pangolin/ngx.yml`。要一并删除该配置，请用 `purge`：

```bash
sudo apt purge pangolin-ngx      # Debian / Ubuntu
```

## 从 `/usr/local/pangolin` 迁移

用归档或[一键安装脚本](./getting-started.md#一键安装)装过的旧版本，数据在 `/usr/local/pangolin/`。包用的是另一套路径（`/usr/bin`、`/etc/pangolin`、`/var/lib`），**两边没有任何一个路径是重合的**。

安装后的 `postinstall` 脚本会在发现旧安装时打印警告，但不会迁移或删除数据，也不会中断安装。

手工步骤：

```bash
# 1. 停掉旧服务
sudo systemctl stop pangolin-ngx        # 旧脚本装的是同一个 unit 名

# 2. 装包
sudo apt install pangolin-ngx

# 3. 搬数据库（网关的数据库在工作目录里，文件名固定是 pangolin.db）
sudo cp -a /usr/local/pangolin/pangolin.db /var/lib/pangolin/pangolin.db
sudo chown pangolin:pangolin /var/lib/pangolin/pangolin.db

# 4. 搬证书（如果你用的是自签的证书 blob）
sudo cp -a /usr/local/pangolin/certs/. /var/lib/pangolin/certs/
sudo chown -R pangolin:pangolin /var/lib/pangolin/certs

# 5. 改配置：路径不一样了
#    /usr/local/pangolin/ngx.yml  →  /etc/pangolin/ngx.yml
#    里面的 cert_dir、log.bot.dir、log.referer.dir 都要改成 /var/lib/… 和 /var/log/…
sudo vi /etc/pangolin/ngx.yml

# 6. 起新的
sudo systemctl start pangolin-ngx
```

第 5 步不能跳：旧配置里的路径是相对工作目录的，新配置里的路径是绝对的，两套路径语义不同。

确认新网关跑起来了之后，旧目录可以删：

```bash
sudo rm -rf /usr/local/pangolin
```

## 故障排除

### `NO_PUBKEY` / `The following signatures couldn't be verified`

公钥没装或者装错了。

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://kynocdn.github.io/pangolin/pangolin-archive-keyring.gpg \
  | sudo tee /etc/apt/keyrings/pangolin-archive-keyring.gpg > /dev/null
sudo apt update
```

指纹不匹配时，先确认项目是否轮换了密钥，再决定是否信任下载的公钥。见[公钥指纹](#公钥指纹)。

### `apt update` 报 `Release file expired`

Pangolin 仓库不发布 `Valid-Until`。先检查报错指的是哪个源，必要时更正后重新执行 `sudo apt update`。当前 Pangolin 源地址见[升级](#升级)。

### `apt install` 说 `libc6 (>= 2.34) ... but your version of libc6 is older`

机器的 glibc 低于实测下限。看[支持的发行版](#支持的发行版)那张表。

### `dnf install` 报 `package ... requires glibc >= 2.34`

系统的 glibc 低于软件包要求的版本。见[支持的发行版](#支持的发行版)。

### 装完了服务起不来

```bash
sudo systemctl status pangolin-ngx
sudo journalctl -u pangolin-ngx -n 50
```

如果日志提示地址已被占用，可能已有其他服务监听 80 或 443。可以用 `sudo ss -tlnp | grep ':80'` 查看监听 80 端口的进程。

对外提供服务前，还要在 `/etc/pangolin/ngx.yml` 更换默认的 `admin.password`，收窄 `admin.addr`（默认 `0.0.0.0:9081`），并将 `acme.email` 改为可收信的地址。这些是生产配置要求，不是端口冲突的原因。

### 隧道节点反复重启

```bash
sudo journalctl -u pangolin-tun -n 50
```

如果网关拒绝握手，检查管理界面的隧道节点凭证是否与客户端配置的 `(name, token)` 一致。更正后执行 `systemctl start pangolin-tun`。

### `sudo apt install pangolin-ngx` 说 `trying to overwrite ... which is also in package`

这个报错会列出已经拥有该文件的另一个软件包。重试前先检查报错中的包名和路径。`/usr/local/pangolin` 下的手工安装本身不会造成软件包所有权冲突；如果同时存在这种安装，另见[迁移步骤](#从-usrlocalpangolin-迁移)。

### 想确认装的是哪一版

```bash
dpkg -l pangolin-ngx        # Debian / Ubuntu
rpm -q pangolin-ngx         # RHEL / Rocky / Alma
/usr/bin/pangolin-ngx --version
```

前两个是包版本，第三个是二进制自己报的版本。
