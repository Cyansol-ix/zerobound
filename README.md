# ZeroBound（零界远程）开发与技术文档总览

> **项目代号**：`ZeroBound`（中文名：**零界远程**；仓库与包前缀：`zerobound` / `zb-*`）  
> **阶段范围**：Phase 1 覆盖 **Windows**、**macOS**、**Android** 三大平台，及轻量级协调服务 `services/zb-signal`  
> **核心定位**：对标 **UU远程** 的交互与游戏外设体验，聚焦局域网超低延迟、非局域网优先 P2P 打洞直连与极致低系统资源占用

---

## 1. 核心架构速览

ZeroBound 围绕 **Three Zero Principles（三零设计原则）** 构建：

1. **Zero-Copy（全链路显存零拷贝）**：被控端采集表面句柄（`ID3D11Texture2D` / `IOSurfaceRef`）直接送入硬件编码器，控制端硬件解码直接输出到系统底层交换链或合成器（`IDXGISwapChain3` / `CAMetalLayer` / `SurfaceView ANativeWindow`），全程不经过 CPU 像素回读与 UI 引擎纹理重采样。
2. **Zero-Overhead（守护进程与按需 UI 分离）**：桌面端被控待机仅运行纯原生守护进程（`zb-service` / `zb-agent`），不加载 Flutter / WebView 运行时；维持 `45 s` 轻量信令心跳时待机内存仍锁定在 **<= 15 MB**；仅在打开主界面或发起主控时按需拉起 `zb-ui`，关闭窗口立即释放 UI 内存。
3. **Zero-Friction（局域网直连 + 非局域网优先 P2P 打洞）**：
   - **局域网零配置发现**：mDNS（`_zerobound._udp.local.`）+ UDP `47988` 广播毫秒级发现直连；
   - **非局域网 6 级 P2P 优先建连瀑布流**：`Tier 0 LanDirect` -> `Tier 1 WanIpv6Direct`（公网 IPv6 SPI 状态防火墙针孔穿透）-> `Tier 2 WanPortMapDirect`（UPnP-IGD / NAT-PMP / PCP）-> `Tier 3 WanStunConeP2p`（RFC 5780 锥形 NAT `< 10 ms` 时间同步并发 `0xF1` 打洞）-> `Tier 4 WanSymmetricP2p`（NAT3+NAT4 端口步长预测 + 受控生日悖论 64 Socket vs 256 端口探测，`< 25 KB / <= 1.2 s`）-> `Tier 5 WanRelayFallback`（`2000 ms` 超时加密微中继兜底 + 每 `30 s` 后台静默 0-RTT 切回 P2P）；
   - **外设与无头生态**：SPAKE2 6 位 PIN / 扫码 / 9 位设备码配对、Noise_IK 1-RTT 会话协商、IDD / `CGVirtualDisplay` 无头虚拟屏、ViGEmBus 虚拟手柄震动回传及 Android 可编程游戏虚拟按键 HUD。

### 1.1 Phase 1 平台与服务角色矩阵

| 组件 / 平台 | 最低系统与架构要求 | Phase 1 角色 | 核心技术栈 | 扩展规划 |
| :--- | :--- | :--- | :--- | :--- |
| **Windows** | Win10 2004+ / Win11 (`x86_64`) | **Host（被控）+ Client（主控）** | DXGI DD / WGC、D3D11 + NVENC / AMF / Intel VPL、IDD 虚拟屏、DirectComposition、`IDXGISwapChain3`、WASAPI、`SendInput` + ViGEmBus、`zb-service.exe` (Session 0) + `zb-agent.exe` | `arm64` 原生支持 |
| **macOS** | macOS 13.0 Ventura+ (`arm64` + `x86_64` Universal) | **Host（被控）+ Client（主控）** | `ScreenCaptureKit` + `IOSurface`、`VideoToolbox`、`CAMetalLayer` (ProMotion 120Hz)、`CGVirtualDisplay`、`CGEvent`、`LaunchAgent` | HAL 独立虚拟音频隔离 |
| **Android** | Android 10 (API 29)+，推荐 Android 11+ (`arm64-v8a`) | **Client（主控）** | NDK `AMediaCodec` 异步低延迟、`SurfaceView` (`ANativeWindow` 直交 HWC)、`Oboe` (`AAudio`)、原生触控/手柄与 Flutter 透明 HUD | Phase 2 扩展被控端（`MediaProjection`） |
| **`services/zb-signal`** | Linux (`x86_64`/`arm64`) 容器化部署 | **轻量信令 + RFC 5780 STUN + 密文微中继** | 纯 Rust (`tokio` + WebSocket/QUIC 信令 + 双 IP/双端口 STUN)，单机 2C4G 支撑 10 万+ 待机设备（常规会话零媒体流经过） | 多地域边缘节点就近调度 |

### 1.2 核心模块与网络通道

- **Rust 核心引擎（`crates/`）**：`zb-proto`（线协议）、`zb-crypto`（Ed25519 / SPAKE2 / Noise_IK / AEAD 原地加解密）、`zb-net`（局域网发现、6 级 P2P 打洞与 0-RTT 连接迁移、Pacing、自适应 XOR/RS FEC、OWD 拥塞控制）、`zb-capture`、`zb-codec`、`zb-audio`、`zb-input`、`zb-transfer`、`zb-ffi`（C ABI & `flutter_rust_bridge` v2）。
- **原生加速层（`native/`）与 UI 层（`apps/zb-ui`）**：三端底层硬件管线封装于 `native/windows`、`native/macos`、`native/android`，控制台与触控 HUD 基于 Flutter (Impeller)。
- **网络发现与单端口复用**：
  - 局域网发现：mDNS `_zerobound._udp.local.` + UDP 广播兜底端口 `47988`。
  - 媒体与控制会话：单端口 UDP `47990` 多路复用（`0x01` 视频分片、`0x02` Opus 音频、`0x03` 实时输入与硬件光标、`0x04` 可靠控制与文件/剪贴板流、`0x05` 时钟同步/CGNAT 保活与遥测心跳、`0xF1` P2P 并发打洞探针）。

---

## 2. 核心 SLA 性能红线

| 指标项 | 目标值 | 说明 |
| :--- | :--- | :--- |
| **局域网端到端管线延迟** | **<= 8.0 ms** | 1080p@60Hz / 144Hz（有线千兆 / Wi-Fi 6），含采集、硬编、传输加解密、硬解与渲染提交 |
| **跨网 P2P 端到端延迟** | **<= 物理 OWD + 10.0 ms** | `PathProfile::WanP2p` 模式下含弹性抖动缓冲（`2~15 ms`）与编解码渲染附加开销 |
| **非局域网 P2P 直连率** | **>= 88%** | IPv6 + 锥形 NAT 100%，NAT3+NAT4 进阶打洞（步长预测 + 生日悖论）`>= 65%` |
| **P2P 打洞建连耗时** | **P50 <= 600 ms / P95 <= 1800 ms** | `2000 ms` 未连通自动切密文微中继，且每 `30 s` 后台静默升级回 P2P |
| **Wi-Fi <-> 5G 迁移** | **0-RTT 无缝迁移（卡顿 <= 150 ms）** | 依托 `SessionID (4B)` + AEAD 校验实现不断流、不误释放输入键位 |
| **硬件光标感知延迟** | **0 ms 体感延迟** | 形状缓存哈希同步 + 控制端本地系统光标层渲染 |
| **极限画质规格** | **4K@144Hz / 1080p@240Hz** | 支持办公锐利文字模式（可选 YUV444）与游戏高刷动态模式（跨网支持 LTR 抗丢包） |
| **被控端待机占用** | **RAM <= 15 MB / CPU < 0.1%** | 仅原生后台进程运行（含 `45 s` 轻量信令保活），无 UI 引擎常驻 |
| **被控端推流占用** | **RAM <= 55 MB / CPU <= 2% / 3D GPU <= 3%** | 1080p@60fps 硬件编码场景（不含独立媒体编码引擎 VPU） |
| **控制端拉流占用** | **桌面 RAM <= 90 MB / Android <= 110 MB / CPU <= 3%** | 1080p@60fps 硬解直出渲染场景 |

---

## 3. 文档目录导航

### 开发文档系列（[`docs/development/`](./docs/development/)）

| 文档 | 核心内容 | 适用角色 |
| :--- | :--- | :--- |
| [00-开发总纲与产品需求规格(PRD).md](./docs/development/00-%E5%BC%80%E5%8F%91%E6%80%BB%E7%BA%B2%E4%B8%8E%E4%BA%A7%E5%93%81%E9%9C%80%E6%B1%82%E8%A7%84%E6%A0%BC(PRD).md) | 对标 UU远程核心功能（含跨网 9 位设备码直连、6 级 P2P 瀑布流、链路徽章）、三端矩阵、M1~M4 路线图与团队分工 | 产品、项目经理、全员研发 |
| [01-工程架构_目录规范与构建打包方案.md](./docs/development/01-%E5%B7%A5%E7%A8%8B%E6%9E%B6%E6%9E%84_%E7%9B%AE%E5%BD%95%E8%A7%84%E8%8C%83%E4%B8%8E%E6%9E%84%E5%BB%BA%E6%89%93%E5%8C%85%E6%96%B9%E6%A1%88.md) | Monorepo 目录树、Rust Workspace 依赖图、`services/zb-signal` 容器化部署、三端工具链、防火墙放行规则与 CI/CD 流水线 | 架构师、构建/后端/客户端工程师 |
| [02-性能预算_测试方案与里程碑验收标准.md](./docs/development/02-%E6%80%A7%E8%83%BD%E9%A2%84%E7%AE%97_%E6%B5%8B%E8%AF%95%E6%96%B9%E6%A1%88%E4%B8%8E%E9%87%8C%E7%A8%8B%E7%A2%91%E9%AA%8C%E6%94%B6%E6%A0%87%E5%87%86.md) | 8ms / OWD+10ms 延迟预算、三端资源红线、软硬件测量台架、`tc netem` 弱网矩阵、NAT-T01~T10 跨网打洞回归矩阵与 M1~M4 Checklists | QA、性能与网络工程师 |

### 技术文档系列（[`docs/technical/`](./docs/technical/)）

| 文档 | 核心内容 | 适用角色 |
| :--- | :--- | :--- |
| [00-系统总体技术架构与低资源进程设计.md](./docs/technical/00-%E7%B3%BB%E7%BB%9F%E6%80%BB%E4%BD%93%E6%8A%80%E6%9C%AF%E6%9E%B6%E6%9E%84%E4%B8%8E%E4%BD%8E%E8%B5%84%E6%BA%90%E8%BF%9B%E7%A8%8B%E8%AE%BE%E8%AE%A1.md) | 分层架构、守护进程+按需 UI 双进程 IPC、45s 跨网保活零膨胀内存池、0fps 静止降频、`NetPathType`/`PathProfile` 与自愈状态机 | 架构师、Rust 核心引擎工程师 |
| [01-音视频采集_硬件编解码与零拷贝渲染管线.md](./docs/technical/01-%E9%9F%B3%E8%A7%86%E9%A2%91%E9%87%87%E9%9B%86_%E7%A1%AC%E4%BB%B6%E7%BC%96%E8%A7%A3%E7%A0%81%E4%B8%8E%E9%9B%B6%E6%8B%B7%E8%B4%9D%E6%B8%B2%E6%9F%93%E7%AE%A1%E7%BA%BF.md) | Win/Mac/Android 零拷贝全链路、`PathProfile::WanP2p` 上行瓶颈平滑与 LTR 长期参考帧恢复、GDR 与 Opus In-Band FEC 同步 | 音视频、图形与驱动工程师 |
| [02-超低延迟传输_P2P打洞直连与安全协议设计.md](./docs/technical/02-%E8%B6%85%E4%BD%8E%E5%BB%B6%E8%BF%9F%E4%BC%A0%E8%BE%93_P2P%E6%89%93%E6%B4%9E%E7%9B%B4%E8%BF%9E%E4%B8%8E%E5%AE%89%E5%85%A8%E5%8D%8F%E8%AE%AE%E8%AE%BE%E8%AE%A1.md) | mDNS/`47988`、6 级 P2P 打洞瀑布流（IPv6 针孔/UPnP/RFC 5780/NAT3+NAT4 步长与生日悖论/Relay 升级）、`47990` 五通道+`0xF1`、0-RTT 迁移、DPLPMTUD、SPAKE2/Noise_IK | 网络协议、后端与安全工程师 |
| [03-跨平台输入控制_游戏外设映射与系统级集成.md](./docs/technical/03-%E8%B7%A8%E5%B9%B3%E5%8F%B0%E8%BE%93%E5%85%A5%E6%8E%A7%E5%88%B6_%E6%B8%B8%E6%88%8F%E5%A4%96%E8%AE%BE%E6%98%A0%E5%B0%84%E4%B8%8E%E7%B3%BB%E7%BB%9F%E7%BA%A7%E9%9B%86%E6%88%90.md) | 0ms 硬件光标、FPS 相对位移、0-RTT 迁移 600ms 输入冻结、ViGEmBus 震动回传、Android 触控/HUD、30% 跨网传带宽收敛、Session 0/隐私屏/WoW 唤醒 | 输入、驱动与系统集成工程师 |
