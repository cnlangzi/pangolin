# 与 nginx 和 Cloudflare 的对比

[English](./comparison.en-US.md)

本文对比的是 [kynocdn/pangolin](https://github.com/kynocdn/pangolin) 项目提供的带爬虫日志的自托管反向代理、开源 nginx 和 Cloudflare 托管服务。重点场景包括验证 Googlebot、按客户端 IP 限速、分析流量，以及连接内网后端。Cloudflare 套餐限制可能调整，请以官方文档为准。

## 能力矩阵

| 能力 | nginx | Cloudflare | Pangolin |
| --- | --- | --- | --- |
| **验证爬虫身份** | nginx 提供请求中自报的 `User-Agent`。标准模块不提供已验证爬虫列表，可按爬虫厂商文档另行实现验证。[模块索引](https://nginx.org/en/docs/)、[`$http_user_agent`](https://nginx.org/en/docs/http/ngx_http_core_module.html#variables) | Cloudflare 通过 [`cf.client.bot`](https://developers.cloudflare.com/ruleset-engine/rules-language/fields/reference/cf.client.bot/) 提供已知机器人的识别结果，机器人管理功能因套餐而异。[免费档](https://developers.cloudflare.com/bots/plans/free/)、[Pro 档](https://developers.cloudflare.com/bots/plans/pro/) | 匹配 `User-Agent` 后，按爬虫的 IP 网段或配置的反向 DNS 域名核验客户端 IP。爬虫日志仅收录通过验证的机器人请求。 |
| **按站点和客户端 IP 限速** | `limit_req` 按配置的键进行漏桶限速，可应用于虚拟主机或 location；real IP 模块可从受信任的代理获取客户端 IP。`limit_conn` 控制并发，不限制请求速率。[`limit_req`](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html)、[`limit_conn`](https://nginx.org/en/docs/http/ngx_http_limit_conn_module.html)、[real IP 模块](https://nginx.org/en/docs/http/ngx_http_realip_module.html) | 限速规则支持按 IP 计数，也可用 Verified Bot 字段在规则表达式中排除已验证机器人。WAF 的 Skip 动作另有自己的选项。[限速规则](https://developers.cloudflare.com/waf/rate-limiting-rules/)、[WAF Skip 选项](https://developers.cloudflare.com/waf/custom-rules/skip/options/)、[爬虫故障排查](https://developers.cloudflare.com/fundamentals/performance/improve-seo/) | 按站点配置策略、按客户端 IP 计数。部署在 CDN 或负载均衡器后时，配置对应的服务商并仅信任上游代理。已验证的机器人默认豁免，可按站点选择将其计入。 |
| **不同页面数限速** | `limit_req` 按键统计请求数，不统计同一客户端请求了多少个不同 URL。[`limit_req`](https://nginx.org/en/docs/http/ngx_http_limit_req_module.html) | 部分套餐可选路径作为计数特征。文档未列出按客户端统计不同 URL 总数的计数器。[限速规则参数](https://developers.cloudflare.com/waf/rate-limiting-rules/parameters/) | 不同页面数与总请求数分别限速。页面按路径和查询串区分，按客户端 IP 和时间窗口计数。 |
| **自定义错误页** | `error_page` 可在 HTTP、虚拟主机或 location 层配置。[`error_page`](https://nginx.org/en/docs/http/ngx_http_core_module.html#error_page) | 付费套餐提供 Custom Errors，可用的页面类型和规则因套餐而异。[Custom Errors](https://developers.cloudflare.com/rules/custom-errors/) | 可为各站点配置 `429` 和 `403` HTML 页面；IP 阻止规则和源站防护也使用 `403` 页面。 |
| **引荐归因** | 可在访问日志记录 `Referer` 头（`$http_referer`），再单独汇总。[日志模块](https://nginx.org/en/docs/http/ngx_http_log_module.html)、[请求头变量](https://nginx.org/en/docs/http/ngx_http_core_module.html#variables) | Web Analytics 通过浏览器 beacon 报告引荐来源。付费 HTTP Traffic Analytics 也可基于 Cloudflare 边缘日志按来源主机名筛选。[Web Analytics 维度](https://developers.cloudflare.com/web-analytics/data-metrics/dimensions/)、[接入方式](https://developers.cloudflare.com/web-analytics/get-started/)、[Zone Analytics](https://developers.cloudflare.com/analytics/account-and-zone-analytics/zone-analytics/) | 在网关按站点记录符合条件的外部文档导航，写入本地 `referer-YYYY-MM-DD.jsonl`，无需浏览器脚本。 |
| **流量统计** | 编译时启用 `--with-http_stub_status_module` 后，`stub_status` 提供基本的连接数和请求数；延迟或状态码分布可通过分析访问日志获取。[`stub_status`](https://nginx.org/en/docs/http/ngx_http_stub_status_module.html)、[日志模块](https://nginx.org/en/docs/http/ngx_http_log_module.html) | [Web Analytics](https://developers.cloudflare.com/web-analytics/) 使用浏览器 beacon；独立的 [Zone Analytics](https://developers.cloudflare.com/analytics/account-and-zone-analytics/zone-analytics/) 则统计包含爬虫在内的 HTTP 流量。 | `/traffic` 显示每秒请求数、字节数、错误、p50/p95/p99 延迟，以及按主机名和路径划分的数据。 |
| **限制直接访问源站** | 可使用按地址匹配的 `allow`、`deny` 规则，或在网络层限制访问。[访问控制模块](https://nginx.org/en/docs/http/ngx_http_access_module.html) | Cloudflare 公布代理 IP 段。对公开的 HTTPS 源站，它建议用站点或主机名专用的客户端证书认证回源连接；仅凭共享网段无法确认流量经过了你的站点。[Cloudflare IP 段](https://developers.cloudflare.com/fundamentals/concepts/cloudflare-ip-addresses/)、[访客 IP 请求头的信任条件](https://developers.cloudflare.com/fundamentals/reference/http-headers/#trust-visitor-ip-headers) | 源站防护用站点允许名单检查连接对端地址。允许名单可合并 CDN 公布的网段和手动填写的网段；名单为空时不拦截请求。 |
| **连接内网后端的隧道** | nginx 可代理它能够访问的后端；标准模块不包含用于发布内网服务的出站隧道客户端。[模块索引](https://nginx.org/en/docs/) | `cloudflared` 主动连接 Cloudflare 的网络。Cloudflare 在 2021 年宣布免费提供 Tunnel。[Cloudflare Tunnel](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/)、[2021 年公告](https://blog.cloudflare.com/tunnel-for-everyone/) | `pangolin-tun` 连接你自己的网关，优先使用 QUIC，支持 WebSocket/TCP 回退。隧道客户端无需开放入站端口。 |

## 如何选择

- 如果要自行组合路由、限速和日志配置，或已有独立的分析工具，可以选择 **nginx**。
- 如果需要托管边缘网络、WAF 和流量分析，或希望将内网服务接入该边缘网络，可以选择 **Cloudflare**，也可以把它部署在 Pangolin 前面。
- 如果要自行运行网关并保留它所处理请求的本地记录，可以选择 **Pangolin**。做 SEO 审计时，可在爬虫日志中查看经过验证的 Googlebot 请求了什么、收到了什么响应。Pangolin 也支持按域名管理 HTTPS，并通过自托管隧道连接内网后端。

部署细节和对应的管理界面见[功能指南](./features.md)，或直接查看[安装与上线](./getting-started.md)。
