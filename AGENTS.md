# AGENTS.md — ZeroBound（零界远程）全局工程宪章与子 Agent 行为准则

> **适用范围**：主控技术负责人（Orchestrator Agent）、所有编码子 Agent（Coder Subagents）及只读审查子 Agent（Reviewer Subagents）。  
> **基线依据**：`README.md`、`docs/development/00-开发总纲与产品需求规格(PRD).md`、`docs/development/01-工程架构_目录规范与构建打包方案.md`、`docs/development/02-性能预算_测试方案与里程碑验收标准.md`、`docs/technical/00-系统总体技术架构与低资源进程设计.md`。  
> **最高原则**：任何代码不得突破本文件的性能红线、零拷贝约束、双进程隔离边界、混合语言分层边界与严禁技术降级禁令；所有修改必须聚焦当前任务，严禁无关全仓重构。

## 1. 项目标识、混合语言边界与三零核心架构原则

### 1.1 统一命名与平台标识
| 维度 | 规范定义 |
| :--- | :--- |
| **产品名称 / 仓库前缀** | **ZeroBound（零界远程）**；统一前缀 `zerobound` / `zb-*` |
| **Windows 进程与服务** | 系统服务 `ZeroBoundService`（`zb-service.exe`, Session 0）；用户代理 `zb-agent.exe`；按需 UI `ZeroBound.exe` |
| **macOS Bundle ID** | `com.zerobound.app` / `com.zerobound.agent` / `com.zerobound.daemon`（Universal Binary: `arm64` + `x86_64`） |
| **Android 包名** | `com.zerobound.client`（`arm64-v8a`，API 29+ 起步，推荐 API 30+） |
| **协调服务** | `services/zb-signal`（保持轻量边缘/信令实现，当前 TypeScript 或 Rust `tokio` 按部署形态维持最小依赖，支持双端口 RFC 5780 STUN + 可选密文微中继） |
| **Rust 工具链版本** | 以根目录 `rust-toolchain.toml` 与 `Cargo.toml` 的 `rust-version` 为唯一单一事实源（Single Source of Truth），严禁子 Agent 擅自升降级工具链版本 |

### 1.2 混合语言分层与代码归属边界（Anti-Over-Rewrite 原则）
保持当前 **“Rust 核心 + 平台原生薄适配层 + Flutter UI + 轻量信令服务”** 混合架构，**严禁为了追求“全 Rust”而重写 UI 层、OS 驱动或轻量信令服务**；各目录职责边界如下：

1. **`crates/`（Rust 核心层 — 唯一业务逻辑中心）**：
   - 统一承载 P2P 传输、协议状态机、音视频管线与发包 Pacing、拥塞控制（GCC-lite）、设备在线与平台类型识别、以及**跨平台键位与修饰键映射表**（如 macOS → Windows 功能键、方向键与组合快捷键映射），做到核心逻辑修一次全端生效。
2. **`native/` 与 `drivers/`（C++ / Swift / Objective-C++ — 最薄系统胶水层）**：
   - 仅负责 OS 底层系统能力：Windows IDD 虚拟显示器驱动（`drivers/windows-idd`）、Windows Session 0 / UAC 安全桌面采集、虚拟麦克风驱动、硬解码 Surface / `CVPixelBuffer` 绑定及原生事件注入，**严禁混入跨平台业务判断**。
3. **`apps/zb-ui`（Flutter / Dart — 跨端交互层，允许局部桥接原生）**：
   - 专注跨端高颜值界面与交互（桌面/移动端差异化配置、毛玻璃底栏、自定义游戏虚拟 HUD）。
   - 遇到 Flutter 在移动端的边界痛点（如 Android 硬解 `SurfaceView` 黑屏、中文 IME 组合输入）时，通过 **Platform Channel 局部下沉至 Android 原生（Kotlin / NDK）**解决，禁止推翻整套 UI 技术栈。
4. **`services/`（轻量服务端）**：
   - 信令与边缘服务维持现有轻量技术栈与快速迭代能力，不做无用户体感收益的语言重写。

### 1.3 Zero-Copy（全链路显存零拷贝铁律）
1. **被控端（Host）零 CPU 回读采集与编码**：
   - Windows：常规桌面下由 DXGI Desktop Duplication（WGC 兜底）输出 `ID3D11Texture2D*` / NT Shared Handle，经 GPU Compute Shader 转换 NV12/P010 后直通 NVENC / AMF / Intel oneVPL / MediaFoundation，全程**禁止 `D3D11_MAP_READ` 或 `glReadPixels` CPU 回读**。
   - **Windows 安全桌面兼容豁免**：Session 0 服务（`ZeroBoundService`）须完整支持 `Winlogon` / UAC 提权及锁屏安全桌面切换，不得在特定系统弹窗出现时黑屏或冻结；**仅在切入安全桌面且硬件 DDA 不可用时，允许在安全桌面存活期间临时降级至兼容抓屏路径，切回普通桌面后必须立即恢复零拷贝主链路**。
   - macOS：`ScreenCaptureKit` 直接输出 `CVPixelBufferRef`（底层 `IOSurfaceRef`）与同步音频回调，零拷贝送入 `VideoToolbox`（Apple Media Engine DMA 直读）。
2. **控制端（Client）原生交换链直交系统合成器**：
   - Windows：`ID3D11VideoDecoder` -> `IDXGISwapChain1/3`（强制 `FLIP_DISCARD | ALLOW_TEARING`，`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT` 且 `MaximumFrameLatency = 1`）绑定至 `DirectComposition` 底层 Visual。
   - macOS：`VTDecompressionSession` -> `CVPixelBufferRef` (`IOSurfaceRef`) -> `CVMetalTextureCacheCreateTextureFromImage` -> `CAMetalLayer`（`presentsWithTransaction = NO`，`displaySyncEnabled = YES` 适配 ProMotion 120Hz）；必须确保 `CVPixelBufferPool` 及时回收且无渲染锁竞争。
   - Android：NDK `AMediaCodec`（`KEY_LOW_LATENCY = 1` 异步模式）直接输出至底层全屏 `SurfaceView` 的 `ANativeWindow`，由 SurfaceFlinger / HWC 硬件叠加，并正确处理前后台/Surface 生命周期重建与首帧 IDR 请求，杜绝连接黑屏。
3. **UI 透明叠加边界**：
   - `apps/zb-ui`（Flutter Impeller）仅作**透明背景悬浮控制层与游戏 HUD（`alpha = 0`）**叠加于原生视频视图之上。
   - **实时视频流主渲染链路绝对禁止**使用 Flutter `FlutterTexture`（`PixelBuffer`）或 Android `AndroidView`（`VirtualDisplay` / `TextureView`）承载视频帧（设备列表静态缩略图或离线截图不受此限）。

### 1.4 Zero-Overhead（守护进程与按需 UI 物理隔离铁律）
> **作用域说明**：本节待机资源（`<= 15 MB`、`1~2` 线程、零堆分配与禁用动态 JSON）约束**仅适用于被控端守护进程 `crates/zb-daemon`（`zb-service` / `zb-agent`）**，不适用于 `apps/zb-ui` 本地配置读取或 `services/zb-signal` 的非热路径管理接口。

1. **依赖隔离铁律**：`crates/zb-daemon`（编译为 `zb-service` 与 `zb-agent`）**严禁直接或间接依赖 `zb-ffi`、Flutter、Dart VM、Skia/Impeller 或 WebView**。
2. **待机单线程事件循环与零膨胀设计**：
   - 待机态所有 I/O（mDNS / UDP `47988` / UDP `47990` / 本地 IPC / 对接 `services/zb-signal` 的 `45s` 长连接心跳）挂载于同一个 OS 原生事件循环（Windows IOCP / macOS `kqueue`），待机线程数锁死 **`1~2` 个**。
   - `services/zb-signal` 心跳严格对齐 **`45s` 周期**（`16 B` 帧），使用省电合并定时器（Windows `SetWaitableTimer` ±2s / macOS `dispatch_source_set_timer` Leeway 2s）；UPnP/NAT-PMP/PCP 仅在网络接口变更或租期达到 75% 时异步刷新，严禁待机周期扫描。
   - 待机信令收发固定复用 **`8 KiB` 静态环形缓冲区**（定长二进制信令帧，禁用动态 JSON 树，待机态零堆分配）。
3. **按需加载与即时回收**：
   - Windows 重型图形与编解码 DLL（`d3d11.dll`、`dxgi.dll`、`nvEncodeAPI64.dll`、`amfrt64.dll`）强制配置 `/DELAYLOAD`，待机期不映射进地址空间；64-Socket 打洞池与 6MB Arena Slab 仅在收到 `SESSION_PUNCH_INVITE` / 建连时按需分配，退回待机 5 秒后 `VirtualFree` / `munmap` 归还 OS 并调用 `SetProcessWorkingSetSizeEx` 收缩工作集回落至 **`<= 15 MB`**。
   - 桌面端 `ZeroBound.exe` / macOS UI 仅在打开主界面或发起主控时拉起；非主动拉流状态下关闭窗口必须在 **`1000 ms` 内主动 `exit(0)`** 彻底释放全部 UI/GPU 内存。
4. **本地二进制 IPC 契约**：
   - Windows Named Pipe：`\\.\pipe\zerobound-ipc-v1`（`zb-service` <-> `zb-agent` 使用 `\\.\pipe\zerobound-svc-v1`），DACL 仅允许 `CurrentUser SID` 与 `NT AUTHORITY\SYSTEM`，校验对端 PID 与数字签名。
   - macOS UDS：`$TMPDIR/zb-agent-<uid>.sock`（权限 `0600`，`LOCAL_PEERPID` + `SecCodeCopyGuestWithAttributes` TeamID 校验）。
   - 帧格式强制采用 **16 字节定长小端序 `ZbIpcHeader`（magic `0x5A42`, version `0x01`, payload 上限 `1 MiB`）**。

### 1.5 Zero-Friction（单端口复用与 6 级 P2P 优先瀑布流）
1. **服务发现**：mDNS（`_zerobound._udp.local.`）+ UDP `47988` 广播兜底（`0~400ms` 无 mDNS 响应即并发广播），发现 `< 500 ms`，点击连接到首帧上屏 `<= 350 ms`。
2. **单端口 UDP `47990` 多路复用**（占用时按 `47990..48010` 顺延协商）：
   - 全程携带 4 字节 `SessionID` 支持 Wi-Fi <-> 5G **0-RTT 地址迁移**。
   - 首字节逻辑通道常量：`0x01` 视频流、`0x02` Opus 双向音频流（扬声器下行 + 麦克风上行）、`0x03` 输入与硬件光标、`0x04` 可靠控制与文件/剪贴板流、`0x05` 时钟同步（PTP-lite）/CGNAT 保活/遥测心跳、`0xF1` P2P 并发打洞与迁移探针。
3. **6 级建连瀑布流（Tier 0 ~ Tier 5）**：
   - `Tier 0 LanDirect`：同子网 mDNS / `47988` 直连（`<= 8.0 ms`）。
   - `Tier 1 WanIpv6Direct`：全局公网 IPv6 + SPI 防火墙双向 `0xF1` 针孔穿透。
   - `Tier 2 WanPortMapDirect`：异步 `UPnP-IGD` / `NAT-PMP` / `PCP` 外部端口映射直连。
   - `Tier 3 WanStunConeP2p`：`services/zb-signal` 双端口 RFC 5780 STUN 测定拓扑 + `< 10 ms` 时间同步并发 `0xF1` 打洞。
   - `Tier 4 WanSymmetricP2p`：NAT3+NAT4 端口步长预测 + 受控生日悖论（**`64` 本地 Socket 并发探测 `256` 端口，总流量 `< 25 KB`，总耗时 `<= 1.2 s`**，结束立即回收 63 个临时 Socket）。
   - `Tier 5 WanRelayFallback`（可选配置）：当配置并启用了中继节点时，累计 **`2000 ms`** 未成直连立即切入端到端密文盲转微中继（不阻塞用户操作），并启动每 **`30 s`** 一次及网络切换触发的后台静默 P2P 升级器（0-RTT 切回直连）；**当未配置中继地址或显式禁用中继时，超时后直接返回明确的 P2P 建连失败原因与 NAT 类型诊断，严禁伪造或硬编码假中继连接**。

## 2. 量化性能预算与 SLA 硬红线

### 2.1 端到端管线延迟预算（单位：ms）
| 环节 | 1080p@60Hz 有线 (目标 / P50 / P99) | 1080p@144Hz Wi-Fi 6 (目标 / P50 / P99) | 4K@144Hz 有线 (目标 / P50 / P99) |
| :--- | :---: | :---: | :---: |
| `T_cap`（采集与色域就绪） | `0.5 / 0.6 / 1.1` | `0.4 / 0.5 / 0.9` | `0.7 / 0.9 / 1.6` |
| `T_enc`（硬件编码：0 B-frame + 4 Slices + Intra-Refresh） | `1.5 / 1.8 / 2.6` | `1.3 / 1.6 / 2.3` | `2.6 / 3.1 / 4.5` |
| `T_pkt`（Arena 分片 + FEC + 原地 AEAD） | `0.15 / 0.2 / 0.4` | `0.15 / 0.2 / 0.4` | `0.3 / 0.4 / 0.8` |
| `T_net`（UDP `47990` Pacing 传输） | `0.4 / 0.5 / 1.0` | `1.2 / 1.6 / 3.2` | `0.6 / 0.8 / 1.5` |
| `T_depkt`（原地解密 + SPSC + Slice 重组） | `0.2 / 0.25 / 0.5` | `0.2 / 0.3 / 0.7` | `0.4 / 0.5 / 1.1` |
| `T_dec`（硬件解码，队列深度 `<= 1`） | `1.4 / 1.7 / 2.5` | `1.2 / 1.5 / 2.2` | `2.2 / 2.6 / 3.8` |
| `T_ren`（硬件交换链提交上屏） | `0.5 / 0.6 / 1.0` | `0.4 / 0.5 / 0.9` | `0.7 / 0.9 / 1.5` |
| **端到端管线合计 (`T_pipeline`)** | **`4.65 / 5.4 / 7.8`** | **`4.85 / 6.0 / 8.0`** | **`7.5 / 8.8 / 12.2`** |

### 2.2 跨网 P2P、输入、双向音频与高刷稳定性预算
- **跨网 P2P 端到端延迟**：**`<= 物理 OWD + 10.0 ms`**（`PathProfile::WanP2p` 弹性缓冲 `2~15 ms`，稳态 `<= 3.5 ms`，启用视频 LTR 长期参考帧 + Opus In-Band FEC + `15 s` CGNAT 保活）。
- **跨网 P2P 直连率与建连耗时**：综合直连率 **`>= 88%`**（IPv6 + Cone NAT `100%`；NAT3+NAT4 `>= 65%`）；建连耗时 **`P50 <= 600 ms / P95 <= 1800 ms`**（`2000 ms` 触发中继或诊断回退）。
- **Wi-Fi <-> 5G 迁移**：0-RTT 迁移恢复 **`<= 50 ms`**（端到端画面卡顿红线 `<= 150 ms`）。
- **高刷无规律卡顿红线**：120Hz/144Hz 持续动态画面下，**严禁出现因固定短周期大 IDR 无 Pacing 突发、GCC-lite 探测震荡或解码/纹理队列堆积引发的周期性画面停顿**；大帧分片必须执行微秒级 UDP Pacing，优先使用按需 IDR + Intra-Refresh。
- **光标与跨平台输入**：本地硬件光标感知延迟 **`0.0 ms`**；`0x03` 输入上行到达被控端 `<= 1.2 ms`（有线）/ `<= 2.5 ms`（Wi-Fi 6）；物理/虚拟手柄直通延迟 `<= 2.5 ms`；macOS → Windows 必须完整支持 `F1–F12`、方向键、`Esc`/`Delete`/`Win` 及所有修饰键组合快捷键；Android 必须支持中文 IME 组合输入（`commitText` / Unicode 透传）。
- **双向音画同步**：Opus `48 kHz` `2.5ms / 5ms / 10ms` 帧；局域网音频延迟 **`<= 18 ms`**，`|A-V|` 同步漂移 **`<= 15 ms`**（`15 ms` 内微调重采样 `±0.5%`，超 `60 ms` 直接丢弃追帧）；**麦克风上行采集、编码传输与被控端虚拟麦克风注入须与下行扬声器独立验证可用**。
- **0fps 智能降频**：连续 `180~200 ms`（至少 3 帧间隔）无脏矩形且无光标移动进入 `Idle0Fps`，保持编码器句柄不销毁、GPU/VPU 占用降至 **`0%`**，任意变化 **`< 0.5~1.0 ms`** 瞬时唤醒输出 P 帧（超过 `5000 ms` 静默按需发 1 帧 Skip/P 帧刷新 DPB）。

### 2.3 内存、CPU、体积与稳定性红线
| 状态 / 产物 | RAM / 体积红线 | CPU / GPU / 其他红线 |
| :--- | :--- | :--- |
| **Host 待机（Win `zb-service+zb-agent` / Mac `zb-agent`）** | **RAM `<= 15 MB`** | **CPU `< 0.1%`**，`< 3 wakeups/s`，3D GPU/Encode `0%` |
| **Host 1080p@60fps 推流** | **RAM `<= 55 MB`** | **CPU `<= 2.0%`**，**3D GPU `<= 3.0%`** |
| **Host 4K@144fps 推流** | **RAM `<= 85 MB`**（Mac `<= 80 MB`） | **CPU `<= 4.5%`**，**3D GPU `<= 5.0%`** |
| **Client 1080p 拉流** | 桌面 **RAM `<= 90 MB`** / Android **PSS `<= 110 MB`** | **CPU `<= 3.0%`**，UI 关闭 `<= 1s` 回落 `<= 15 MB` |
| **安装包与服务端镜像** | Win `<= 28 MB`（含驱动 `<= 45 MB`）；Mac DMG `<= 35~55 MB`；Android APK `<= 24~25 MB`；`zb-signal` Docker `<= 18~20 MB` | `zb-signal` 单机 2C4G 支撑 **10 万+** 待机连接（RAM `< 400 MB`） |
| **72 小时稳定性烤机** | Working Set 线性增长斜率 **`<= 0.2 MB/h`**（72h `< 15 MB`） | Kernel/GDI/USER Handles 泄漏 `= 0`，Crash `= 0` |

## 3. 内存模型、原地加解密与四级线程域

1. **Arena Slab 预分配池**：
   - `PacketSlot` 固定 **`1536` 字节**：`[0..64)` Headroom + `[64..1472)` 载荷区（最大 **`1408` 字节**，杜绝 1500B MTU IP 分片）+ `[1472..1488)` 16B AEAD Tag + `[1488..1536)` 48B Meta。
   - 会话启动时通过 `VirtualAlloc` / `mmap` 一次性分配 **`4096` 个 Slot（`6.0 MB`）**；空闲索引栈采用无锁 O(1) 归还（`< 20 ns`）；发送池与接收池隔离。
   - **热路径零堆分配铁律**：`zb-proto` / `zb-crypto` / `zb-net` 推流热路径及 `zb-daemon` 待机信令心跳循环**动态堆分配次数强制 `= 0`**（`dhat` 实测门禁）。
2. **无锁 SPSC 环形队列**：
   - 跨线程边界统一使用 `SpscRingBuffer<T, const N: usize>`，`head` 与 `tail` 索引各自 `#[repr(align(64))]` 独占缓存行消除伪共享，仅用 `Ordering::Acquire` / `Ordering::Release`，禁止热路径 `Mutex` 或动态扩容。
3. **原地 AEAD 加解密（In-place Crypto）**：
   - 发送端在 `+64B` 载荷区原地执行 `ChaCha20-Poly1305` / `AES-GCM` 加密并将 16B Tag 写入 `+64B+N`，前向回填复用头后直发 `sendto()`；接收端 `recvfrom()` 直读入 `+48B` 原地校验解密，**零中间 Buffer 拷贝**。
4. **4 级线程优先级域**：
   - **T1（输入与光标实时线程）**：Win `THREAD_PRIORITY_TIME_CRITICAL` + MMCSS `"Games"`；Mac `QOS_CLASS_USER_INTERACTIVE` + Mach Time Constraint；Android `URGENT_DISPLAY (-8)` 绑大核。
   - **T2（采集与硬编解码线程）**：Win `THREAD_PRIORITY_HIGHEST` + `SetThreadSelectedCpuSets` 优先绑定 Intel Hybrid P-Core（禁止漂移到 E-Core）；Mac 高优串行 `DispatchQueue`；Android `AMediaCodec` 异步线程 `URGENT_DISPLAY`。
   - **T3（网络收发与 Pacing 线程）**：单线程非阻塞事件循环 + `SO_RCVBUF`/`SO_SNDBUF >= 4MB` + DSCP `EF`/`CS4` + 微秒高精度 Pacing。
   - **T4（控制 / 音频 / 文件 / IPC 线程）**：Tokio 轻量运行时（Worker 限制 **`<= 2` 线程**），处理 `0x04` 可靠传输、文件限速与 `0x05` 遥测。

## 4. 严禁技术降级与一票否决清单（Coder 红线 & Reviewer 门禁）

任何代码出现以下任意一条，**Reviewer 子 Agent 必须直接判为 `REJECT`**：

1. **严禁软化零拷贝主链路**：常规桌面与实时视频流主渲染链路禁止使用 CPU 像素拷贝、`FlutterTexture`、`AndroidView`（`TextureView` / `VirtualDisplay`）替代原生 GPU 句柄与底层硬件合成层。**仅允许两类显式豁免**：（a）全部硬件编码器均初始化失败时的末级 `CpuFallback`（分辨率封顶 `1080p`、FPS 封顶 `30`、线程 `<= 4` 核）；（b）Windows 切入 `Winlogon` / UAC 安全桌面且硬件 DDA 不可用时的临时兼容抓屏（切回普通桌面须立即恢复零拷贝）。
2. **严禁降级编解码低延迟配置与 Pacing**：禁止启用 B 帧（必须 `zero_reorder_delay = true` / `max_b_frames = 0`）；禁止移除 Multi-Slice / Intra-Refresh / WAN LTR 支持；解码端禁止积压缓存多帧（`Decode-to-Present` 队列深度 `<= 1`）；禁止绕过 UDP Pacing 直接突发发送超大关键帧。
3. **严禁弱化或 Mock 密码学与安全校验**：禁止以明文、XOR、硬编码密钥或跳过签名验签替代 `Ed25519` / `X25519` / `SPAKE2` / `Noise_IK` / 原地 AEAD；`services/zb-signal` 微中继严禁拥有解密密钥或尝试解密载荷；本地 IPC 严禁退化为 JSON 文本协议或缺失权限/对端签名校验。
4. **严禁阉割 P2P 瀑布流与 0-RTT 迁移**：禁止跳过 Tier 1~4 直接回退 Relay；Tier 4 对称打洞严禁突破 `64 Socket` / `256 端口` / `< 25 KB` / `<= 1.2s` 预算或遗漏立即回收临时 Socket；禁止缺失 4B `SessionID` 0-RTT 迁移及（启用中继时的）每 `30s` 后台静默升级逻辑；未配置中继时禁止伪造假中继。
5. **严禁缺失物理安全、状态回滚与多端 UI 角色边界**：
   - 隐私屏必须具备 **5 秒心跳超时 / `Ctrl+Alt+Del` 硬看门狗**（**`<= 0.5s` 内强制关闭隐私屏并恢复物理显示器与本地输入**）；
   - 输入注入必须具备 **`300 ms` 失焦/断连超时 `release_all_keys()` 防卡键**；
   - 会话结束必须回滚虚拟屏与原分辨率快照，并动态拔除临时 `ViGEmBus` 虚拟手柄；
   - 文件传输必须清洗跨平台非法字符并严格拦截 `../` 路径穿越；剪贴板必须带 `ClipboardSeq` 防环去重与默认 `32 MB` 图片上限；
   - UI 必须按平台严格区分能力：不可被控的移动端禁止展示“连接/被控”按钮及电脑端专属设置项（自启动、防休眠等）；设备图标必须与真实 OS 严格匹配；移动端底栏选中态必须单选互斥（禁双色块）；引入外部开源 UI/材质方案（如毛玻璃效果）前必须核查并确认开源协议兼容。
6. **严禁破坏双进程与 Crate 依赖拓扑**：`zb-daemon` 依赖树绝对禁止引入 `zb-ffi` 或 UI 库；`zb-proto` 必须保持 `no_std`（可选 `alloc`）兼容；全局 `Cargo.toml` 禁止引入无端重型依赖破坏 `15 MB` 待机目标。
7. **严禁遗留占位、假实现或跨平台编译警告**：禁止代码中存在 `TODO`、`FIXME`、`HACK`、`todo!()`、`unimplemented!()`、空函数体或直接返回假成功 `Ok(())` 绕过逻辑（仅针对非当前宿主机 OS 的显式 `#[cfg(not(target_os = ...))]` 边界返回明确 `MediaError::Platform` / `UnsupportedPlatform` 除外）；**所有平台专属 `use` 导入、常量与函数必须严格配对 `#[cfg(target_os = ...)]`**，确保 Linux CI 下 `cargo clippy --all-targets -- -D warnings` 零警告通过。
8. **严禁越界修改、无关重构或擅自篡改锁定契约**：子 Agent 仅可写入当前任务指定的范围，**严禁顺手重构与当前任务无关的文件或架构**；默认禁止修改 Milestone 0 锁定的契约文件（每次验收必须通过 `shasum -a 256 -c .contract-lock.sha256`）— 若确因修复 CI 编译错误或经批准的契约演进必须改动契约文件，须先向用户说明并获得明确批准后再同步重算 `.contract-lock.sha256`；所有 `unsafe` 代码必须附带精确 `// SAFETY:` 不变量注释。

## 5. 子 Agent 调度、双工作模式与独立审查门禁规程

1. **小批次聚焦与额度保护原则**：
   - 复杂修复/迭代必须按模块拆分为**小批次（每批 3–5 个聚焦问题）**独立执行、验证与提交，严禁在单轮会话中一次性塞入过多跨模块任务导致上下文膨胀或中途额度耗尽。
   - 每次改动前先检查 `git status` 确保工作区干净；改动仅限目标文件，不做附带式风格重排或无关重构。
2. **双工作模式与精准上下文投喂**：
   - **里程碑开发模式**（按 `TASK_GRAPH.md` 推进大里程碑时）：仅传递 4 项输入——本文件 `AGENTS.md`、`TASK_GRAPH.md` 当前单个 Task 条目（含 `独占写入目录` 与 `验收命令`）、相关锁定契约文件、以及**唯一绑定的 1 份子系统技术文档**（音视频 -> `docs/technical/01-*.md`；网络与安全 -> `docs/technical/02-*.md`；输入与系统集成 -> `docs/technical/03-*.md`）。
   - **日常 Bugfix / 小版本维护模式**（如 `V0.1.x` 实机问题修复）：直接以本文件 `AGENTS.md` + 用户提供的当批 Bug 清单 + 目标模块相关文件为输入，**无需强制读改 `TASK_GRAPH.md`**，减少无效上下文消耗。
3. **两级强制验证门禁**：
   - **门禁 A（自动化校验）**：执行契约 SHA256 校验 + 构建 + 单元测试 + `cargo clippy --all-targets -- -D warnings`（重点核查跨平台 `#[cfg(...)]` 导入无警告）+ DHAT 热路径零分配门禁；全部通过后方可进入门禁 B。
   - **门禁 B（只读 Reviewer 独立核查）**：派发只读 Subagent 审查本次 Diff（禁止与编码同上下文混用），逐条对照 `AGENTS.md` 第 4 节一票否决清单与 `docs/development/02-性能预算_测试方案与里程碑验收标准.md`。
   - **自动退回与熔断机制**：Reviewer 返回 `REJECT` 时，将具体文件路径、行号与违反条目退回原编码子 Agent 修复；**同一问题最多自动重试 2 次**；若第 2 次仍未通过，立即暂停执行并向用户汇报。
4. **状态落盘**：门禁 A 与门禁 B 均 `PASS` 后，里程碑模式下由 Orchestrator 更新 `TASK_GRAPH.md` 状态标记；日常 Bugfix 模式下直接按小批次提交并汇总改动与验证结果。
