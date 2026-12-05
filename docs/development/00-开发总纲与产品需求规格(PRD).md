# ZeroBound（零界远程）开发总纲与产品需求规格说明书 (PRD)

> **文档状态**：Baseline v1.1（Phase 1 研发基线 — 含跨网 P2P 打洞直连）  
> **适用对象**：客户端架构师、音视频/网络核心开发工程师、驱动/原生桥接工程师、Flutter UI 工程师、QA 测试工程师  
> **项目代号**：`ZeroBound`（中文名：**零界远程**；代码仓库与包前缀统一：`zerobound` / `zb-*`）  
> **关联网络协议文档**：[02-超低延迟传输_P2P打洞直连与安全协议设计.md](./02-超低延迟传输_P2P打洞直连与安全协议设计.md)

---

## 1. 项目愿景、核心定位与 SLA 基线

### 1.1 项目愿景与产品定位
**ZeroBound（零界远程）** 是一款面向局域网（LAN）及跨互联网（WAN）场景的新一代超低延迟跨平台远程桌面与云游戏串流系统。产品在局域网追求极限零延迟，在非局域网场景**优先执行全栈 P2P 打洞直连（直连率 >= 88%）**，结合对标 **UU远程** 的极致交互与游戏外设体验、**Moonlight/Parsec 级别的端到端管线延迟**以及 **Rust + 原生零拷贝的极致低资源常驻**。

核心设计哲学（Three Zero Principles）：
1. **Zero-Copy（零拷贝管线）**：采集纹理不经 CPU 回读，直接通过 GPU 共享句柄（`D3D11 SharedHandle` / `IOSurface`）送入硬件编码器；控制端解码帧直接通过硬件交换链（`IDXGISwapChain1` / `CAMetalLayer` / `SurfaceView ANativeWindow`）直交系统合成器（DWM / Quartz / HWC）上屏。
2. **Zero-Overhead（极致低开销常驻）**：桌面端采用“纯原生守护进程 + 按需 UI”双进程分离架构。被控端后台待机仅常驻 Rust/C++ 原生进程（`zb-service` / `zb-agent`），含 `services/zb-signal` 45 秒心跳保活在内待机总内存仍严格锁定 **<= 15 MB**、CPU **< 0.1%**；**不常驻 Flutter/WebView/Electron 运行时**；打开控制台或发起主控会话时才拉起 `zb-ui`，关闭即彻底释放渲染内存。
3. **Zero-Friction（无感直连体验）**：局域网基于 mDNS + UDP 47988 毫秒级发现；跨网支持 **9 位设备码 + 6 位验证码（免登录即连）** 与 **同账号设备列表一键远控**，自动按 6 级建连瀑布流（IPv6 -> 端口映射 -> STUN 锥形打洞 -> 对称 NAT 探测 -> 密文微中继兜底并后台自动升级 P2P）毫秒级打通链路；开箱支持多屏、无物理显示器（Headless IDD 虚拟屏）、锁屏/UAC 穿透、Windows 虚拟手柄与移动端可编程游戏 HUD。

### 1.2 三端角色矩阵（Phase 1 与扩展规划）

| 平台 | 最低系统要求 | 架构支持 | Phase 1 角色 | 核心技术底座 | Phase 2 扩展预留 |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Windows** | Windows 10 2004 (Build 19041)+ / Windows 11 | `x86_64` | **Host（被控）+ Client（主控）** | DXGI DD / WGC + D3D11 + NVENC/AMF/VPL + IDD + DirectComposition + WASAPI + ViGEmBus + Session 0 Service | `arm64` 原生编译支持 |
| **macOS** | macOS 13.0 Ventura+ | Universal (`arm64` + `x86_64`) | **Host（被控）+ Client（主控）** | `ScreenCaptureKit` + `IOSurface` + `VideoToolbox` + `CAMetalLayer` (ProMotion 120Hz) + `CGVirtualDisplay` + `CGEvent` + `LaunchAgent` | 虚拟音频驱动（HAL AudioServerPlugIn）精细化多声道隔离 |
| **Android** | Android 10 (API 29)+；推荐 Android 11 (API 30)+ 开启低延迟解码 | `arm64-v8a` | **Client（主控）** | NDK `AMediaCodec` (`FEATURE_LowLatency`) + `SurfaceView` (`ANativeWindow`) + `Oboe` (`AAudio`) + 原生输入/手柄采集 | 基于 `MediaProjection` + `AccessibilityService` 扩展 Android Host 被控能力 |

### 1.3 统一量化 SLA 性能指标（验收红线）

| 指标类别 | 测试场景 / 条件 | SLA 目标值 | 测量与验收口径 |
| :--- | :--- | :--- | :--- |
| **端到端管线延迟** | 有线千兆 LAN / Wi-Fi 6，1080p@60Hz / 144Hz（NVENC / Apple Silicon） | **<= 8.0 ms**（含采集、编码、传输、解码、渲染提交） | 高速相机拍摄主被控同屏秒表 / 硬件光电二极管同步仪，P95 延迟 <= 8ms |
| **硬件光标感知延迟** | 桌面键鼠模式（被控端光标形状同步，控制端本地叠加） | **0 ms 体感延迟**（受限于本地显示器刷新率） | 仅传输光标热点坐标与位图哈希（Shape Cache），本地硬件/Overlay 立即跟随 |
| **极限分辨率与帧率** | Windows Host (RTX 3060+) / macOS Host (M1 Pro+) | 最高 **4K@144Hz** / **1080p@240Hz** | 连续推流 30 分钟无掉帧率 > 0.5%，音画同步漂移 \|A-V\| <= 15 ms |
| **被控端待机资源** | Windows / macOS 开机后台待机（含 `zb-signal` 45s 跨网心跳保活，UI 关闭） | **RAM <= 15 MB**，**CPU < 0.1%** | Windows 任务管理器 Private Working Set；macOS Activity Monitor Real Memory |
| **被控端推流资源** | 1080p@60fps 硬件编码推流（HEVC / H.264） | **RAM <= 55 MB**，**CPU <= 2%**，**3D GPU <= 3%** | 3D GPU 不含独立 Video Encode 引擎占用，仅计入色彩空间转换/缩放 Shader |
| **控制端拉流资源** | 1080p@60fps 硬件解码渲染（UI 菜单隐藏状态） | 桌面端 **RAM <= 90 MB**；Android **RAM <= 110 MB**；**CPU <= 3%** | Android Profiler Native + Graphics 内存；桌面端含 Flutter UI 按需常驻 |
| **设备发现与首帧时间** | 同子网 LAN mDNS / UDP 47988 广播发现到首帧上屏 | 发现 **< 500 ms**；点击连接到首帧出图 **<= 350 ms** | 从 `ClientHello` 发出到首个 IDR 帧 `Present` 完成 |
| **非局域网 P2P 直连率** | 跨运营商/家庭宽带/5G 蜂窝网络（不含纯企业 UDP 全封禁内网） | 综合 **>= 88%**（IPv6 + Cone NAT **100%**，NAT3+NAT4 进阶 **>= 65%**） | 按 `services/zb-signal` 真实线上/仿真 NAT 矩阵统计 |
| **跨网打洞建连耗时** | 从发起 `SignalPunchReq` 到收到对端首包 P2P `0xF1` 确认 | **P50 <= 600 ms**，**P95 <= 1800 ms**（`2000 ms` 未成则无缝切 Relay） | 涵盖信令往返、并发 STUN 打洞与加密握手完成 |
| **跨网 P2P 端到端延迟** | 跨省/同城 5G 或光纤 P2P 直连（1080p60） | **<= 物理 OWD + 10.0 ms**（OWD 为网络单向光传输时延） | 减去 `0x05` 通道测得的单向网络延迟后的端侧管线增量 |
| **网络切换无缝迁移** | 移动端 Wi-Fi <-> 5G 切换或出口 IP 变更 | **0-RTT 连接迁移**，画面卡顿 **<= 150 ms** 内恢复 | 依靠固定 `SessionId` 路由与动态重绑端口（不中断加密会话） |

---

## 2. 总体架构与核心约束对齐

### 2.1 双进程分离、轻量协调服务与跨端协议栈概览

```mermaid
flowchart LR
    subgraph SignalSvc["services/zb-signal (2C4G 支撑 10万+ 待机)"]
        SIG_WS["WebSocket/QUIC 信令协调与 9位设备码映射"]
        SIG_STUN["双端口 RFC 5780 STUN NAT 拓扑探测"]
        SIG_RELAY["端到端密文微中继 (Tier 5 兜底)"]
    end

    subgraph HostNode["被控端 (Windows / macOS)"]
        H_SVC["zb-service / LaunchAgent (Session 0 / Daemon)"]
        H_AGENT["zb-agent (45s 心跳保活, 待机 <=15MB)"]
        H_UI["zb-ui (Flutter 按需拉起, 关闭即释放)"]
        H_CAP["零拷贝采集与编码 (DXGI/SCK -> NVENC/VideoToolbox)"]
        H_NET["zb-net (UDP 47990 复用 + 6级瀑布流建连)"]
        H_SVC --> H_AGENT
        H_AGENT --> H_CAP
        H_CAP --> H_NET
        H_AGENT -.->|"本地 IPC / UDS / NamedPipe"| H_UI
    end

    subgraph Network["传输层 (UDP 47990 多路复用: LAN直连 / IPv6 / NAT打洞 / 密文Relay)"]
        CH1["0x01 视频通道 (FEC + Frame Pacing)"]
        CH2["0x02 音频通道 (Opus 5ms)"]
        CH3["0x03 输入与光标通道 (高优直通)"]
        CH4["0x04 可靠控制与文件流 (ARQ)"]
        CH5["0x05 时钟同步与遥测心跳"]
    end

    subgraph ClientNode["控制端 (Windows / macOS / Android)"]
        C_NET["zb-net (UDP 47990 复用 + 0-RTT 迁移)"]
        C_DEC["原生硬解直连 (D3D11/VideoToolbox/AMediaCodec)"]
        C_SURF["零拷贝上屏 (SwapChain / CAMetalLayer / SurfaceView)"]
        C_HUD["zb-ui (Flutter Impeller 悬浮工具栏/拓扑徽章/游戏 HUD)"]
        C_NET --> C_DEC
        C_DEC --> C_SURF
        C_SURF -->|"透明层叠加"| C_HUD
    end

    H_NET -.->|"45s 保活 & 打洞同步信令"| SIG_WS & SIG_STUN
    C_NET -.->|"9位码/同账号请求 & STUN探测"| SIG_WS & SIG_STUN
    H_NET <-->|"Tier 0: mDNS / UDP 47988 | Tier 1~4: P2P 直连"| C_NET
    H_NET --> CH1 & CH2 & CH3 & CH4 & CH5
    CH1 & CH2 & CH3 & CH4 & CH5 --> C_NET
    H_NET -.->|"Tier 5 超时兜底 (后台每30s静默重打洞)"| SIG_RELAY
    SIG_RELAY -.-> C_NET
```

### 2.2 统一网络端口与通道多路复用规范
为消除 NAT 穿透、防火墙放行与多连接状态同步复杂度，ZeroBound 采用 **单端口 UDP 多路复用（Single-Socket Multiplexing）** 架构（详见 [02-超低延迟传输_P2P打洞直连与安全协议设计.md](./02-超低延迟传输_P2P打洞直连与安全协议设计.md)）：
- **服务发现与轻量协调**：
  - 局域网主路径：mDNS 服务类型 `_zerobound._udp.local.`（TXT 记录携带设备指纹前 8 字节、OS 类型、支持编解码器掩码 `H264|HEVC|AV1`、主推流端口）。
  - 局域网兜底路径：UDP 广播端口 **`47988`**（用于隔离 mDNS 组播的企业/校园网或路由器 AP 隔离边缘场景，支持指定目标 IP 定向探测）。
  - 跨互联网协调服务：**`services/zb-signal`**（纯 Rust `tokio` + WebSocket/QUIC 信令 + 双端口 RFC 5780 STUN 服务），单机 2C4G 配置即可承载 10 万+ 在线待机设备的 45 秒轻量心跳与并发打洞授时；待机端仅维持单条极简长连接（RAM 增量 `< 300 KB`）。
- **媒体与控制单端口复用**：默认起始端口 **`47990`**（若被占用自动顺延 `47991~47999` 并通过发现协议与信令广播实际端口；所有 P2P 打洞探测包 `0xF1` 复用同一 Socket 出口，确保 NAT 映射端口与媒体流完全一致）。每个 UDP 载荷首字节固定为通道标识 `ChannelId`：
  - `0x01`：**视频通道** — NALU/帧分片 + Reed-Solomon/XOR 自适应 FEC + 接收端丢帧快速 IDR 请求（NACK/PLI）。
  - `0x02`：**音频通道** — Opus 5ms/10ms 低延迟帧 + PLC 丢包隐藏，独立于视频拥塞队列。
  - `0x03`：**输入与光标通道** — 键鼠/触控/手柄高频报文（1000Hz 鼠标轮询合并上报）+ 光标形状与坐标增量包（双向优先队列）。
  - `0x04`：**可靠控制与文件流** — 基于可靠有序传输（ARQ + 滑动窗口）承载会话信令、分辨率协商、剪贴板、文件分块传输（`zb-transfer`）。
  - `0x05`：**时钟同步与遥测心跳** — 双向 NTP-like 时间戳交换（计算单向网络抖动与时钟偏移）、链路 RTT/丢包率/帧率遥测及链路拓扑状态上报。
  - `0xF1`：**P2P 打洞与路径保活探针** — `Tier 1~4` 并发打洞探测、0-RTT 路径迁移校验（含 `SessionId` 绑定防串流）。

---

## 3. 核心功能详细拆解（对标 UU远程 + 极致局域网体验）

### 3.1 局域网闪电直连与跨网优先 P2P 打洞（9位设备码 / 同账号 / PIN）

#### 3.1.1 用户场景与交互细节
1. **双场景全覆盖**：
   - **局域网闪电直连**：同一局域网下打开 `zb-ui` 毫秒级列出附近在线设备（`LAN 直连`，`<= 8ms`）。
   - **跨网远程办公 & 5G 手机远控家中 PC 游戏**：在咖啡厅/公司通过 Wi-Fi 或地铁 5G 移动网络控制家中台式机，系统自动优先走 IPv6 直连或 NAT P2P 打洞直连，无需公网固定 IP 或手动配置路由器端口转发，游戏画面高刷直通、办公文字无延迟感。
2. **四种极简连接与配对模式**：
   - **9 位设备码 + 6 位验证码（免登录跨网远控）**：每台被控设备通过 `services/zb-signal` 获取唯一 9 位数字设备码（如 `842 195 307`）与可刷新 6 位临时验证码；远程协助或临时借用电脑时无需登录账号，输入双码直接跨网 P2P 建连。
   - **同账号设备列表一键直连**：登录同一 ZeroBound 账号的设备自动同步设备列表与信任公钥，控制端一键发起连接（可选开启“无人值守免确认直连”或“被控端弹窗确认”）。
   - **局域网 6 位 PIN / 二维码扫码直连**：纯内网离线无互联网环境下，依然支持通过局域网 6 位一次性 PIN 或二维码直接配对连接。
   - **手动 IP/端口直连**：支持输入 `192.168.x.x[:47990]` 或 `[240e:...]:47990` 直连。
3. **UI 顶部实时链路拓扑徽章与后台静默升级交互**：
   - 串流界面顶部悬浮胶囊实时显示当前链路模式与 RTT 徽章（支持点击展开详细 NAT 类型、丢包率与带宽遥测）：
     - 绿色 **`LAN 直连`**（`Tier 0`，`<= 8ms`）
     - 翠绿 **`IPv6 P2P`**（`Tier 1`，公网 IPv6 直通）
     - 蓝色 **`NAT 打洞 P2P`**（`Tier 2/3/4`，端口映射或 STUN 并发打洞直连）
     - 琥珀色 **`Relay 兜底`**（`Tier 5`，端到端密文微中继）
   - **中继时后台静默升级 P2P**：若建连初期 `2000 ms` 内未能打通 P2P 而暂落入 **`Relay 兜底`**，用户可**立即先操作桌面不卡在加载页**；同时 `zb-net` 在后台每 `30 秒` 或检测到手机 Wi-Fi/5G 网络切换时自动静默重跑 `Tier 1~4` 打洞探测，一旦打洞成功，采用 **0-RTT 平滑切换**将媒体流切回 P2P 通道，顶部徽章无感变为 **`NAT 打洞 P2P`**（或 **`IPv6 P2P`**）。

#### 3.1.2 技术关键点（6 级建连瀑布流 + `services/zb-signal`）
- **6 级建连瀑布流（直连绝对优先，逐级快速收敛）**：
  - **`Tier 0 LanDirect`**：mDNS `_zerobound._udp.local.` + UDP `47988` 探测，直接走同子网内网 IP 建连（`<= 8.0 ms`）。
  - **`Tier 1 WanIpv6Direct`**：双方同时上报全局公网 IPv6 地址，并发互发 `0xF1` 探针穿透各自路由器的 SPI 状态防火墙双向针孔（Pinholing）。
  - **`Tier 2 WanPortMapDirect`**：被控/控制端后台异步通过 `UPnP-IGD` / `NAT-PMP` / `PCP` 向家庭光猫或路由器申请 `UDP 47990` 外部端口映射直连。
  - **`Tier 3 WanStunConeP2p`**：通过 `services/zb-signal` 集成的双端口 RFC 5780 STUN 精确测定双方 NAT 拓扑（Full Cone / Restricted / Port Restricted），并由信令服务器下发**精确时间同步（误差 `< 10 ms`）的并发打洞指令**，双方在同毫秒窗口向对方映射地址互发 `0xF1` 探针。
  - **`Tier 4 WanSymmetricP2p`**：针对运营商级对称型 NAT（NAT3 + NAT4），先探测连续端口分配步长（Delta Prediction）进行窄窗口命中；若为随机端口分配，则自动执行**受控生日悖论算法（64 本地 Socket 并发对向 256 个随机端口探测）**，总探测流量严格压制在 **`< 25 KB`**、总耗时 **`<= 1.2 s`**。
  - **`Tier 5 WanRelayFallback`**：当 `Tier 0~4` 累计耗时达到 **`2000 ms`** 仍未打通时，瞬间切换至 `services/zb-signal` 协同的端到端密文微中继（服务端仅盲转密文 UDP 帧，零解密能力），并启动每 `30 s` 一次的后台静默 P2P 重试与升级器。
- **抗中间人密钥交换与 0-RTT 迁移**：采用 `X25519` 临时密钥协商 + `SPAKE2`（基于 6 位验证码/PIN 防止嗅探爆破）+ `Ed25519` 身份签名；数据面全链路使用 `ChaCha20-Poly1305` / `AES-256-GCM` 端到端加密（中继节点不可窥探任何明文画面与键鼠输入）。媒体包头携带加密校验的 `SessionId`，支持移动网络 Wi-Fi <-> 5G 切换时 **0-RTT 连接迁移**。

#### 3.1.3 异常边界处理
- **mDNS 被路由器屏蔽**：若 `0~400ms` 未收到 mDNS 响应，自动并发发送 UDP `47988` 子网广播（`255.255.255.255` 及各接口定向广播地址）。
- **多宿主网卡与虚拟网卡选路错误**：过滤 VMware/Docker/Hyper-V 虚拟网桥接口，在信令候选列表（ICE-like Candidates）中携带物理网卡内网 IP、公网 IPv6 与 STUN 公网反射 IPv4 并发竞速。
- **跨网暴力猜解 9 位码/6 位验证码**：`services/zb-signal` 针对同一源 IP/设备指纹实施令牌桶限流，连续验证失败 3 次触发指数退避锁定（10s -> 60s -> 300s），并通知被控端弹窗告警。
- **对称 NAT 打洞触发家用路由器连接数上限**：`Tier 4` 严格限制单次并发 Socket 数为 64、发包总字节 `< 25 KB`、探测周期 `<= 1.2s`，打洞结束后立即回收未命中的 63 个临时 Socket，绝不拖垮弱性能家用路由器 NAT 表。

---

### 3.2 远程桌面办公模式（原画锐利度、DPI 与协同）

#### 3.2.1 用户场景与交互细节
1. **文字锐利度无损感（YUV444 / 10-bit 可选）**：代码编写、表格处理、设计稿查看场景下，开启“清晰办公/原画文本模式”，消除 YUV420 色度半采样导致的红蓝小字发虚与彩边。
2. **自适应窗口与多 DPI 缩放**：
   - 控制端窗口缩放时，支持“等比适应”、“铺满无黑边”、“1:1 原像素滚动”。
   - 开启“自动匹配客户端分辨率与 DPI”后，桌面被控端自动调整显示分辨率/缩放比（如 MacBook Retina 控制 Windows 时匹配逻辑像素，防止字体过小）。
3. **双向无缝剪贴板**：支持纯文本（UTF-8）、RTF/HTML 富文本、单张图片（PNG/BMP）以及本地文件句柄引用复制粘贴；支持开关控制单向/关闭。
4. **局域网极速文件传输**：支持控制端直接拖拽本地文件到远程桌面窗口内自动上传到被控端桌面/当前焦点目录，或通过悬浮侧边栏文件管理器高速拉取/推送。

#### 3.2.2 技术关键点
- **YUV444 硬件编码支持检测与动态切换**：
  - NVENC（Turing+ 支持 HEVC YUV444 4:4:4 硬件编码，Ada Lovelace+ 支持 AV1）。
  - Apple VideoToolbox（Apple Silicon 支持 `kCVPixelFormatType_444YpCbCr8BiPlanarFullRange` HEVC 444）。
  - 若控制端解码器不支持 4:4:4 硬解（如部分老旧 Android 芯片仅支持 `NV12` 4:2:0 硬解），握手阶段能力协商自动回落至高码率 YUV420 + 锐化/文本增强提示，避免触发软解导致功耗飙升。
- **静止画面零带宽（VFR / Dirty Rect）**：办公场景屏幕静态时，编码器自动降帧至 `1~2 fps` 或仅在 `DXGI AcquireNextFrame` 检测到 `AccumulatedFrames > 0` / `DirtyRects > 0` 时触发编码发送，静止时码率趋近 `< 50 Kbps`。
- **大文件高速传输**：在 `0x04` 通道实现基于零拷贝文件映射与滑动窗口的多线程校验传输（Blake3 分块校验 + 断点续传），千兆内网跑满 `110 MB/s+`，2.5G 内网跑满 `270 MB/s+`。

#### 3.2.3 异常边界处理
- **超大图片/剪贴板风暴**：单次剪贴板图片限制默认上限（如 32 MB），超限提示改用文件传输通道；加入变更序列号（`ClipboardSeq`）去重，防止 A->B->A 死循环同步。
- **文件名与路径非法字符**：Windows 与 macOS/Android 跨端传输时自动清洗非法路径字符（如 `\/:*?"<>|`）并防止路径穿越（`../`）。

---

### 3.3 高清高刷游戏模式（高帧率、FPS 视角与独占全屏）

#### 3.3.1 用户场景与交互细节
1. **极致规格档位**：预设“流畅 (1080p60)”、“高刷竞技 (1080p144/240)”、“臻彩 4K (4K60/144)”、“自定义码率（5~200 Mbps）”。
2. **FPS 相对鼠标模式（Pointer Lock）**：针对《CS2》《APEX》《Valorant》等第一/三人称射击游戏，控制端捕获光标锁定（Windows `ClipCursor` + Raw Input / macOS `CGAssociateMouseAndMouseCursorPosition(false)` / Android 触控相对增量），向被控端注入原生相对位移 `MOUSEEVENTF_MOVE`（不带 `ABSOLUTE` 标志），实现 360 度无限转身不触边。
3. **全屏独占与 HDR/高刷适配**：自动识别被控端全屏独占（Exclusive Fullscreen）与无边框窗口（Borderless）切换引起的模式重置，自动下发 IDR 帧瞬间恢复画面；支持 HDR10（10-bit PQ HEVC/AV1）直通或色调映射（Tone Mapping）到 SDR 屏幕。

#### 3.3.2 技术关键点
- **Frame Pacing（帧步调平滑与超低延迟队列）**：
  - 采集端关闭无意义缓冲，仅保留 **1 帧最新纹理**；编码器强制关闭 B 帧（`max_b_frames = 0`），开启 `LowLatency` / `UltraLowLatency` 调优与切片/帧内刷新（Intra-Refresh）以消除关键帧码率尖峰引起的网络微卡顿。
  - 解码端采用“最近帧优先”策略（Decode-to-Present 队列深度 <= 1），若同时积压 >= 2 帧已解码帧且非参考依赖，直接丢弃旧帧保证当前输入反馈最新。
- **游戏模式自适应码率（GCC-Lite / 局域网主动探测）**：当检测到连续 3 个 RTT 周期丢包 > 1% 或排队延迟升高 > 4ms，先通过 FEC 冗余率调节抗丢包，再平滑下调目标码率 15%，避免暴降分辨率破坏观感；网络恢复后 3 秒内阶梯回升。

#### 3.3.3 异常边界处理
- **反作弊与 Raw Input 兼容性**：部分强反作弊游戏屏蔽虚拟坐标输入或拦截高位标志位，提供驱动级/硬件特征对齐选项（如标准 HID 相对位移、游戏模式下自动屏蔽本地系统热键如 `Alt+Tab` / `Win` 键透传开关）。
- **HDR 画面在 SDR 控制端过曝泛白**：若被控端开启 Windows AutoHDR/HDR10 而控制端不支持 HDR 渲染，在采集后/渲染前利用 D3D11/Metal 轻量级 Shader 执行 ACES/Reinhard 色调映射，或提供一键临时关闭被控端 HDR 开关。

---

### 3.4 多屏切换、虚拟屏（Headless）与自适应分辨率

#### 3.4.1 用户场景与交互细节
1. **多显示器无缝切换**：被控端接入多台物理显示器时，控制端悬浮工具栏提供“显示器 1 / 2 / 3”实时缩略图切换，支持快捷键切换或“多屏同时平铺/多窗口展开（桌面端双屏主控）”。
2. **无物理显示器（Headless）与虚拟显示器**：
   - 机房主机、插电合盖笔记本或拔掉显示器的 Mini PC（Mac mini / Windows 台式机），无需购买物理显卡欺骗器（HDMI Dummy Plug），ZeroBound 自动创建高刷虚拟显示器（最高支持自定义 4K@144Hz / 21:9 带鱼屏 / 手机 20:9 全面屏比例）。
3. **连接即自适应（Client-Driven Display Profile）**：手机竖屏或 2400x1080 全面屏控制 PC 玩游戏或办公时，可选“自动创建匹配手机宽高比的虚拟屏并设为主屏”，断开连接后毫秒级销毁虚拟屏并恢复原有物理屏拓扑。

#### 3.4.2 技术关键点
- **Windows IDD 虚拟显示器驱动（Indirect Display Driver, UMDF 2.x）**：
  - 随安装包部署自研签名 `zb-idd.dll` 虚拟显示驱动；通过 `IOCTL` 动态注入 EDID / ModeList，支持任意非标准分辨率（如 `2400x1080@120Hz`）与 HDR 元数据声明。
  - 当物理屏断开导致 DXGI `ACCESS_LOST` 或 `0` 个输出时，`zb-agent` 自动通过 `zb-service` 唤醒 1 块默认 `1920x1080@60Hz` 虚拟屏保证画面不黑屏。
- **macOS 虚拟显示器（`CGVirtualDisplay`）**：
  - 利用 macOS 13+ CoreGraphics 私有/系统级 `CGVirtualDisplayDescriptor` + `CGVirtualDisplaySettings` 在用户态动态创建 HiDPI 虚拟屏，并直接绑定 `SCContentFilter` 采集，无需内核 kext，兼容 SIP（System Integrity Protection）。
- **连接断线拓扑恢复快照**：连接改变分辨率或启用虚拟屏前，保存被控端原物理屏排列、主屏 ID、分辨率与 DPI 缩放快照；异常断线超时（如心跳丢失 15 秒）或正常退出后自动回滚。

#### 3.4.3 异常边界处理
- **笔记本合盖睡眠与显卡休眠**：Windows 被控开启“仅在断开前防休眠”或“常驻保活电源策略”引导（`SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED)` 仅针对推流期间，待机时允许按系统策略休眠并配合 WOL）。
- **macOS 合盖（Clamshell Mode）未接电源**：提示用户“未接电源合盖将强制睡眠”，在接电状态下配合 `caffeinate` / `IOPMAssertionCreateWithName` 阻止推流期间进入 Idle Sleep。

---

### 3.5 隐私屏（防窥黑屏）与安全退出机制

#### 3.5.1 用户场景与交互细节
远程访问办公室或家中公用电脑时，一键开启“隐私屏”：
1. 被控端所有物理显示器立即熄灭/显示纯黑全屏遮罩（或低功耗关闭背光），本地物理键鼠与触控板输入被临时锁定，防止旁人窥屏或误触干扰。
2. 支持被控端物理用户紧急夺回控制权（如连续按 3 次 `Ctrl+Alt+Del` 或专属实体按键组合/电源键唤醒锁定界面后退出隐私模式）。

#### 3.5.2 技术关键点
- **Windows 隐私屏双层实现**：
  - **硬件级（首选，配合 IDD 虚拟屏）**：创建与主屏同规格的 IDD 虚拟屏并设为唯一活跃输出（或通过 `SetDisplayConfig` 暂时禁用物理显示器输出路径 `SDC_APPLY`），`DXGI` 仅采集该虚拟屏，物理屏幕直接进入无信号省电熄屏状态——既彻底黑屏，又不影响 GPU 硬件渲染。
  - **遮罩层兜底（无 IDD 驱动或特殊显卡）**：结合 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`（在 Win10 2004+ 生效）创建全屏置顶防窥黑屏窗口，DXGI/WGC 采集时自动穿透该窗口仅采集下层桌面，同时配合低级钩子拦截物理本地输入。
- **macOS 隐私屏实现**：创建 `CGVirtualDisplay` 并将其设为主 Mirror/唯一活动输出，或利用 `CGDisplayFade` + 全屏 `NSWindow`（设置 `sharingType = .none` 使 `ScreenCaptureKit` 可过滤该窗口的 `exceptingWindows`）实现本地黑屏而远程清晰可见。

#### 3.5.3 异常边界处理
- **网络异常断开导致被控端永远黑屏死锁**：这是极高优先级安全红线！被控端必须内置 **Watchdog 看门狗定时器**：一旦连续 `5 秒` 未收到控制端有效加密心跳，或用户按下 `Ctrl+Alt+Del` 进入 Winlogon 安全桌面，或强制断开会话，**0.5 秒内自动关闭隐私屏、恢复物理显示器路径与本地键鼠输入**。

---

### 3.6 系统音频同步与麦克风/手柄震动回传

#### 3.6.1 用户场景与交互细节
1. **被控端系统音频零感知同步**：被控端游戏、视频、会议语音实时回传至控制端播放，自动根据连接端设置静音被控端本地扬声器（避免公放扰民），断开时恢复原音量状态。
2. **双向语音 / 麦克风透传**：控制端玩联机游戏或远程开会时，可将本地麦克风音频回传注入被控端虚拟麦克风设备。
3. **手柄震动（Haptic Feedback）回传**：PC 游戏触发 Xbox 手柄左右马达大小震动信号时，实时回传至控制端外接手柄或 Android 手机线性马达震动。

#### 3.6.2 技术关键点
- **音频采集与播放**：
  - Windows：`WASAPI Loopback` 独占/共享事件驱动采集（48kHz Stereo/5.1 Float32），配合 `EndpointVolume` 静音本机物理输出（注意不要静音 Loopback 流本身，Win10 2004+ 支持进程排除静音或虚拟音频端点）。
  - macOS：直接利用 `ScreenCaptureKit` 原生同步音频回调（`SCStreamOutputType.audio`），彻底免除第三方虚拟声卡（如 BlackHole）安装痛点！
  - Android 播放：使用 `Oboe` 强制 `AudioApi::AAudio` + `PerformanceMode::LowLatency` + `SharingMode::Exclusive`（若设备支持），端到端音频缓冲压低至 `10~15 ms`。
- **编解码**：Opus `48 kHz`，帧长 `5 ms`（游戏超低延迟模式）或 `10 ms`（办公省流模式），码率 `96~192 kbps`，带内 FEC + PLC。
- **震动回传**：`ViGEmBus` 注册 `XInput` 回调 `EVT_VIGEM_X360_NOTIFICATION` 捕获 `(LargeMotor, SmallMotor)`，通过 `0x03` 通道回传至控制端（Windows XInput / macOS `GCController` / Android `InputDevice.getVibratorManager()`）。

#### 3.6.3 异常边界处理
- **音画同步漂移（A/V Drift）**：以被控端单调时钟（`QPC` / `mach_continuous_time`）统一打标音视频采样时间戳，控制端在 `15 ms` 容差窗内平滑微调音频重采样率（`+-0.5%` 变速不变调），超过 `60 ms` 直接丢弃积压音频包快速对齐。
- **默认音频设备热插拔**：Windows 被控端插拔耳机/HDMI 时监听 `IMMNotificationClient::OnDefaultDeviceChanged`，自动无缝重建 WASAPI Loopback 流。

---

### 3.7 多端输入控制与 UU远程特色游戏虚拟 HUD

#### 3.7.1 用户场景与交互细节
1. **键鼠直通**：支持全键盘扫描码（Scancode，解决非美式键盘与游戏按键识别）、组合键（`Win`/`Command` 映射可切换）、鼠标侧键（X1/X2）、水平与垂直高精度滚轮。
2. **物理手柄透传**：
   - Windows / macOS / Android 控制端插入 Xbox / PS5 DualSense / Switch Pro / 蓝牙拉伸手柄，自动识别并通过网络透传至 Windows 被控端虚拟出标准 Xbox 360（或 DualShock 4）物理设备。
   - 支持最多 4 个手柄同时接入本地联机。
3. **Android 特色触控双模式**：
   - **直触模式（Direct Touch / 平板绘图体验）**：手指点击屏幕任意位置，指针瞬移并按下左键，支持双指捏合缩放、双指上下平滑滚动、长按触发右键。
   - **触控板指针模式（Trackpad / 精准微操）**：全屏变为笔记本高精度触控板，手指滑动控制光标相对位移（带加速度曲线），单指轻点左键、双指轻点右键、双指拖动、边缘悬停滚动。
4. **UU远程特色可编程游戏虚拟按键 / 轮盘 HUD（Flutter 透明层）**：
   - 内置常用游戏预设模板（《原神/星铁》《英雄联盟/云顶》《CS2/APEX》《永劫无间》《DNF/魔兽世界》），并支持云端/本地导出 JSON 方案。
   - **可视化编辑模式**：玩家可在半透明悬浮界面自由拖拽、缩放大小、调节透明度、绑定键位组合：
     - **虚拟左摇杆（WASD 8向键 / 模拟手柄左摇杆）**；
     - **右半屏滑屏视角区（FPS 相对鼠标视角或手柄右摇杆）**；
     - **独立功能按键（支持单击、长按连发、宏组合键如 `Shift+E`、开镜同步开火）**；
     - **轮盘技能键（按下拖拽选方向释放）**；
     - **虚拟手柄全键位布局（LB/LT/RB/RT/ABXY/十字键）**。

#### 3.7.2 技术关键点
- **输入零等待直通架构**：Android 的 `SurfaceView` 手势/手柄与 Flutter HUD 的点击事件分流：HUD 控件命中区域由 Flutter 消费并立即通过 FFI 写入 `zb-input` 环形缓冲区直发 `0x03` UDP 通道；非 HUD 空白区域事件直接由透明触摸分发器计算归一化坐标或相对增量注入同一高频发送线程。
- **键盘扫描码（Set 1 Scancode）规范化**：控制端无论物理设备是 macOS `CGKeyCode` 还是 Android `KeyEvent.KEYCODE_*`，在发送端统一映射为 **USB HID Usage ID / AT Scan Code Set 1**，被控端按目标 OS 还原，彻底解决大小写锁定不同步、游戏不识别 `VK_CODE` 问题。
- **Windows 虚拟手柄驱动**：集成 `ViGEmBus`（支持模拟 `Xbox 360` 控制器与 `DualShock 4`），由 `zb-agent` 在用户会话中通过 `vigem_target_x360_alloc()` 动态创建并在断线时自动拔除，防止残留“幽灵手柄”干扰本地操作。

#### 3.7.3 异常边界处理
- **断线卡键（Stuck Keys）防护**：控制端窗口失焦（`Alt+Tab` 切出）或网络超时 `300 ms` 未收到客户端输入保活包，被控端必须维护“当前按下键位/手柄按钮位图”，强制发送全量抬起（KeyUp / Axis Zero）重置状态，杜绝角色一直往前跑或 `Ctrl/Shift` 锁死。
- **Mac `Command` 与 Windows `Ctrl/Win` 键习惯冲突**：提供“办公映射（Mac `Cmd` <-> Win `Ctrl`）”与“原汁游戏映射（Mac `Cmd` <-> Win `Win`）”一键切换。

---

### 3.8 远端电源、UAC 提权与锁屏穿透

#### 3.8.1 用户场景与交互细节
1. **Windows 锁屏与 UAC 弹窗控制**：远程重启后停留在 Windows 登录输入密码/PIN 界面，或打开管理员权限软件弹出 UAC 变暗遮罩时，画面不黑屏、不卡死，控制端依然可以正常移动鼠标、输入密码完成登录或点击“是”。
2. **远端电源操作**：悬浮菜单提供“锁屏”、“注销”、“重启（含重启后自动重连提示）”、“睡眠”、“关机”。
3. **局域网唤醒（WOL）**：设备列表对已记录 MAC 地址的离线主机提供“一键唤醒”按钮，同时向局域网发送 Magic Packet。

#### 3.8.2 技术关键点
- **Windows 双进程 Session 0 架构**：
  - `zb-service.exe` 运行于 `NT AUTHORITY\SYSTEM`（Session 0），持续监听会话变更（`WTSRegisterSessionNotification`）。
  - 当活动控制台会话切换至 **Winlogon 桌面** 或 **UAC 安全桌面**（`OpenInputDesktop` 切换）时，普通用户权限的 `zb-agent.exe` 无法采集和 `SendInput`。此时 `zb-service.exe` 自动创建高权限 Token（复制 `winlogon.exe` 令牌并附加 UIAccess 或在目标桌面切换线程 `SetThreadDesktop`）拉起临时桌面工作线程或执行 `SendInput`，待回到默认用户桌面后无缝交还给 `zb-agent.exe`。
- **macOS 登录窗口（LoginWindow）保活**：通过 `/Library/LaunchAgents` + `/Library/LaunchDaemons`（可选前置授权）在登录前会话支持基础连接提示，用户会话登录后 `LaunchAgent` 立即接管完整 `ScreenCaptureKit` 推流。
- **WOL 魔术包**：`zb-net` 在配对成功时自动收集被控端物理网卡 MAC 地址；唤醒时向 `255.255.255.255:9` 及子网定向广播地址并发连发 3 组 `6x0xFF + 16xMAC` 魔术包。

#### 3.8.3 异常边界处理
- **UAC 切换瞬间的 DXGI `DXGI_ERROR_ACCESS_LOST`**：Desktop Duplication 在桌面切换（User Desktop <-> Secure Desktop）时会立即返回 `ACCESS_LOST`；捕获线程捕获该错误后必须在 `<= 50 ms` 内重绑定当前活动桌面（`OpenInputDesktop`）并重建 `IDXGIOutputDuplication`，对控制端表现为无缝衔接。

---

## 4. 三端（Windows / macOS / Android）功能支持矩阵表

| 功能模块 | 子功能点 | Windows (Host / Client) | macOS (Host / Client) | Android (Client) | 备注 / Phase 界定 |
| :--- | :--- | :---: | :---: | :---: | :--- |
| **设备发现与跨网直连** | 局域网 mDNS + UDP 47988 自动发现 | Host + Client | Host + Client | Client | Phase 1 |
| | 跨网 9 位设备码+6 位验证码 / 同账号设备列表 | Host + Client | Host + Client | Client | Phase 1 (`services/zb-signal`) |
| | 6 级建连瀑布流 (IPv6 / UPnP / STUN / 对称NAT / Relay) | Host + Client | Host + Client | Client | Phase 1 |
| | Relay 兜底时每 30s 静默升级 P2P + 0-RTT 切换 | Host + Client | Host + Client | Client | Phase 1 (含 5G<->Wi-Fi 迁移) |
| | 顶部实时链路拓扑徽章 (`LAN`/`IPv6`/`NAT P2P`/`Relay`) | Client | Client | Client | Phase 1 |
| | SPAKE2 + ChaCha20/AES-GCM 全程端到端加密 | Host + Client | Host + Client | Client | Phase 1 (含中继盲转保护) |
| **视频管线** | H.264 / HEVC (1080p60 ~ 4K144) | Host + Client | Host + Client | Client (1080p120/4K60 视芯片) | Phase 1 |
| | AV1 硬编/硬解 | Host + Client (RTX40/RX7000/Arc) | Client (M3+) | Client (Android 14+ 芯片支持时) | Phase 1 自动协商 |
| | YUV444 原画文字锐利模式 | Host + Client (NVENC/软转显存) | Host + Client (Apple Silicon) | Client (视 SoC，否则高码率 420) | Phase 1 |
| | HDR10 直通 & 自动 Tone Mapping | Host + Client | Host + Client | Client (HDR10 屏幕) | Phase 2 完整 HDR，Phase 1 SDR 映射 |
| **屏幕与显示** | 多物理屏实时切换 | Host + Client | Host + Client | Client | Phase 1 |
| | 虚拟屏 (IDD / CGVirtualDisplay) & Headless | Host | Host | Client 触发远端创建 | Phase 1 |
| | 自适应客户端分辨率 & 比例 | Host + Client | Host + Client | Client | Phase 1 |
| | 隐私屏（物理防窥黑屏） | Host | Host | Client 远程开关 | Phase 1 |
| **音频与反馈** | 系统声音低延迟同步 (Opus 5ms) | Host (WASAPI) + Client | Host (SCK) + Client | Client (Oboe/AAudio) | Phase 1 |
| | 麦克风语音透传 | Host + Client | Host + Client | Client | Phase 2 |
| | 手柄震动马达回传 | Host (ViGEm) + Client | Client (GCController) | Client (设备线性马达) | Phase 1 |
| **输入与游戏 HUD** | 硬件光标形状同步与 0ms 本地渲染 | Host + Client | Host + Client | Client (指针模式) | Phase 1 |
| | FPS 相对视角锁定模式 | Host + Client | Host + Client | Client | Phase 1 |
| | 物理手柄直通 (Xbox/PS5) | Host (ViGEmBus) + Client | Client (透传至 Win Host) | Client (透传至 Win Host) | Phase 1 |
| | 触控直触/指针双模式 | - | - | Client | Phase 1 |
| | 可编程虚拟按键/轮盘游戏 HUD | - | - | Client (Flutter 透明层) | Phase 1 |
| **系统与协同** | 双向剪贴板（文本/图片） | Host + Client | Host + Client | Client | Phase 1 |
| | 局域网极速文件拖拽传输 | Host + Client | Host + Client | Client (文件选择器) | Phase 1 |
| | 锁屏/UAC 安全桌面穿透 | Host (Session 0 服务) | Host (登录态后完整接管) | - | Phase 1 |
| | WOL 局域网唤醒 | Host (收集MAC) + Client | Host + Client | Client | Phase 1 |
| | Android 作为被控端 (Host) | - | - | **Phase 2 预留接口** | Phase 2 |

---

## 5. 核心用户交互流程

### 5.1 局域网/跨网 6 级建连瀑布流与 P2P 静默升级图

```mermaid
flowchart TD
    START["发起连接 (局域网发现 / 9位设备码 / 同账号列表)"] --> T0{"Tier 0: LanDirect\nmDNS + UDP 47988"}
    T0 -->|"同子网可达 (<=8ms)"| OK_LAN["连接成功: UI 徽章 [LAN 直连]"]
    T0 -->|"非局域网 / 超时"| SIG["并行向 services/zb-signal 交换候选地址与 RFC 5780 NAT 类型"]
    
    SIG --> T1{"Tier 1: WanIpv6Direct\n公网 IPv6 + SPI 针孔互发 0xF1"}
    T1 -->|"IPv6 双向穿透"| OK_V6["连接成功: UI 徽章 [IPv6 P2P]"]
    T1 -->|"无 IPv6 / 防火墙阻断"| T2{"Tier 2: WanPortMapDirect\nUPnP-IGD / NAT-PMP / PCP"}
    
    T2 -->|"端口映射成功"| OK_P2P["连接成功: UI 徽章 [NAT 打洞 P2P]"]
    T2 -->|"网关不支持"| T3{"Tier 3: WanStunConeP2p\nCone NAT <10ms 同步并发打洞"}
    
    T3 -->|"打洞命中"| OK_P2P
    T3 -->|"对称型 NAT3/NAT4"| T4{"Tier 4: WanSymmetricP2p\n步长预测 + 64x256 生日悖论 (<25KB, <=1.2s)"}
    
    T4 -->|"命中"| OK_P2P
    T4 -->|"累计超时 >= 2000ms"| T5["Tier 5: WanRelayFallback\n立即切入端到端密文微中继 (不阻塞操作)"]
    T5 --> UI_REL["UI 徽章 [Relay 兜底]"]
    UI_REL -->|"每 30s 或网络切换触发"| BG["后台静默重跑 Tier 1~4 并发打洞"]
    BG -->|"打洞成功"| UPGRADE["0-RTT 平滑切回 P2P 直连并释放 Relay"]
    UPGRADE --> OK_P2P
```

### 5.2 局域网发现、安全握手与零拷贝首帧建连时序图

```mermaid
sequenceDiagram
    autonumber
    participant C_UI as "控制端 zb-ui (按需启动)"
    participant C_NET as "控制端 zb-net (UDP 47990)"
    participant H_SVC as "被控端 zb-service (常驻 <15MB)"
    participant H_AGENT as "被控端 zb-agent (User Session)"

    C_UI->>C_NET: 启动 mDNS (_zerobound._udp.local.) + UDP 47988 探测
    H_SVC-->>C_NET: 返回设备元数据 (主机名/指纹/编解码能力/端口47990)
    C_UI->>C_UI: 渲染设备卡片 (<500ms)，用户点击连接
    C_NET->>H_SVC: UDP 47990 [0x04] ClientHello (X25519 临时公钥 + 设备指纹)
    alt 首次连接需 PIN 验证
        H_SVC->>H_AGENT: 通知弹窗显示 6 位 PIN 码 (或扫码 Token)
        C_UI->>C_NET: 用户输入 6 位 PIN，发起 SPAKE2 双向认证
    else 已在信任库
        H_SVC->>H_SVC: Ed25519 签名校验通过，静默授权
    end
    H_SVC-->>C_NET: [0x04] ServerAuthOK (会话密钥派生完成 + 屏幕/音频列表)
    C_NET->>H_SVC: [0x04] StartStreamReq (期望分辨率/FPS/编码器/虚拟屏开关)
    H_SVC->>H_AGENT: 唤醒采集与编码管线 (RAM 从 12MB 升至 ~45MB)
    H_AGENT->>H_AGENT: DXGI/SCK 零拷贝纹理 -> NVENC/VideoToolbox 产出 IDR 帧
    H_AGENT-->>C_NET: [0x01] 首帧 IDR 分片 + [0x02] Opus 音频 + [0x03] 光标位图
    C_NET->>C_UI: 原生硬解直通 SwapChain/CAMetalLayer/SurfaceView 渲染首帧 (<=350ms)
```

### 5.3 被控端进程分离与 UAC/锁屏桌面切换状态机

```mermaid
stateDiagram-v2
    [*] --> IdleDaemon: "开机启动 zb-service (Session 0, RAM <= 15MB)"
    IdleDaemon --> UserAgentReady: "用户登录桌面，拉起 zb-agent"
    UserAgentReady --> StreamingNormal: "收到已授权控制端 StartStreamReq"
    
    StreamingNormal --> SecureDesktop: "检测到 UAC 弹窗或 Win+L 锁屏 (ACCESS_LOST)"
    SecureDesktop --> StreamingNormal: "用户完成授权/解锁，切回 Default Desktop"
    
    StreamingNormal --> PrivacyMode: "控制端开启隐私屏 (启用 IDD 熄灭物理屏)"
    PrivacyMode --> StreamingNormal: "控制端关闭隐私屏"
    PrivacyMode --> EmergencyRestore: "心跳超时 5s 或本地按下 Ctrl+Alt+Del"
    EmergencyRestore --> StreamingNormal: "0.5s 内强制恢复物理屏与输入"

    StreamingNormal --> UserAgentReady: "会话正常结束，释放编解码器与显存"
    StreamingNormal --> UserAgentReady: "控制端断线，回滚临时虚拟屏与分辨率快照"
```

### 5.4 Android 控制端触控/游戏 HUD 与原生硬解协同流

```mermaid
flowchart TD
    NET["zb-net (UDP 47990 接收与 FEC 重组)"] -->|"0x01 视频 NALU"| DEC["NDK AMediaCodec (LowLatency 异步解码)"]
    DEC -->|"零拷贝 HWC 直交"| SURF["SurfaceView (ANativeWindow)"]
    NET -->|"0x02 Opus"| OBOE["Oboe AAudio LowLatency 播放"]
    NET -->|"0x03 光标/震动"| VIB["Android VibratorManager / 本地光标绘制"]

    SURF -->|"底层全屏硬件合成"| COMP["Android SurfaceFlinger / HWC"]
    HUD["Flutter Impeller 透明叠加层 (仅绘制虚拟按键/轮盘/悬浮球)"] -->|"上层透明层合成"| COMP

    TOUCH["用户触控 / 物理蓝牙手柄"] -->|"命中 HUD 控件"| HUD_MAP["映射为键盘 Scancode / 虚拟摇杆轴"]
    TOUCH -->|"未命中 HUD 控件"| MODE{"触控模式判断"}
    MODE -->|"直触模式"| ABS["绝对坐标归一化 + 双指手势"]
    MODE -->|"指针/FPS模式"| REL["相对位移增量 dx, dy"]
    HUD_MAP & ABS & REL -->|"FFI 写入环形队列"| SEND["zb-input 高频直发 UDP 0x03"]
```

---

## 6. 分阶段研发路线图（Roadmap）

采用 **4 个核心里程碑（M1 -> M4）** 推进，确保每一个阶段均有可实测、可量化的交付物与 SLA 基线门禁。

```mermaid
flowchart LR
    M1["M1: 核心链路与信令底座 (W1-W4)\nzb-signal + 局域网/STUN P2P + 1080p60零拷贝"] --> M2["M2: 跨网打洞、高刷与外设 HUD (W5-W8)\n6级瀑布流/对称打洞 + 4K144 + ViGEm + Android HUD"]
    M2 --> M3["M3: 多屏/虚拟屏/隐私屏与打磨 (W9-W12)\nIDD/CGVirtualDisplay + 隐私屏 + UAC穿透 + 0-RTT迁移"]
    M3 --> M4["M4: 三端工程与服务端发布 (W13-W15)\n双进程减重验收 + 签名公证 + zb-signal容器上线"]
```

### 里程碑详细验收清单

| 里程碑 | 周期 | 核心交付内容 | 量化验收门禁 (Exit Criteria) |
| :--- | :---: | :--- | :--- |
| **M1: 核心链路与信令底座** | 第 1~4 周 | Monorepo 骨架搭建；`services/zb-signal`（WebSocket/QUIC + 双端口 STUN + 9位码映射）；`zb-proto`/`zb-crypto`/`zb-net` 单端口 UDP 复用；Windows DXGI->NVENC & macOS SCK->VideoToolbox 硬编；三端原生零拷贝渲染上屏；基础键鼠与音频。 | 1. 局域网 mDNS + 47988 发现 < 500ms。<br>2. 跨网 9 位码 + 6 位验证码在 Cone NAT 下打洞直连成功。<br>3. Win<->Win / Mac<->Win / Win->Android 1080p60 跑通，无内存泄漏。 |
| **M2: 跨网打洞、高刷与外设 HUD** | 第 5~8 周 | 完整 **6 级建连瀑布流**（IPv6 针孔 + UPnP + 对称 NAT `64x256` 生日悖论探测 + `2000ms` Relay 兜底 + 30s 后台静默升级）；UI 顶部链路拓扑徽章；Frame Pacing 与 FEC；YUV444；0ms 硬件光标；FPS 锁定；ViGEmBus 与 Android 触控/HUD。 | 1. 跨网 P2P 综合直连率 **>= 88%**，打洞 **P50 <= 600ms / P95 <= 1800ms**。<br>2. LAN 1080p@144Hz 延迟 **<= 8.0ms**，跨网 P2P **<= OWD + 10.0ms**。<br>3. Android 手柄与虚拟 HUD 可流畅游玩动作/FPS 游戏。 |
| **M3: 多屏、虚拟屏、迁移与穿透** | 第 9~12 周 | Wi-Fi <-> 5G **0-RTT 连接迁移**；Windows IDD 虚拟屏与 macOS `CGVirtualDisplay`；客户端自适应分辨率；隐私屏（含 5s 看门狗）；`zb-service` Session 0 UAC/锁屏穿透；双向剪贴板、文件高速拖拽传输、WOL 唤醒。 | 1. 5G <-> Wi-Fi 切换不断线，0-RTT 恢复 <= 150ms。<br>2. 无显示器主机正常创建 4K 虚拟屏；UAC/锁屏不断流。<br>3. 隐私屏断网 5 秒内 100% 自动恢复物理屏。 |
| **M4: 极低资源验收与全端发布** | 第 13~15 周 | 桌面端“纯原生后台 + 按需拉起 `zb-ui`”双进程剥离；`services/zb-signal` 2C4G 10万并发压测与容器发布；Windows NSIS/MSI（含 `netsh` 防火墙入站放行 + 驱动 + EV 签名）；macOS Universal `.dmg` 与公证；Android `arm64-v8a` 发布。 | 1. **SLA 全项达标**：待机（含 45s 跨网心跳）RAM <= 15MB / CPU < 0.1%；推流 RAM <= 55MB / CPU <= 2%；拉流 RAM <= 90MB/110MB。<br>2. 连续 24 小时稳定性烤机无崩溃、无句柄泄漏。 |

---

## 7. 团队角色配置与模块职责分工建议

针对 Phase 1 目标（15 周交付三端可用工业级版本），建议配置 **6~7 人精干全栈原生研发小组**：

| 角色 | 人数 | 核心负责模块 (`crates/` / `native/` / `apps/`) | 关键交付责任 |
| :--- | :---: | :--- | :--- |
| **系统架构 / Rust 核心与信令主程** | 1~2 | `zb-proto`, `zb-crypto`, `zb-net`, `services/zb-signal`, `zb-transfer`, `zb-ffi` | 单端口 UDP 多路复用、6 级建连瀑布流（STUN/对称NAT/0-RTT迁移）、`zb-signal` 信令与微中继高并发服务、`flutter_rust_bridge` v2 ABI、双进程 IPC。 |
| **Windows 图形与驱动工程师** | 1~2 | `native/windows`, `drivers/windows-idd`, `zb-capture`, `zb-codec` | DXGI/WGC 零拷贝采集、NVENC/AMF/VPL D3D11 直通、DirectComposition 渲染、IDD 虚拟屏驱动、`zb-service` Session 0 UAC/锁屏穿透、ViGEmBus 封装。 |
| **macOS 音视频与系统工程师** | 1 | `native/macos`, `zb-capture`, `zb-codec`, `zb-input` | `ScreenCaptureKit` 音视频零拷贝采集、`VideoToolbox` 硬编硬解、`CAMetalLayer` (ProMotion 120Hz)、`CGVirtualDisplay`、`CGEvent`、Universal 签名公证。 |
| **Android NDK / 音视频工程师** | 1 | `native/android`, `zb-audio`, `zb-input` | `AMediaCodec` 异步低延迟绑定 `SurfaceView`、`Oboe` (`AAudio`) 播放、触控/手柄原生捕获、APK 体积与内存极限压榨。 |
| **Flutter UI & 交互工程师** | 1 | `apps/zb-ui` | 设备管理主界面、悬浮菜单与性能遥测 OSD、移动端游戏 HUD 编辑器（摇杆/轮盘/宏按键）、桌面端按需拉起/退出生命周期联调。 |
| **QA / 自动化与构建发布工程师** | 1 | `scripts/`, `.github/workflows/`, 测试夹具 | 三端 CI/CD 流水线、硬件高速相机/光电测延迟台账、弱网丢包模拟压测、24 小时内存/句柄泄漏与权限引导回归测试。 |

---

## 8. 非功能性红线与安全合规要求

1. **零窥探隐私保护与可选纯内网模式**：跨网 `services/zb-signal` 仅负责信令交换与端到端密文（`ChaCha20-Poly1305`/`AES-256-GCM`）盲转，不存储用户桌面画面或键盘明文；同时支持用户开启“仅局域网离线模式”，彻底关闭一切公网心跳外连。
2. **输入与提权最小权限原则**：
   - `zb-service` 仅开放本地命名管道给经过数字签名校验的同目录 `zb-agent` 与 `zb-ui`，严禁监听公网/局域网未认证管理端口。
   - 文件传输写入严格限制在用户选定目录或系统下载/桌面目录，校验规范化路径防止目录穿越攻击。
3. **崩溃自愈与驱动安全**：
   - 显卡驱动 TDR（Timeout Detection and Recovery）重置时，采集与解码管线必须在 `500 ms` 内感知 `DXGI_ERROR_DEVICE_REMOVED` 并自动重建 D3D11 Device，严禁引发宿主崩溃。
   - 若 IDD 虚拟屏驱动卸载或异常退出，系统必须自动降级回退至物理显示器，禁止造成系统无信号黑屏。
