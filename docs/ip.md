# IP 信誉度与流媒体解锁（`ip.quality`、`ip.media`）

[返回文档目录](README.md) | [简体中文首页](../README.zh-CN.md)

`[IP]` 章节完全由 Rust 原生双栈直连探针驱动（无需下载任何外部工具，且**强制绕过 `HTTPS_PROXY` / `ALL_PROXY` 等代理环境变量**），分别从安全声誉与内容/服务可用性两个维度评估主机的公网 IPv4 与 IPv6 地址：**`ip.quality`** 检测 IP 纯净度、RIR 注册局归属、多源地理位置明细、黑名单与 25 端口发信能力；**`ip.media`** 检测全球五大洲流媒体、主流 AI 平台与搜索/社区风控共 7 大分组 77 项服务的解锁状态。

---

## 1. IP 信誉度与网络身份：`ip.quality`

| 属性 | 说明 |
|---|---|
| 插件 ID | `ip.quality`（所属分组：`ip`） |
| 适用平台 | 全平台（需具备至少一个已探明公网出口地址的 IPv4 或 IPv6 协议栈） |
| 依赖工具 | 无（纯内置 HTTPS、UDP/TCP DNS 与 SMTP Socket 探针） |
| 超时上限 | `3 分钟` |

### 四大检测维度

1. **10 源网络身份聚合、RIR 注册局归属与多源地理位置对照表**：
   - 并发查询 10 个免 API Key 权威数据源：`Scamalytics`、`ProxyCheck`、`ipapi.is`、`GreyNoise`、`Shodan`（InternetDB）、`RIPEstat`、`IPinfo`、`Cloudflare`（`/cdn-cgi/trace`）、`DB-IP` 与 `IPWHOIS`。
   - **RIR 注册局信息与 5 源独立地理位置子表（`Geolocation`）**：优先从 RIPEstat 的五大 RIR 官方每日分配账本（`rir-stats-country` / `delegated-*-extended-latest`）提取 IP 段顶层注册局与注册国家码（如 `RIPE (DE)`、`ARIN (US)`；在 `whois` 回退解析时自动过滤客户子段 `ASSIGNED PA` / `SUB-ALLOCATED PA` 等自填定位属性，确保反映真实顶层注册局分配）；同时在独立的 **地理位置（`Geolocation`）** 子表中并列展示 5 家独立定位源（`IPinfo`、`Cloudflare`、`IPWHOIS`、`DB-IP`、`ipapi.is`；不含底层复用 `DB-IP` 的 `ProxyCheck`，且对本机直连 `Cloudflare /cdn-cgi/trace` 严格校验回显 `ip=` 与待测地址一致）各自返回的国家码及城市/州省（不做黑盒投票聚合或主观的“原生/广播 IP”判定）。
   - **双 ISP 识别（`ASN type` vs `Company type`）与多源交叉推导**：分别解析自治系统运营商类型（`ASN type`，融合 `ipapi.is`、`IPWHOIS`、`ProxyCheck` 与 `Shodan`）与 IP 段接入/持有机构类型（`Company type`，融合 `ipapi.is`、`Scamalytics` 物理接入类型 `cable`/`dsl`/`fttx`/`wireless` 及机房核验标记，在免费层 `ipapi.is` 省略嵌套 `company.type` 时依然能独立区分“ISP 自治域下的机房服务器子段”与“真双 ISP 家宽”），归一为家庭宽带（`residential`）、机房托管（`hosting`）、企业专线（`business`）、蜂窝移动网络（`mobile`）、教育科研网（`education`）、政府机构（`government`）或 CDN（`cdn`）。当 `ASN type` 与 `Company type` 同为家庭宽带时，自动标注 **`dual ISP`（双 ISP）**，若不同数据源对 `ASN type` 存在分歧亦一并列出。

2. **多源欺诈评分、威胁情报与 7 类风险因子投票**：
   - **欺诈与安全评分表**：并列展示 IPv4 / IPv6 在 `Scamalytics`（`0-100` 欺诈分）、`ProxyCheck`（`0-100` 风险分）、`ipapi.is`（滥用比率与风险等级）、`GreyNoise`（近 90 天公网扫描行为噪音分类与 RIOT 良性服务标记）以及 `Shodan`（历史暴露开放端口数、关联 CVE 漏洞数与威胁标签）的结果。
   - **7 类风险因子交叉验证**：对 **代理（`Proxy`）、VPN（`Vpn`）、Tor 节点（`Tor`）、数据中心（`Datacenter`）、滥用记录（`Abuser`）、自动化爬虫（`Robot`）、保留/未路由地址（`Bogon`）** 七项指标分别统计“参与给出明确布尔结论的数据源总数”与“标记命中的具体数据源名称”（如 `flagged (2/4: ProxyCheck, ipapi.is)` 或 `clean (0/4)`），避免单一数据库误报定性。

3. **25 个公共 DNSBL 实时黑名单扫描（含递归拒绝去噪）**：
   - 读取本机 `/etc/resolv.conf` 中的最多前 3 个有效递归 DNS 服务器，以 12 并发构造反向 IP 域名查询（IPv4 覆盖 24 个区域如 `Spamhaus ZEN`、`SpamCop`、`Barracuda`、`SORBS`、`UCEPROTECT L1` 等；IPv6 按半字节逆序 nibble 格式覆盖 9 个支持 IPv6 的区域）。
   - **RFC 5782 策略拒绝过滤**：当主机使用 `8.8.8.8` / `1.1.1.1` 等大型公共递归解析器查询 Spamhaus 等区域时，对方常返回 `127.255.255.254` 等策略拒绝码而非真实黑名单命中；插件会将 `127.255.255.0/24` 段及非 `127.0.0.0/8` 劫持响应严格归类为 **`refused`**，仅将合法的 `127.x.y.z` 列表码计为黑名单命中（UDP 截断时自动回退至 TCP DNS 重查）。

4. **TCP 25 端口连通性与 10 大邮局入站 MX 问候探测**：
   - 针对 `Gmail`、`Outlook`、`Yahoo`、`iCloud`、`Proton Mail`、`Fastmail`、`Mail.ru`、`GMX`、`QQ Mail` 与 `163 Mail` 共 10 家全球、欧洲/俄语区及中文主流邮箱的入站 MX 服务器，分别在 IPv4 与 IPv6 上向 TCP **25 端口**发起连接（单目标超时 5 秒）。
   - **严格非侵入式握手**：连接建立后仅读取服务端首行三位数字 SMTP Banner 状态码（`2xx` 如 `220` 记为可投递，`4xx`/`5xx` 记为连接期被拒，全部超时/拒绝则判定机房封禁了出站 25 端口），随后**立即发送 `QUIT\r\n` 断开连接**，绝不发送 `HELO`/`EHLO`、`MAIL FROM` 或任何邮件正文。

### 隐私保护与命令行开关
- 未指定 `--show-ip` 时，报告（含 `text`、`markdown`、`json`）自动对公网地址打码，并隐藏（在 JSON 中置为 `null`）可能直接包含 IP 数字的反向解析 PTR 主机名（`hostname`）。
- 可通过 `--no-dnsbl` 跳过 DNSBL 黑名单反查，或通过 `--no-mail` 跳过出站 TCP 25 端口邮局连接探测：
```sh
sudo ./lowendaff-bench --only ip.quality --no-mail
```

---

## 2. 流媒体与区域服务解锁检测：`ip.media`

| 属性 | 说明 |
|---|---|
| 插件 ID | `ip.media`（所属分组：`ip`） |
| 适用平台 | 全平台（需具备 IPv4 或 IPv6 公网连接） |
| 依赖工具 | 无（纯内置无代理双栈 HTTPS 探针） |
| 超时上限 | `5 分钟` |

### 测试逻辑
1. **七大分组（五大区域 + AI 平台 + 网页风控）、77 个服务双栈直连检测**：
   - 平台名录划分为七组：`global`（12）、`asia`（25，含爱奇艺国际版 `iq.com`）、`europe`（14）、`americas`（10）、`oceania`（8）、`ai`（5：`ChatGPT`、`Claude`、`Google Gemini`、`Grok`、`Meta AI`）与 `web`（3：`Google Search`、`Reddit`、`Wikipedia`），共 77 项；各组名录与平台 ID 定义见 [`plugins/ip/src/media/platforms/mod.rs`](../plugins/ip/src/media/platforms/mod.rs)。
   - 每个分组内部以最多 **10 个平台并发** 推进，每完成一组立即向编排器发布阶段性结果；每个平台均分别绑定 IPv4 客户端与 IPv6 客户端独立探测（默认携带 `Accept-Encoding: gzip` 并在内存上限内透明解压），针对 SPA 平台优先调用官方匿名状态接口、只读权限查询、Cloudflare `cdn-cgi/trace` 或免登直播/VOD 授权接口，互不串栈。
2. **精细化解锁状态、客户端范围与“原生直连 vs DNS 解锁”取证**：
   - `yes (XX, native)` / `yes (XX, DNS)`：完整解锁，附带两位地区代码（如 `JP`、`US`）及解锁方式——通过对比本机 `/etc/hosts`、不存在子域名通配解析（`SmartDNS` / `dnsmasq` 规则）、公共基线递归 DNS 的 `CNAME` 别名链剥离特征及跨平台 SNI 代理网段汇聚特征，自动识别该平台是由本机出口 IP **原生直连解锁（`native`）** 还是经由商家内建 **DNS 劫持代理（`DNS`）** 解锁。
   - `yes (XX, IDC, native)`：如 TikTok 首页返回数据中心等待壳而经由 `/explore` 回退取得 SSR 区域时的机房标记解锁状态。
   - `web only (XX, native)` / `app only (XX, native)`：如 ChatGPT 仅网页端可用（移动端 API 被拦截）或仅移动客户端 API 可用。
   - `originals only (XX, native)` / `originals only (XX, DNS)`：如 Netflix 仅可观看自制剧集（非自制剧测试片源受限）。
   - `no` / `no (CN)` / `no (coming soon)` / `no (proxy detected)`：平台明确不可用（含 Akamai EdgeScape 标准 `403 Access Denied` 地域封锁）、中国大陆限制、即将上线或被平台识别为代理/机房节点（如 Reddit 机房风控、OpenAI `Disallowed ISP`）。
   - `no (CAPTCHA)` / `read-only (edit blocked)`：如 Google Search 触发 `/sorry/` 异常流量人机验证（仅检测防滥用验证码状态，不输出区域码；若遇 `302` 跳转 `www.google.com.hk` 等官方区域搜索域名，探针仅受控跟进 1 跳核验落地页是否弹 `/sorry/` 验证码，未触发验证码即标为 `yes`，区域归属统一由 YouTube Premium 与 Google Gemini 体现），或 Wikipedia 正常只读访问但当前匿名 IP 段被 MediaWiki 禁止编辑（全程仅通过只读 `GET api.php` `intestactions=edit` 查询权限，绝不发起任何写入请求）。
   - `blocked (WAF)`：平台返回 Cloudflare Turnstile、DataDome、Akamai Bot Manager（`sec-cpt-if`）或 Meta JS 验证等人机验证质询，探针不尝试绕过亦不伪造爬虫身份。
   - `rate limited`：触发 `HTTP 429` 频率限制。
   - `no IPv4 address` / `no IPv6 address`：平台域名本身未配置该协议族的地址。
   - `timed out`：探针超时。
   - `error`：响应没有给出可判定的地区或许可信息（页面全球可达、接口已失效或仅返回业务错误码），表格下方 `Note` 给出具体原因；该状态不推断解锁结果。
3. **合规反爬边界（绝不绕过人机验证、绝不发起写操作）**：
   - 当目标平台返回 Cloudflare Turnstile、reCAPTCHA、hCaptcha、Google `/sorry/` 等人机验证或 WAF 质询页面时，探针**立即停止对该平台的后续请求并如实标记为 `blocked (WAF)` 或 `no (CAPTCHA)`**，绝不尝试计算工作量证明、伪造搜索引擎爬虫 User-Agent、模拟浏览器绕过或借用第三方缓存结果；对 Wikipedia 亦严格采用只读权限校验接口。

### `--media-groups` 命令行分组枚举与示例
- 可选值：`global`（全球跨国平台）、`asia`（亚洲）、`europe`（欧洲）、`americas`（美洲）、`oceania`（大洋洲）、`ai`（AI 平台）、`web`（搜索与社区风控）或 `all`（默认，检测全部 77 个服务）。
```sh
# 仅检测全球通用平台、AI 平台与网页风控
sudo ./lowendaff-bench --only ip.media --media-groups global,ai,web
```
