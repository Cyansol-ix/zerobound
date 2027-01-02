# ZeroBound（零界远程）开发与技术文档总览

> **项目代号**：`ZeroBound`（中文名：**零界远程**；仓库与包前缀：`zerobound` / `zb-*`）  
> **当前版本与阶段**：已完成 M0~M4 基础架构闭环及 `V0.1.4` 全部 4 个波次（`V014-B1` ~ `V014-B4`）实机修复与核心特性落地，当前发布版本 **`V0.1.4`**（Phase 1 覆盖 **Windows**、**macOS**、**Android** 三大平台及轻量协调服务 `services/zb-signal`）。  
> **核心定位**：聚焦局域网超低延迟、非局域网优先 P2P 打洞直连与极致低系统资源占用。

## 1. 核心架构速览

ZeroBound 采用 **“Rust 核心 + 平台原生薄适配层 + Flutter UI + 轻量信令服务”** 混合架构，并围绕 **Three Zero Principles（三零设计原则）** 构建：

1. **Zero-Copy（全链路显存零拷贝）**：被控端常规桌面采集表面句柄（`ID3D11Texture2D` / `IOSurfaceRef`）直接送入硬件编码器，控制端实时视频主渲染硬件解码直接输出到系统底层交换链或合成器（`IDXGISwapChain3` / `CAMetalLayer` / `SurfaceView ANativeWindow`），全程不经过 CPU 像素回读与 UI 引擎纹理重采样（仅 Windows 切入 `Winlogon` / UAC 安全桌面且硬件 DDA 不可用时允许短暂兼容抓屏，切回普通桌面即刻恢复零拷贝）。
2. **Zero-Overhead（守护进程与按需 UI 分离）**：桌面端被控待机仅运行纯原生守护进程（`zb-service` / `zb-agent`），不加载 Flutter / WebView 运行时；维持 `45 s` 轻量信令心跳时待机内存锁定在 **<= 15 MB**；仅在打开主界面或发起主控时按需拉起 UI（Windows 为 `ZeroBound.exe`），关闭非拉流窗口 `<= 1000 ms` 退出释放 UI 内存。
3. **Zero-Friction（局域网直连 + 非局域网优先 P2P 打洞）**：
   - **局域网零配置发现**：mDNS（`_zerobound._udp.local.`）+ UDP `47988` 广播毫秒级发现直连；
   - **非局域网 6 级 P2P 优先建连瀑布流**：`Tier 0 LanDirect` -> `Tier 1 WanIpv6Direct`（公网 IPv6 SPI 状态防火墙针孔穿透）-> `Tier 2 WanPortMapDirect`（UPnP-IGD / NAT-PMP / PCP）-> `Tier 3 WanStunConeP2p`（RFC 5780 锥形 NAT `< 10 ms` 时间同步并发 `0xF1` 打洞）-> `Tier 4 WanSymmetricP2p`（NAT3+NAT4 端口步长预测 + 受控生日悖论 64 Socket vs 256 端口探测，`< 25 KB / <= 1.2 s`）-> `Tier 5 WanRelayFallback`（**可选配置**：启用中继时 `2000 ms` 超时自动切加密微中继兜底并每 `30 s` 后台静默 0-RTT 切回 P2P；未配置/禁用中继时直接返回明确的 P2P 失败原因与 NAT 诊断）；
   - **外设、无头与隐私生态**：SPAKE2 6 位 PIN / 扫码 / 9 位设备码配对、Noise_IK 1-RTT 会话协商、IDD / `CGVirtualDisplay` 无头虚拟屏、ViGEmBus 虚拟手柄震动回传、Android 可编程游戏虚拟按键 HUD，以及**被控端防窥模式**（支持不启用 / 关闭显示屏 / 隐私屏保 / 自定义隐私屏保，内置 5 秒心跳超时与 `Ctrl+Alt+Del` / 紧急热键硬看门狗）。

### 1.1 Phase 1 平台与服务角色矩阵

| 组件 / 平台 | 最低系统与架构要求 | Phase 1 角色 | 核心技术栈 | 扩展规划 |
| :--- | :--- | :--- | :--- | :--- |
| **Windows** | Win10 2004+ / Win11 (`x86_64`) | **Host（被控）+ Client（主控）** | DXGI DD / WGC、D3D11 + NVENC / AMF / Intel VPL、IDD 虚拟屏、DirectComposition、`IDXGISwapChain3`、WASAPI、`SendInput` + ViGEmBus、`zb-service.exe` (Session 0) + `zb-agent.exe` + `ZeroBound.exe` | `arm64` 原生支持 |
| **macOS** | macOS 13.0 Ventura+ (`arm64` + `x86_64` Universal) | **Host（被控）+ Client（主控）** | `ScreenCaptureKit` + `IOSurface`、`VideoToolbox`、`CAMetalLayer` (ProMotion 120Hz)、`CGVirtualDisplay`、`CGEvent`、`LaunchAgent` | HAL 独立虚拟音频隔离 |
| **Android** | Android 10 (API 29)+，推荐 Android 11+ (`arm64-v8a`) | **Client（仅主控）** | NDK `AMediaCodec` 异步低延迟、`SurfaceView` (`ANativeWindow` 直交 HWC)、`Oboe` (`AAudio`)、原生触控/手柄与 Flutter 透明 HUD（必要时 via Platform Channel 桥接 Kotlin/NDK） | Phase 2 扩展被控端（`MediaProjection`） |
| **`services/zb-signal`** | Linux (`x86_64`/`arm64`) 或边缘节点部署 | **轻量信令 + RFC 5780 STUN + 可选密文微中继** | 按部署形态维持轻量实现（TypeScript 边缘服务或 Rust `tokio`），单机 2C4G 支撑 10 万+ 待机设备（常规会话零媒体流经过） | 多地域边缘节点就近调度 |

### 1.2 仓库目录与网络通道

- **Rust 核心引擎（`crates/`）**：`zb-proto`（线协议）、`zb-crypto`（Ed25519 / SPAKE2 / Noise_IK / AEAD 原地加解密）、`zb-net`（局域网发现、6 级 P2P 打洞与 0-RTT 连接迁移、Pacing、自适应 XOR/RS FEC、GCC-lite 拥塞控制）、`zb-capture`、`zb-codec`、`zb-audio`、`zb-input`、`zb-transfer`、`zb-daemon`、`zb-ffi`（C ABI & `flutter_rust_bridge` v2）。
- **原生加速层与驱动（`native/`、`drivers/`）**：三端底层硬件管线与系统集成薄封装位于 `native/windows`、`native/macos`、`native/android`；Windows UMDF2 虚拟显示驱动位于 `drivers/windows-idd`。
- **跨端 UI 层（`apps/zb-ui`）**：基于 Flutter (Impeller) 构建主界面、透明控制悬浮层与移动端可编程游戏 HUD。
- **工程辅助（`services/`、`installers/`、`scripts/`）**：协调信令服务、三端安装包配置（NSIS/WiX/DMG/APK）与 SLA/构建校验脚本。
- **网络发现与单端口复用**：
  - 局域网发现：mDNS `_zerobound._udp.local.` + UDP 广播兜底端口 `47988`。
  - 媒体与控制会话：单端口 UDP `47990` 多路复用（`0x01` 视频分片、`0x02` Opus 双向音频流 [扬声器下行 + 麦克风上行]、`0x03` 实时输入与硬件光标、`0x04` 可靠控制与文件/剪贴板流、`0x05` 时钟同步/CGNAT 保活与遥测心跳、`0xF1` P2P 并发打洞探针）。

## 2. 核心 SLA 性能红线与目标规格

| 指标项 | 目标值 | 说明 |
| :--- | :--- | :--- |
| **局域网端到端管线延迟** | **<= 8.0 ms** | 1080p@60Hz / 144Hz（有线千兆 / Wi-Fi 6），含采集、硬编、传输加解密、硬解与渲染提交 |
| **跨网 P2P 端到端延迟** | **<= 物理 OWD + 10.0 ms** | `PathProfile::WanP2p` 模式下含弹性抖动缓冲（`2~15 ms`）与编解码渲染附加开销 |
| **非局域网 P2P 直连率** | **>= 88%** | IPv6 + 锥形 NAT 100%，NAT3+NAT4 进阶打洞（步长预测 + 生日悖论）`>= 65%` |
| **P2P 打洞建连耗时** | **P50 <= 600 ms / P95 <= 1800 ms** | `2000 ms` 未连通触发可选密文微中继（每 `30 s` 后台静默升级回 P2P），未配置中继时返回明确诊断 |
| **Wi-Fi <-> 5G 迁移** | **0-RTT 无缝迁移（卡顿 <= 150 ms）** | 依托 `SessionID (4B)` + AEAD 校验实现不断流、不误释放输入键位 |
| **硬件光标感知延迟** | **0 ms 体感延迟** | 形状缓存哈希同步 + 控制端本地系统光标层渲染 |
| **极限画质规格** | **4K@144Hz / 1080p@240Hz** | 支持办公锐利文字模式（可选 YUV444）与游戏高刷动态模式（Multi-Slice + 微秒级 UDP Pacing + VRR / ProMotion / `ALLOW_TEARING` + 按需 IDR / LTR） |
| **被控端待机占用** | **RAM <= 15 MB / CPU < 0.1%** | 仅原生后台守护进程运行（含 `45 s` 轻量信令保活），无 UI 引擎常驻 |
| **被控端推流占用** | **RAM <= 55 MB / CPU <= 2% / 3D GPU <= 3%** | 1080p@60fps 硬件编码场景（不含独立媒体编码引擎 VPU） |
| **控制端拉流占用** | **桌面 RAM <= 90 MB / Android <= 110 MB / CPU <= 3%** | 1080p@60fps 硬解直出渲染场景 |

## 3. 快速校验与开发说明

Rust 工具链版本以根目录 `rust-toolchain.toml` 为唯一事实源；提交前建议执行以下本地门禁校验：

```bash
# 1. 校验公共契约锁与依赖隔离
shasum -a 256 -c .contract-lock.sha256
! cargo tree -p zb-daemon | grep -q zb-ffi

# 2. Rust 全工作区测试与零警告检查
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 3. Flutter UI 静态分析
cd apps/zb-ui && flutter analyze
```

> 协作与 AI 编码规范见 [AGENTS.md](https://www.google.com/search?q=.%2FAGENTS.md)；历史里程碑归档与 `V0.1.4` 实机修复波次见 [TASK\_GRAPH.md](https://www.google.com/search?q=.%2FTASK_GRAPH.md)。

## 4. 文档目录导航

### 开发文档系列（[docs/development/](https://www.google.com/search?q=.%2Fdocs%2Fdevelopment%2F)）

| 文档 | 核心内容 | 适用角色 |
| :--- | :--- | :--- |
| [00-开发总纲与产品需求规格(PRD).md](https://www.google.com/search?q=.%2Fdocs%2Fdevelopment%2F00-%25E5%25BC%2580%25E5%258F%2591%25E6%2580%25BB%25E7%25BA%25B2%25E4%25B8%258E%25E4%25BA%25A7%25E5%2593%2581%25E9%259C%2580%25E6%25B1%2582%25E8%25A7%2584%25E6%25A0%25BC%28PRD%29.md) | 对标 UU 远程核心功能（含跨网 9 位设备码直连、6 级 P2P 瀑布流、链路徽章）、三端矩阵、M1~M4 路线图与团队分工 | 产品、项目经理、全员研发 |
| [01-工程架构\_目录规范与构建打包方案.md](https://www.google.com/search?q=.%2Fdocs%2Fdevelopment%2F01-%25E5%25B7%25A5%25E7%25A8%258B%25E6%259E%25B6%25E6%259E%2584_%25E7%259B%25AE%25E5%25BD%2595%25E8%25A7%2584%25E8%258C%2583%25E4%25B8%258E%25E6%259E%2584%25E5%25BB%25BA%25E6%2589%2593%25E5%258C%2585%25E6%2596%25B9%25E6%25A1%2588.md) | Monorepo 目录树、Rust Workspace 依赖图、`services/zb-signal` 部署、三端工具链、防火墙放行规则与 CI/CD 流水线 | 架构师、构建/后端/客户端工程师 |
| [02-性能预算\_测试方案与里程碑验收标准.md](https://www.google.com/search?q=.%2Fdocs%2Fdevelopment%2F02-%25E6%2580%25A7%25E8%2583%25BD%25E9%25A2%2584%25E7%25AE%2597_%25E6%25B5%258B%25E8%25AF%2595%25E6%2596%25B9%25E6%25A1%2588%25E4%25B8%258E%25E9%2587%258C%25E7%25A8%258B%25E7%25A2%2591%25E9%25AA%258C%25E6%2594%25B6%25E6%25A0%2587%25E5%2587%2586.md) | 8ms / OWD+10ms 延迟预算、三端资源红线、软硬件测量台架、`tc netem` 弱网矩阵、NAT-T01~T10 跨网打洞回归矩阵与 M1~M4 Checklists | QA、性能与网络工程师 |

### 技术文档系列（[docs/technical/](https://www.google.com/search?q=.%2Fdocs%2Ftechnical%2F)）

| 文档 | 核心内容 | 适用角色 |
| :--- | :--- | :--- |
| [00-系统总体技术架构与低资源进程设计.md](https://www.google.com/search?q=.%2Fdocs%2Ftechnical%2F00-%25E7%25B3%25BB%25E7%25BB%259F%25E6%2580%25BB%25E4%25BD%2593%25E6%258A%2580%25E6%259C%25AF%25E6%259E%25B6%25E6%259E%2584%25E4%25B8%258E%25E4%25BD%258E%25E8%25B5%2584%25E6%25BA%2590%25E8%25BF%259B%25E7%25A8%258B%25E8%25AE%25BE%25E8%25AE%25A1.md) | 分层架构、守护进程+按需 UI 双进程 IPC、45s 跨网保活零膨胀内存池、0fps 静止降频、`NetPathType`/`PathProfile` 与自愈状态机 | 架构师、Rust 核心引擎工程师 |
| [01-音视频采集\_硬件编解码与零拷贝渲染管线.md](https://www.google.com/search?q=.%2Fdocs%2Ftechnical%2F01-%25E9%259F%25B3%25E8%25A7%2586%25E9%25A2%2591%25E9%2587%2587%25E9%259B%2586_%25E7%25A1%25AC%25E4%25BB%25B6%25E7%25BC%2596%25E8%25A7%25A3%25E7%25A0%2581%25E4%25B8%258E%25E9%259B%25B6%25E6%258B%25B7%25E8%25B4%259D%25E6%25B8%25B2%25E6%259F%2593%25E7%25AE%25A1%25E7%25BA%25BF.md) | Win/Mac/Android 零拷贝全链路、`PathProfile::WanP2p` 上行瓶颈平滑与 LTR 长期参考帧恢复、GDR 与 Opus In-Band FEC 同步 | 音视频、图形与驱动工程师 |
| [02-超低延迟传输\_P2P打洞直连与安全协议设计.md](https://www.google.com/search?q=.%2Fdocs%2Ftechnical%2F02-%25E8%25B6%2585%25E4%25BD%258E%25E5%25BB%25B6%25E8%25BF%259F%25E4%25BC%25A0%25E8%25BE%2593_P2P%25E6%2589%2593%25E6%25B4%259E%25E7%259B%25B4%25E8%25BF%259E%25E4%25B8%258E%25E5%25AE%2589%25E5%2585%25A8%25E5%258D%258F%25E8%25AE%25AE%25E8%25AE%25BE%25E8%25AE%25A1.md) | mDNS/`47988`、6 级 P2P 打洞瀑布流（IPv6 针孔/UPnP/RFC 5780/NAT3+NAT4 步长与生日悖论/可选 Relay 升级）、`47990` 五通道+`0xF1`、0-RTT 迁移、DPLPMTUD、SPAKE2/Noise_IK | 网络协议、后端与安全工程师 |
| [03-跨平台输入控制\_游戏外设映射与系统级集成.md](https://www.google.com/search?q=.%2Fdocs%2Ftechnical%2F03-%25E8%25B7%25A8%25E5%25B9%25B3%25E5%258F%25B0%25E8%25BE%2593%25E5%2585%25A5%25E6%258E%25A7%25E5%2588%25B6_%25E6%25B8%25B8%25E6%2588%258F%25E5%25A4%2596%25E8%25AE%25BE%25E6%2598%25A0%25E5%25B0%2584%25E4%25B8%258E%25E7%25B3%25BB%25E7%25BB%259F%25E7%25BA%25A7%25E9%259B%2586%25E6%2588%2590.md) | 0ms 硬件光标、FPS 相对位移、0-RTT 迁移 600ms 输入冻结、ViGEmBus 震动回传、Android 触控/HUD、30% 跨网传带宽收敛、Session 0/隐私屏/WoW 唤醒 | 输入、驱动与系统集成工程师 |
