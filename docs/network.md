# 网络吞吐、中国三网、Cloudflare / Apple CDN 测速、NAT 类型探测、TCP 握手延迟、路由追踪与 BGP 拓扑
# （`network.iperf3`、`network.taier`、`network.cloudflare`、`network.nat`、`network.inetspeed`、`network.tcping`、`network.trace`、`network.bgp`）

[返回文档目录](README.md) | [简体中文首页](../README.zh-CN.md)

网络章节包含八项测试：**`network.iperf3`** 测量本机与全球公网节点之间的双向多线程 TCP 吞吐带宽、往返延迟及双向 TCP 重传计数；**`network.taier`** 基于中国信通院“全球网测（泰尔测速）”协议，使用纯 Rust 原生套接字测量中国大陆三网及教育网/广电节点的双向多线程上下行吞吐带宽；**`network.cloudflare`** 使用纯 Rust 原生客户端双栈测量 `speed.cloudflare.com` 稳态上下行吞吐、空载/负载延迟、Waveform Bufferbloat 与 CV 稳定性评级以及 RFC 5389 STUN UDP 丢包与 MOS 语音质量；**`network.nat`** 使用纯 Rust 原生 UDP 套接字执行完整 RFC 5780 双 IP 双端口 STUN NAT 映射与过滤行为探测；**`network.inetspeed`** 使用纯 Rust 原生实现双 DoH 边缘节点优选绑定与 Apple CDN（`mensura.cdn-apple.com`）单线程/多线程上下行吞吐测试；**`network.tcping`** 使用纯 Rust 原生无特权 `TcpSocket` 并发探测中国大陆 31 省三网、CN2/9929/CMIN2 精品网与全球 17 大枢纽的双栈 TCP 握手延迟、抖动、P95 与丢包率；**`network.trace`** 执行逐跳 ICMP 与大陆目标 TCP SYN 大包路由追踪，识别去程骨干网线路、运营商 AS、流媒体边缘缓存服务器与互联网交换中心（IX）；**`network.bgp`** 通过全球全表采集点与 PeeringDB 查询本机公网前缀的控制面 BGP `AS_PATH` 传播路径、邻居规模、Tier-1 触达、IXP 交换中心名录与 RPKI 路由签名状态，并直接绘制自治域拓扑图。

---

## 1. 公网带宽测速：`network.iperf3`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.iperf3`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 或 IPv6 公网连接） |
| 依赖工具 | 静态构建 `iperf3 3.22`（裁剪了 OpenSSL 认证模块与 SCTP，体积精简且无攻击面） |
| 超时上限 | `45 分钟` |
| 快捷参数 | `--countries <ISO 代码列表或 all>`、`--skip network.iperf3` |

### 测试逻辑
1. **动态节点列表与自动巡检机制**：
   - 每次运行时从数据仓库 [`Lowendaff/bench_data`](https://github.com/Lowendaff/bench_data) 主分支实时拉取经过校验的服务器列表（`servers/iperf3.json`，限制 `<= 64 KiB` 且最多 100 台节点，严格校验主机名、端口区间与控制字符）。
   - `Lowendaff/bench_data` 每日两次通过自动化流水线拉取 `iperf3serverlist.net` 实时状态，从人工审核过的候选池（`servers/iperf3-candidates.json`）中为每个地区挑选首个在线且支持反向下载（`-R`）的节点并自动提交更新，无需发版即可剔除宕机节点。
   - 默认测试列表标记为 `default = true` 的 5 个核心地区（洛杉矶、纽约、弗吉尼亚、东京、法兰克福）；可通过 `--countries JP,DE` 或 `--countries all` 按国家/地区筛选。
2. **双向双栈测量流程（对齐 YABS）**：
   - 先对所有选中节点跑完 **IPv4**，若本机支持 IPv6 再跑 **IPv6**。
   - 对每个节点先测 **上传（Upload）**：`iperf3 -4|-6 -c <host> -p <port> -P 8 -t 10 -J`（默认 8 条并发流、持续 10 秒），取服务端实际接收速率（`receiver`）作为上传带宽，提取上传期间本机内核 TCP 协议栈记录的最小 RTT（`min_rtt`）作为节点延迟及本机发送端 TCP 重传段数（`retransmits`）；停顿 1 秒后再加 `-R` 测 **下载（Download）**，取本机接收速率及远端发送端返回的下载方向 TCP 重传段数，在终端与 Markdown 表格中以 `重传 (上/下)` 直观呈现线路限速丢包与重传情况。
3. **随机起始端口与跨端口重试**：
   - 若节点开放了端口段（如 `5201-5210`），插件使用系统随机种子随机选择起始端口以分散并发客户端；遇到服务端正忙（Busy）或瞬时连接失败时，等待 2 秒后换用同节点的下一个端口重试（最多 **3 次**）。若上传全部失败，则直接跳过该节点的下载测试以节省时间。
4. **最小权限与流量提醒**：
   - 因对端均为第三方公共服务器，`iperf3` 强制降权至非特权用户 **`65534`（`nobody`）** 运行，且 `-v` 模式不回显含本机 IP 的 `iperf3` 原始输出。
   - **流量估算**：在 `1 Gbit/s` 带宽下，单个双栈节点双向约消耗 `5 GB` 流量，默认 5 节点约消耗 `25 GB`（`10 Gbit/s` 机器可达 `250 GB`）。按流量计费的机器建议用 `--countries` 缩减测速国家/地区，或用 `--skip network.iperf3` 跳过。

### 常用命令行示例
```sh
# 仅测试日本与德国的公共 iperf3 节点
sudo ./lowendaff-bench --only network.iperf3 --countries JP,DE

# 测试列表中的全部可用国家节点
sudo ./lowendaff-bench --only network.iperf3 --countries all
```

---

## 2. 中国三网测速（泰尔）：`network.taier`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.taier`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 公网连接） |
| 依赖工具 | **零外部二进制依赖**（100% 纯 Rust 原生异步直连 IPv4 `TcpSocket` 实现，绝不经过下载代理） |
| 超时上限 | `30 分钟` |
| 快捷参数 | `--taier <地区[:运营商+...]>`、`--taier-list [省份]`、`--taier-cities`、`--taier-operators` |

### 测试逻辑
1. **全国三网节点库与自动巡检同步（`Lowendaff/bench_data`）**：
   - 节点列表由 [`Lowendaff/bench_data`](https://github.com/Lowendaff/bench_data) 中的采集流水线将上游中国信通院“全球网测（`com.cnspeedtest.globalspeed`）”全国服务器表归一化转换为纯 ASCII JSON（`<= 64 KiB`），涵盖全国 30+ 省级行政区、300+ 地级市/自治州及中国电信（`telecom`/`ct`）、中国联通（`unicom`/`cu`）、中国移动（`mobile`/`cm`）、教育网（`cernet`/`edu`）、中国广电（`cbn`）等 600+ 个测速节点；`bench_data` 每 4 小时自动探活刷新，`lowendaff_bench` 通过跨仓同步流水线（`bench-data.yml`）及时校验并将最新快照编译嵌入发布产物——运行时优先实时拉取在线最新列表，当境内环境无法直连 GitHub 时自动无缝回退至内置快照。
   - **TUI 分级下钻多选与 CLI 统一选择器**：
     - 默认测试 **北京、上海、广州 × 电信、联通、移动** 共 9 个核心槽位；
     - **交互式 TUI 分级节点选择器**：在 `network.taier` 设置中打开 `Select nodes (tree)`，按 **省级行政区 → 地级市 → 运营商** 三级下钻多选（北京、上海、天津、重庆四个**直辖市自动扁平化为二级直达运营商**，同时精确区分吉林省/吉林市、海南省/青海海南州等同名地名），仅展示该城市实际存在节点的运营商，支持 `/` 实时搜索过滤、`Space` 任意层级批量勾选/反选、`d` 恢复默认与预估总耗时提示；
     - **命令行统一选择器（`--taier` 与 `--taier-list`）**：支持无需 `root` 执行 `./lowendaff-bench --taier-list`（或 `--taier-list guangdong`）查询所有可用区域与候选节点数，并通过 `--taier beijing:cu,guangdong/shenzhen:ct+cm,jiangsu:ct` 在单条命令中自由组合不同城市的任意运营商。
2. **原生 `dovalid` 队列鉴权、繁忙自动回退与租约释放**：
   - 内置纯 Rust RFC 1321 MD5 摘要、HTTP `chunked` 分块响应解帧与 Luhn 校验算法生成 15 位合规合成 Android IMEI，向节点发起 `GET /speed/dovalid` 鉴权握手：
     - 返回 `1-<uuid>`：获得测速排队租约，进入测速；
     - 返回 `-1`（服务端队列繁忙）：自动在同一 `(城市, 运营商)` 槽位的候选节点池中无缝回退切换至下一台节点；
     - 返回 `0`（老版本节点签名策略差异）：自动回退空 `token` 重试一次；
     - 无论测速成功、报错还是 `Ctrl-C` 中断，结束前均保证发送 `POST /speed/dovalid?key=<uuid>` 立即归还服务端并发槽位。
3. **多线程 HTTP/1.1 纯上下行吞吐测量（完全绕过代理，不做重复 RTT 探测）**：
   - 所有测速套接字均直接绑定 `0.0.0.0:0`（`SO_RCVBUF`/`SO_SNDBUF = 512 KiB`、`TCP_NODELAY`），不受任何环境变量或 `--socks5-proxy` / `--github-proxy` 影响。
   - 默认开启 **8 条并发流、每方向持续 4 秒**：先并发请求 `/speed/File(1G).dl` 测量持续下载吞吐带宽，再并发通过 `multipart/form-data` 流式写入 `/speed/doAnalsLoad.do` 测量持续上传吞吐带宽，专注于高并发带宽吞吐测试，不再额外执行 RTT 延迟探测。

### 常用命令行示例
```sh
# 无需 root：查看全国省级/直辖市测速区域总表，或下钻查看广东省各城市可用运营商节点数
./lowendaff-bench --taier-list
./lowendaff-bench --taier-list guangdong

# 按默认配置测试北上广 × 电信/联通/移动
sudo ./lowendaff-bench --only network.taier

# 使用 --taier 自由组合：北京联通 + 深圳电信/移动 + 江苏全省电信 + 北京教育网
sudo ./lowendaff-bench --only network.taier --taier beijing:cu+edu,guangdong/shenzhen:ct+cm,jiangsu:ct

# 兼容按城市/省份与全局运营商笛卡尔积筛选
sudo ./lowendaff-bench --only network.taier --taier-cities Jiangsu,guangdong-shenzhen --taier-operators telecom,unicom,mobile,cernet
```

---

## 3. Cloudflare 双栈测速与连接质量：`network.cloudflare`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.cloudflare`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 或 IPv6 公网连接） |
| 依赖工具 | **零外部二进制依赖**（100% 纯 Rust 原生 HTTPS + RFC 5389 STUN UDP 实现，直连绕过一切代理） |
| 超时上限 | `10 分钟` |
| 快捷参数 | `--no-cloudflare-udp`（跳过 STUN UDP 丢包探测） |

### 测试逻辑
1. **双栈独立测速与边缘机房识别**：
   - 自动针对本机可达的每一个协议栈（IPv4 与 IPv6）分别绑定本地地址直连 `speed.cloudflare.com`，依次读取 `/meta`、回退 `/cdn-cgi/trace` 与 `cf-meta-*` / `cf-ray` 响应头，并结合 `/locations` 映射出具体接入的三字码边缘数据中心（如 `LAX - Los Angeles, United States`、`NRT - Tokyo, Japan`），直观对比 IPv4 与 IPv6 是否绕路至不同机房。
2. **稳态慢启动剔除与 429 自适应退避**：
   - 先采样 2 秒空载 HTTP RTT（计算 `min`、`median`、`p25/p75/p95/p99` 与样本标准差抖动）；
   - 随后默认以 **6 个并发工作协程、每方向持续 10 秒** 分别执行下载（`GET /__down`；遇到 HTTP 429 自动将单次请求字节数折半退避）与流式分块上传（`POST /__up`，64 KiB 零字节流，请求异常自动回滚已计数字节），每 200 ms 采样一次瞬时吞吐并自动剔除前 `max(20% 时长, 1 秒)` 的 TCP 慢启动爬坡期，避免起速阶段拉低真实稳态带宽；同时在后台并发探测负载下延迟（`during=download` / `during=upload`）。
3. **RFC 5389 STUN UDP 丢包乱序探测与连接质量评级**：
   - 向 `stun.cloudflare.com:3478` 发送默认 50 个原生 STUN Binding Request 报文（支持延迟到达包按事务 ID 归位、去重与乱序统计，连续 10 包无响应自动判定 UDP 被防火墙拦截并以非致命提示记录），按简化 ITU-T G.107 E-model 计算语音 MOS 分（`1.0..=5.0`）；
   - 基于空载与双向负载中位数延迟增量计算 Waveform 标准 **Bufferbloat 缓冲膨胀等级（`A+` 至 `F`）**，并基于稳态吞吐变异系数（CV%）给出 **吞吐稳定性等级（`A` 至 `F`）**。
   - 默认对 Cloudflare 返回的客户端公网 IP 自动脱敏（传入 `--show-ip` 时显示完整地址）。

---

## 3.5 RFC 5780 STUN NAT 行为探测：`network.nat`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.nat`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 公网连接，无需 `CAP_NET_RAW` 原始套接字权限） |
| 依赖工具 | **零外部二进制依赖**（100% 纯 Rust 原生无连接 `UdpSocket` RFC 5389 / RFC 5780 实现） |
| 超时上限 | `30 秒` |
| 快捷参数 | `--only network.nat`、`--skip network.nat` |

### 测试逻辑
1. **严格双 IP 双端口 RFC 5780 服务器校验与多节点自动回退**：
   - 只有同时具备两个不同公网 IPv4 地址和两个不同 UDP 端口的 STUN 服务器才能完成真正的 RFC 5780 映射与过滤判定。插件内置经过实测核验的双 IP RFC 5780 STUN 候选池（`stun.1und1.de:3478`、`stunserver2025.stunprotocol.org:3478`、`stun.hoiio.com:3478`、`stun.mixvoip.com:3478`）；
   - 在 Test I 响应中强制校验 `OTHER-ADDRESS`（`0x802c`，兼容旧版 `CHANGED-ADDRESS` `0x0005`）满足 `other_ip != primary_ip`、`other_port != primary_port` 且均为合法公网单播 IPv4（自动剔除仅单 IP 的 Anycast STUN 或返回 `10.0.0.0/8` 私网地址的异常节点，无缝切换至下一台候选服务器）。
2. **双独立套接字隔离防 conntrack 污染与自发包 NAT 回流（Hairpin）验证**：
   - **映射行为套接字（`sock_map`）**：绑定单一无连接本地 UDP 端口依次向 `(IP1, P1)`、`(IP2, P1)` 与 `(IP2, P2)` 发送 STUN Binding Request，精确区分直连公网（`Direct`）、端点无关映射（`Endpoint-Independent`）、目标地址相关映射（`Address-Dependent`）与目标地址端口相关映射（`Address-and-Port-Dependent`）以及源端口保持（`Preserved` vs `Changed`）；
   - **过滤行为套接字（`sock_filter`）**：启用**全新独立本地 UDP 端口**向 `(IP1, P1)` 发送携带 `CHANGE-REQUEST`（`change_ip + change_port` 与 `change_port`）的探测包，避免前序 Mapping Test II/III 主动发往 `IP2` 的出站报文提前在内核或路由器状态防火墙中打开 conntrack 针孔而导致假阳性“全锥形”误判；
   - **NAT 回流（Hairpin）自探测**：在存在 NAT 地址转换的机器（如 AWS EC2 1:1 NAT、家宽 VPS、NAT 小鸡）上，使用第三个临时本地 UDP 套接字直接向本机外部映射端点 `mapped_addr` 发送携带随机 12 字节事务 ID 的 STUN 报文，由 `sock_map` 监听是否回环到达，从而确定性判定路由器是否支持 NAT Loopback；
   - **隐私脱敏**：未传入 `--show-ip` 时，本地端点与公网映射端点的 IPv4 地址均默认打码（如 `10.0.*.*:42000`、`203.0.*.*:42000`），同时保留端口号以便核对端口保持特性。

---

## 4. Apple CDN 优选测速（iNetSpeed）：`network.inetspeed`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.inetspeed`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 或 IPv6 公网连接） |
| 依赖工具 | **零外部二进制依赖**（100% 纯 Rust 原生实现 `mensura.cdn-apple.com` / `networkQuality` 协议，直连绕过一切代理） |
| 超时上限 | `15 分钟` |
| 快捷参数 | `--inetspeed-threads <1..=64>`、`--inetspeed-endpoint <固定节点 IP>` |

### 测试逻辑
1. **双 DoH 并发发现与保留 TLS SNI 的最低延迟 IP 固定**：
   - 同时向 Cloudflare DoH（`cloudflare-dns.com/dns-query`）与阿里 DoH（`dns.alidns.com/resolve`）并发查询本机可达协议栈下的 `mensura.cdn-apple.com` 候选边缘 IP（双 DoH 不可达时自动回退系统 DNS）；
   - 逐一对候选边缘 IP 建立保留 `mensura.cdn-apple.com` TLS SNI 的直连探测（`GET /api/v1/gm/small`），按实测 HTTP RTT 升序排列并自动锁定延迟最低的健康边缘节点用于后续全部测试（亦可通过 `--inetspeed-endpoint` 手动指定节点 IP）。
2. **空载延迟与单线程 / 多线程四轮吞吐对比**：
   - 先采集默认 20 次空载延迟样本（统计 `min`、`avg`、`median`、`max` 与 `jitter`）；
   - 随后依次运行 **下载单线程（1T）**、**下载多线程（默认 4T）**、**上传单线程（1T）** 与 **上传多线程（默认 4T）** 共四轮测试（上传使用流式 `PUT /api/v1/gm/slurp` 并携带 `Upload-Draft-Interop-Version: 6` 与 `Upload-Complete: ?1` 协议头，非 2xx/3xx 响应自动回滚字节计数），每轮均在后台同步采集负载延迟与抖动，清晰展现单流限速与多流聚合能力。

---

## 5. 双栈 TCP 握手延迟与丢包探测：`network.tcping`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.tcping`（所属分组：`network`） |
| 适用平台 | 全平台（需具备 IPv4 或 IPv6 公网连接，无需 `CAP_NET_RAW` 原始套接字权限） |
| 依赖工具 | **零外部二进制依赖**（100% 纯 Rust 原生无特权 `TcpSocket::connect` 实现，直连绕过一切代理） |
| 超时上限 | `10 分钟` |
| 快捷参数 | `--tcping-groups <china\|china-premium\|global\|all>`、`--tcping-all`、`--tcping-count <5..=50>` |

### 测试逻辑
1. **三层合规双栈目标库与每 4 小时自动巡检（`Lowendaff/bench_data`）**：
   - 运行时拉取 [`Lowendaff/bench_data`](https://github.com/Lowendaff/bench_data) 的 `servers/tcping.json`（`<= 128 KiB`），按三大分组组织：
     - **`china`（中国大陆 31 省三网）**：覆盖全部 31 个省级行政区的电信（`AS4134`）、联通（`AS4837`）、移动（`AS9808`）双栈节点（默认精选北上广蓉汉核心省会，传入 `--tcping-all` 展开全部 31 省 93 个槽位）；
     - **`china-premium`（中国大陆精品国际骨干网）**：覆盖北京、上海、广州的电信 CN2（`AS4809`）、联通 CUII（`AS9929`）与移动 CMIN2（`AS58807`）回程对比节点；
     - **`global`（全球单地域核心枢纽）**：覆盖香港、台北、东京、大阪、首尔、新加坡、孟买、悉尼、洛杉矶、圣何塞、西雅图、纽约、弗吉尼亚、法兰克福、阿姆斯特丹、伦敦、圣保罗共 17 个非 Anycast 单地域锚点。
   - `bench_data` 每 4 小时并发执行 TCP 握手、ICMP 连通性与 RIPEstat `bgp-state` 国际入口骨干网 ASN 校验，以 EMA 可用率与连续 3 次失败降级迟滞机制为每个 `(目标, 协议栈)` 槽位发布最优 **`primary + backup` 双候选端点**（避免泛播 CDN 伪低延迟与单点宕机）。
2. **800 ms 首包主备容灾切换与零载荷高精度计时**：
   - 对每个目标独立打开绑定 `0.0.0.0:0` / `[::]:0` 的无特权 `TcpSocket`，精确记录内核完成 `SYN -> SYN-ACK`（或对端主机真实返回 `RST`）的微秒级往返时间并立即关闭连接，**不发送任何应用层字节**，亦无需 `CAP_NET_RAW`，在裁剪了原始套接字能力的 LXC / Docker 容器中同样可用；对非回环地址过滤 `< 100 us` 的本机防火墙伪造 `RST` 与 `ENETUNREACH` / `EHOSTUNREACH` 路由不可达错误。
   - 若首选端点（`primary`）首包在 **`800 ms`** 内超时或解析失败且存在备用端点（`backup`），立即无缝切换至 `backup` 执行探测并在报告中标注 `[备]` / `[backup]`，无需空耗完整超时周期。
3. **12 路有界并发与分布统计**：
   - 按可达协议栈（IPv4 -> IPv6）与分组并发探测（有界并发度 `12`，单节点默认连续探测 `10` 次、间隔 `150 ms`、单次超时 `1000 ms`），输出每个目标的 **`avg`（均值）、`min`（最小）、`median`（中位数）、`p95`、`max`（最大）、`jitter`（相邻样本平均绝对偏差抖动）与 `loss_pct`（丢包率）**。

```sh
# 默认精选三网省会 + CN2/9929/CMIN2 精品网 + 全球核心枢纽双栈延迟探测
sudo ./lowendaff-bench --only network.tcping

# 展开测试中国大陆全部 31 省三网与精品网，每节点采样 20 次
sudo ./lowendaff-bench --only network.tcping --tcping-groups china,china-premium --tcping-all --tcping-count 20
```

---

## 6. 去程路由追踪：`network.trace`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.trace`（所属分组：`network`） |
| 适用平台 | 全平台（需具备公网连接且系统允许授予 `CAP_NET_RAW` 文件能力） |
| 依赖工具 | 静态构建 `NextTrace 1.7.6`（Tiny 构建，内置根证书） |
| 超时上限 | `60 分钟` |
| 快捷参数 | `--trace-groups <services\|china\|international\|all>`、`--no-trace-tcp`、`--trace-packet-size <64..=1500>` |

### 测试逻辑
1. **最小权限原始套接字（`cap_net_raw+ep` + `nobody`）**：
   - 发送与接收原始 ICMP 与 TCP 探针报文均只需 `CAP_NET_RAW`。主程序**绝不以 `root` 身份运行第三方追踪工具**，而是为临时目录中的 `nexttrace` 二进制单独写入文件能力 `cap_net_raw+ep`，然后切换为非特权用户 `65534`（`nobody`）并以 `/` 为工作目录执行。
   - 若宿主机开启了 `no_new_privs`、容器裁剪了 `CAP_NET_RAW` 能力边界集，或运行目录位于 `nosuid` 挂载分区上，插件会在启动前精准检测并以清晰原因安全跳过（提示可通过 `--work-dir` 换至非 `nosuid` 分区）。
2. **三类追踪目标**：
   - **流媒体边缘缓存节点**：分别在 IPv4 与 IPv6 下直连请求 Google `redirector.googlevideo.com/report_mapping?di=no`（还原出 `r1---sn-<code>.googlevideo.com` 边缘域名）和 Netflix `fast.com` API，自动定位离当前主机最近的 YouTube 与 Netflix 缓存服务器（且不保存或展示接口响应中回显的本机 IP）。
   - **中国大陆三网与精品网目标**：从 `Lowendaff/bench_data`（`servers/traceroute.json`）拉取北京、上海、广州等地的电信（163 / CN2 GT / CN2 GIA `AS4809`）、联通（169 / CUII `AS9929`）、移动（CMNET / CMIN2 `AS58807`）共 18 个标准测试目标，每个目标除常规 ICMP 追踪外，还按 `tcp` 字段配置的目标端口（`443` / `22` / `8080`）自动追加一轮 **IPv4 TCP SYN 大包去程追踪**，直观检测回国线路是否存在“小包走精品网、大包绕普通网”的大小包分流现象。
   - **国际骨干与云服务目标**：涵盖 Telegram 数据中心、AWS、GCP 以及十大国际 Tier-1 骨干网运营商，共计 71 个预设目标（默认运行精简代表集或按配置展开）。
3. **ICMP + 大陆目标 TCP 大包双轮探测、独立 ASN 列与 Netflix IX 标注**：
   - **常规 ICMP 追踪**：`nexttrace --traceroute -j -M -C -g en -q 3 -m 30 --timeout 1000 -4|-6 <target>`（每跳 3 探针、最多 30 跳、单探针超时 1 秒、始终禁用 `-M` 轨迹地图上传，单目标限时 60 秒）；
   - **中国大陆目标 TCP 大包追踪**：默认紧随 ICMP 之后执行 `nexttrace --traceroute -j -M -C -g en -q 3 -m 30 --timeout 1000 -T -p <port> --psize 1024 -4 <target>`（整包默认 `1024` 字节，含 IP + TCP 头部，可通过 `--trace-packet-size <64..=1500>` 调整或 `--no-trace-tcp` 关闭）；若沿途路由器因路径 MTU 受限返回 `!F` / `!F-<mtu>` 分片受阻标记，报告会自动指明受阻跳点号与路由器上报的最大 MTU 字节数；
   - **明确 6 列输出（`ASN` 与 `Network` 分离）**：路由表固定展示 `Hop | Address | ASN | Network | Place | Latency` 六列，将自治域号（如 `AS3462`、`AS2914`）单独拆分至 `ASN` 列，运营商/机构名称保留在 `Network` 列；超时无响应跳点直接输出字面量 `*`（在 Markdown 模式下采用上下文感知转义，不会误转义为 `\*`），并在 `-f markdown` 模式下按 `### Public services` / `### Mainland China` / `### International` 与 `#### <Target> (IPv4|IPv6)` 分级组织，大陆目标在同一子标题下依次展示 ICMP 表与 TCP 大包表；
   - 结合 `Lowendaff/bench_data` 自动同步 PeeringDB 生成的 `servers/netflix-ix.json`（`net_id=457`），当路由经过 Netflix 在全球各大互联网交换中心（如 Equinix、DE-CIX、HKIX、BBIX 等）的对等互联端口 IP 时，自动在跳点 `Network` 列标注所属 IX 名称（如 `[HKIX]`）。
   - **本机跳点脱敏**：未传入 `--show-ip` 时，ICMP 与 TCP 大包路由路径中凡是匹配本机公网 IPv4 / IPv6 的跳点均自动打码（中间运营商路由器 IP 原样保留）。
4. **`NEXTTRACE_API_V4_TOKEN` 环境变量直通与子进程环境隔离**：
   - 主程序在启动所有外部工具前会统一剥离宿主 Shell 中的代理环境变量（`HTTP_PROXY`、`HTTPS_PROXY`、`ALL_PROXY`、`NO_PROXY` 及其小写形式）以及全部 `NEXTTRACE_*`、`IPDBONE_*`、`GLOBALPING_TOKEN` 环境变量，防止外部环境变量篡改探测协议或将凭据泄露给其他跑分子工具。
   - 若在启动主程序时传入了非空的 `NEXTTRACE_API_V4_TOKEN` 环境变量（注意普通 `sudo` 默认会清理环境变量，请使用 `sudo NEXTTRACE_API_V4_TOKEN=<token> ./lowendaff-bench ...` 内联传入），主程序仅在 `network.trace` 启用跳点归属地查询（`geo = true`）时将该令牌单独注入 `nexttrace` 子进程，使跳点 GeoIP 查询自动从默认的 API v3（WebSocket + PoW）切换至 `NextTrace API v4` HTTPS 接口（`https://api.nxtrace.org/v4/ipGeo`）；令牌本身绝不会出现在 `-v` 进度日志、调试输出或任何格式的测试报告中。

### 命令行参数与示例
- `--trace-groups <services|china|international|all>`：按分组筛选追踪目标
- `--no-trace-tcp`：跳过中国大陆目标的 TCP 大包追踪（仅跑常规 ICMP）
- `--trace-packet-size <64..=1500>`：自定义 TCP 大包整包字节数（默认 `1024`）
- `NEXTTRACE_API_V4_TOKEN=<token>`（环境变量，可选）：为 `nexttrace` 启用 NextTrace API v4 跳点 GeoIP 查询

```sh
# 追踪流媒体边缘缓存节点与中国大陆三网目标（自动附带 1024 字节 IPv4 TCP 大包追踪）
sudo ./lowendaff-bench --only network.trace --trace-groups services,china

# 传入 NEXTTRACE_API_V4_TOKEN 使用 NextTrace API v4 查询跳点 ASN 与归属地（令牌不写入报告与日志）
sudo NEXTTRACE_API_V4_TOKEN=your_token_here ./lowendaff-bench --only network.trace

# 仅执行常规 ICMP 追踪，跳过 TCP 大包测试
sudo ./lowendaff-bench --only network.trace --no-trace-tcp
```

---

## 7. BGP 自治域路径拓扑：`network.bgp`

| 属性 | 说明 |
|---|---|
| 插件 ID | `network.bgp`（所属分组：`network`） |
| 适用平台 | 全平台（需具备公网 IPv4 或 IPv6 地址） |
| 数据来源 | RIPE NCC 公开免认证接口 RIPEstat Data API（`bgp-state`、`rpki-validation`、`as-overview`、`asn-neighbours`）与 PeeringDB 公开接口（`/api/net?asn=<n>&depth=2`） |
| 超时上限 | `2 分钟` |
| 快捷参数 | `--no-bgp-upload`（跳过 `text` 模式图床上传） |

### 测试与绘图逻辑
1. **全球全表采集点路由聚合（`bgp-state`）**：
   - 针对本机公网 IPv4 与 IPv6 地址直连请求 RIPEstat `bgp-state`，汇总全球数十个 RIPE RIS（`rrc00..rrc26`）全表采集点对端观测到的真实路由表。
   - 若同一地址同时被大段超网与更具体子网覆盖，自动选取**掩码最长（最具体）**的宣告前缀统计其 Origin ASN（支持识别多源宣告 MOAS）、直连上游占比（紧邻 Origin 前一跳的自治域）与全部去重 `AS_PATH`。
2. **RPKI 路由起源签名校验、BGP 互联规模量化与 PeeringDB IXP 交换中心名录**：
   - 调用 `rpki-validation` 验证 `(Origin ASN, 宣告前缀)` 是否具备合法的 ROA 签名（区分 `valid`、`invalid`、`not found`）；
   - 内置 23 个全球 Tier-1 骨干网（如 `3356` Lumen、`1299` Arelion、`174` Cogent、`2914` NTT 等）与常见国内外运营商简称表，自动区分本机前缀对全球 Tier-1 骨干网的 **直连（Direct，1 跳）** 与 **隔跳中转（Transit，>=2 跳）** 触达家数与名单，并对图中其余未知 ASN 并发查询 `as-overview` 提取机构简称；
   - 按去重后的 Origin ASN 并发查询 RIPEstat `asn-neighbours`（统计全球活跃 BGP **上游 / 对等 Peer / 下游客户** 邻居总数）与 PeeringDB 公开网络档案，自动合并同一互联网交换中心（如 `HKIX`、`TPIX`、`STUIX`、`JPIX`、`AMS-IX`、`DE-CIX`）的多条物理 LAG 端口，输出总接入带宽与双栈（IPv4 / IPv6）开通情况；未在 PeeringDB 注册的小众 ASN（`HTTP 404`）会优雅标记为 `未在 PeeringDB 注册`，绝不报错中断。
3. **Sugiyama 真实跳数分层、虚拟航道防遮挡与重心居中布局**：
   - **采集侧首跳 Tier-1 截断与非 Tier-1 直连上游补全**：对齐 `peer.as`，优先筛选经过 Tier-1 骨干网的路径并从采集点侧到达的**首个** Tier-1 骨干网起保留完整骨干互联链路；若摘要表中的重要直连上游（占比 `>= 5%` 或精简前缀下的多票上游）无任何 Tier-1 路径覆盖，自动补充其最高票代表路径以免漏画关键上游；
   - **真实 BGP 跳数分列与 Prepend 跨列封顶**：横向列号（`origin, 1, 2, ...`）对应真实 BGP `AS_PATH` 跳数，连续重复的同一 ASN（AS-PATH Prepend）按跳数跨列拉开并以虚线加独立底色胶囊徽章 `×N` 标注（对极端高频如 `> 4` 次 Prepend 做单跳最多跨 `4` 列的宽度封顶，同时保留精确的 `×N` 倍数）；
   - **权重主干居中 DFS + 虚拟路点绕障 + 保序回归纵向居中**：按分支累计 Peer 观测权重将主干排在纵向中心，为跨多列连线插入虚拟路点（Dummy Waypoints）开辟无遮挡水平通道，并通过带间距约束的保序回归（Pool Adjacent Violators）求得连续对称纵坐标，使单节点分叉严格垂直居中、主路径自然平直且不穿过任何中间节点框。
4. **三种报告格式的拓扑图输出**：
   - **`text` 终端模式**：输出 IPv4 / IPv6 双栈路由摘要表与主要观测 `AS_PATH` 列表，并将生成的匿名 SVG 矢量拓扑图以 `unlisted`（不公开收录）方式上传至 `imageupload.app`，直接在终端展示不折行的可点击图床链接（如 `https://imageupload.app/i/<key>`）；若图床上传超时或限流，仅追加一行 `Note` 说明而不会影响测试成功状态，也可通过 `--no-bgp-upload`（或交互式 TUI 中的 `Upload topology image` 开关）关闭上传；
   - **`markdown` 模式**：输出原生 ```` ```mermaid ````（`flowchart LR`）代码块（不触发外部图床上传），在 GitHub、GitLab、Obsidian 等平台可直接渲染为矢量图；
   - **`json` 模式**：在 `ipv4.svg` / `ipv6.svg` 字段中直接内嵌完整自包含的三次贝塞尔曲线 `<svg>` 矢量图源码（内联配色与样式，不触发外部图床上传，可直接保存为 `.svg` 查看）。
   - **默认隐私脱敏**：未传入 `--show-ip` 时，宣告前缀自动打码保留掩码长度（如 `203.0.*.*/24`、`2001:db8:*/48`）；上传与内嵌的 SVG 拓扑图内部仅包含自治域号（ASN）、运营商简称、节点权重与 Prepend 倍数，**绝不包含本机公网 IP 或前缀**。

```sh
# 单独查询本机 BGP 路由并生成可点击的 SVG 拓扑图链接
sudo ./lowendaff-bench --only network.bgp

# 仅在终端查看 BGP 摘要与 AS_PATH 表，不上传拓扑图到图床
sudo ./lowendaff-bench --only network.bgp --no-bgp-upload

# 导出包含独立 SVG 源码的 JSON 文件（不会向外部图床发起上传）
sudo ./lowendaff-bench --only network.bgp -f json -o bgp.json
```
