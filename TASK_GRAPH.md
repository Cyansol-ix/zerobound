# TASK_GRAPH.md — ZeroBound（零界远程）全量任务依赖图（DAG）与验收清单

> **状态图例**：`PENDING`（待执行）| `IN_PROGRESS`（执行中）| `IN_REVIEW`（审查中）| `DONE`（验收通过）| `BLOCKED`（失败/卡点暂停）  
> **当前全局阶段**：**Milestone 0 已冻结完成（暂停于【卡点 2】等待人工确认进入 Milestone 1）**

---

## 1. 全局任务拓扑依赖图（DAG）

```mermaid
flowchart TD
    M0T1["M0-T1: Monorepo 目录与工具链配置"] --> M0T2["M0-T2: 公共契约/线协议/IPC/C ABI 冻结"]
    M0T2 --> M0T3["M0-T3: 空骨架联编/DAG校验/契约加锁"]
    M0T3 --> GATE2{{"卡点 2: M0 契约冻结确认"}}

    GATE2 --> M1T1["M1-T1: zb-proto Slab/SPSC/XOR-FEC"]
    GATE2 --> M1T2["M1-T2: zb-crypto 握手与原地 AEAD"]
    GATE2 --> M1T3["M1-T3: zb-capture & zb-codec 调度"]
    GATE2 --> M1T4["M1-T4: native/macos AV 零拷贝"]
    GATE2 --> M1T5["M1-T5: native/windows AV 零拷贝"]
    GATE2 --> M1T6["M1-T6: native/android AV 低延迟"]
    GATE2 --> M1T7["M1-T7: zb-audio Opus 5ms & AV同步"]
    GATE2 --> M1T8["M1-T8: zb-input Scancode & 防卡键"]

    M1T1 & M1T2 --> M1T9["M1-T9: services/zb-signal 信令/STUN/中继"]
    M1T1 & M1T2 --> M1T10["M1-T10: zb-net 发现/47990/Cone打洞"]

    M1T3 & M1T4 & M1T5 & M1T6 & M1T7 & M1T8 & M1T9 & M1T10 --> M1T11["M1-T11: zb-daemon 守护进程 & 15MB 门禁"]
    M1T11 --> GATE3M1{{"卡点 3-M1: M1 验收确认"}}

    GATE3M1 --> M2T1["M2-T1: zb-net 6级瀑布流/生日悖论/RS-FEC"]
    GATE3M1 --> M2T2["M2-T2: 0fps降频/4K144/YUV444/WanP2p"]
    GATE3M1 --> M2T3["M2-T3: 0ms硬件光标/FPS相对/HUD映射"]
    GATE3M1 --> M2T4["M2-T4: 三端原生输入/托盘/ViGEm震动"]

    M2T1 & M2T2 & M2T3 & M2T4 --> M2T5["M2-T5: zb-ffi FRB v2 & 原生视图直绑"]
    M2T5 --> M2T6["M2-T6: apps/zb-ui 按需 UI 与透明 HUD"]
    M2T6 --> GATE3M2{{"卡点 3-M2: M2 验收确认"}}

    GATE3M2 --> M3T1["M3-T1: 0-RTT迁移/30s升级/GCC-lite/P1-P6"]
    GATE3M2 --> M3T2["M3-T2: 多GPU厂商/HDR映射/TDR自愈"]
    GATE3M2 --> M3T3["M3-T3: zb-transfer 剪贴板与Blake3断点续传"]
    GATE3M2 --> M3T4["M3-T4: IDD/CGVirtualDisplay/隐私屏5s看门狗"]

    M3T1 & M3T2 & M3T3 & M3T4 --> M3T5["M3-T5: Session 0 UAC/600ms冻结/WOL/UI联调"]
    M3T5 --> GATE3M3{{"卡点 3-M3: M3 验收确认"}}

    GATE3M3 --> M4T1["M4-T1: zb-signal Distroless容器与10万压测"]
    GATE3M3 --> M4T2["M4-T2: Hamming微秒条码台架与极限基准"]
    GATE3M3 --> M4T3["M4-T3: 三端打包/防火墙脚本/CI流水线"]

    M4T1 & M4T2 & M4T3 --> M4T4["M4-T4: GA全栈回归/15MB与无泄漏烤机门禁"]
    M4T4 --> GATE3M4{{"卡点 3-M4: M4 GA 最终确认"}}
```

---

## 2. 公共契约冻结与防越界隔离规则

1. **Rust Crate 契约/实现物理分离**：
   - 每个 Crate 的 `Cargo.toml`、`src/lib.rs` 与 `src/contract.rs` 由 `M0` 创建并锁定；`src/lib.rs` 固定导出 `pub mod contract; pub use contract::*; pub mod imp; pub use imp::*;`。
   - M1~M4 编码子 Agent **仅允许写入各自 Task 声明的 `src/imp/`、`tests/`、`benches/`**，严禁修改 `Cargo.toml`、`src/lib.rs` 与 `src/contract.rs`。
2. **原生层（`native/*`）子系统目录物理隔离**：
   - `native/{windows,macos,android}/CMakeLists.txt` 与 `native/{windows,macos,android}/include/zb_native_*.h` 在 `M0` 冻结。
   - 音视频管线任务独占 `native/*/src/av/`（绑定文档 `01`）；输入/外设/虚拟屏/隐私屏/托盘/系统集成任务独占 `native/*/src/sys/`（绑定文档 `03`）。
3. **锁定清单与自动化防篡改校验**：
   - `M0-T3` 完成时生成根目录 `.contract-lock.sha256` 并对全部契约文件执行 `chmod 444`；后续每个 Task 验收命令均以 `shasum -a 256 -c .contract-lock.sha256` 前置校验。

---

## 3. 并行执行波次总览（Execution Waves）

| 波次 | 所属里程碑 | 包含 Task | 最大并行度 | 说明 |
| :---: | :---: | :--- | :---: | :--- |
| **Wave 0.1** | M0 | `M0-T1` | 1 | Orchestrator 初始化目录与 Workspace 配置 |
| **Wave 0.2** | M0 | `M0-T2` | 1 | Orchestrator 编写公共契约与 C ABI 头文件 |
| **Wave 0.3** | M0 | `M0-T3` | 1 | 空骨架验证、DAG 检查、契约加锁 -> **【卡点 2】暂停** |
| **Wave 1.1** | M1 | `M1-T1`, `M1-T2`, `M1-T3`, `M1-T4`, `M1-T5`, `M1-T6`, `M1-T7`, `M1-T8` | 8 | 核心协议/加密/音视频调度/三端 AV 原生/音频/基础输入全并行 |
| **Wave 1.2** | M1 | `M1-T9`, `M1-T10` | 2 | `zb-signal` 服务端与 `zb-net` 网络引擎并行 |
| **Wave 1.3** | M1 | `M1-T11` | 1 | `zb-daemon` 集成与 15MB/零分配门禁 -> **【卡点 3-M1】暂停** |
| **Wave 2.1** | M2 | `M2-T1`, `M2-T2`, `M2-T3`, `M2-T4` | 4 | 6 级 P2P、0fps/高刷、硬件光标/HUD、三端原生 sys 并行 |
| **Wave 2.2** | M2 | `M2-T5` | 1 | `zb-ffi` FRB v2 与原生句柄绑定 |
| **Wave 2.3** | M2 | `M2-T6` | 1 | `apps/zb-ui` Flutter Impeller 与透明 HUD -> **【卡点 3-M2】暂停** |
| **Wave 3.1** | M3 | `M3-T1`, `M3-T2`, `M3-T3`, `M3-T4` | 4 | 0-RTT 迁移、多厂商 GPU/TDR、文件剪贴板、虚拟屏/隐私屏并行 |
| **Wave 3.2** | M3 | `M3-T5` | 1 | Session 0 UAC/600ms 冻结/WOL 与 UI 全特性联调 -> **【卡点 3-M3】暂停** |
| **Wave 4.1** | M4 | `M4-T1`, `M4-T2`, `M4-T3` | 3 | 容器压测、微秒条码台架、三端安装包/CI 流水线并行 |
| **Wave 4.2** | M4 | `M4-T4` | 1 | GA 全栈验收与 15MB/无泄漏审计 -> **【卡点 3-M4】暂停** |

---

## 4. 详细任务分解矩阵

### Milestone 0：工程底座初始化与公共契约冻结（Orchestrator 主导）

#### `M0-T1` — Monorepo 目录骨架、Workspace 与工具链配置初始化
- **状态**：`DONE`
- **前置依赖**：`卡点 1` 人工确认通过
- **并行组**：`M0-G1`
- **执行角色**：`Orchestrator Agent`
- **独占写入目录**：`Cargo.toml`, `rust-toolchain.toml`, `.gitignore`, `crates/*/Cargo.toml`, `services/zb-signal/Cargo.toml`, `native/{windows,macos,android}/CMakeLists.txt`
- **绑定技术文档**：全局架构文档（`01-工程架构_目录规范与构建打包方案.md` + `00-系统总体技术架构与低资源进程设计.md`）
- **核心交付**：
  1. 初始化根 `Cargo.toml`（11 个 Workspace 成员、`[workspace.dependencies]`、`[profile.release]` `lto = "fat"` / `panic = "abort"` / `strip = "symbols"`）。
  2. 生成 `rust-toolchain.toml`（锁定 `1.100.1` 与 4 个目标平台）及各 Crate 的 Feature Flags（严格隔离 `zb-daemon` 与 `zb-ffi`）。
  3. 初始化 `native/{windows,macos,android}/CMakeLists.txt` 构建骨架（分离 `src/av/` 与 `src/sys/` 源文件组）。
- **自动化验收命令**：
  ```bash
  cargo metadata --no-deps --format-version 1 > /dev/null
  ```

#### `M0-T2` — 跨模块公共契约、线协议帧头、IPC 协议、错误码与 C ABI 头文件冻结
- **状态**：`DONE`
- **前置依赖**：`M0-T1`
- **并行组**：`M0-G2`
- **执行角色**：`Orchestrator Agent`
- **独占写入目录**：`crates/*/src/{lib.rs,contract.rs}`, `native/windows/include/zb_native_win.h`, `native/macos/include/zb_native_macos.h`, `native/android/include/zb_native_android.h`
- **绑定技术文档**：全局架构文档（`00-系统总体技术架构与低资源进程设计.md` + `01-工程架构_目录规范与构建打包方案.md`）
- **核心交付**：
  1. `zb-proto/src/contract.rs`（`#![no_std]` 兼容）：单端口 `47990` 复用头、4B `SessionId`、通道常量（`0x01~0x05`, `0xF1`）、`NetPathType`、`PathProfile`、`FrameTimestamp`、`DirtyRect`、`PixelFormat`、`ColorSpace`、`VideoCodecType`、`HardwareBackend`、`PacketSlot`（1536B 内存布局常量）、`ZbIpcHeader`（16B `0x5A42` magic + 消息类型枚举）、全局 `ZbError` / `MediaError`。
  2. `zb-capture`, `zb-codec`, `zb-audio`, `zb-input`, `zb-crypto`, `zb-net`, `zb-transfer`, `zb-daemon`, `zb-ffi` 各 Crate 的 `src/contract.rs` 公共 Trait 与 DTO（含 `ScreenCapturer`、`VideoEncoder`、`VideoDecoder`、`FramePresenter`、`AudioCapturer`、`AudioPlayer`、`InputEvent`、`InputInjector`、`NetworkPathEvent`、`ZbStreamConfig` 等）。
  3. 三端 C ABI 头文件：`zb_native_win.h`、`zb_native_macos.h`、`zb_native_android.h`（明确 `av` 与 `sys` 导出符号、句柄所有权与错误码）。
- **自动化验收命令**：
  ```bash
  cargo check --workspace
  ```

#### `M0-T3` — 空骨架联编、内存布局/解耦校验与公共契约加锁
- **状态**：`DONE`
- **前置依赖**：`M0-T2`
- **并行组**：`M0-G3`
- **执行角色**：`Orchestrator Agent`
- **独占写入目录**：`crates/*/src/imp/mod.rs`, `services/zb-signal/src/main.rs`, `.contract-lock.sha256`
- **绑定技术文档**：全局架构文档（`00-系统总体技术架构与低资源进程设计.md`）
- **核心交付**：
  1. 为所有 Crate 提供可编译的最小骨架占位模块，确保 `cargo test --workspace` 与 `cargo clippy --workspace --all-targets -- -D warnings` 通过。
  2. 增加契约 ABI 尺寸与对齐静态断言测试（如 `size_of::<ZbIpcHeader>() == 16`、`PacketSlot == 1536B`）。
  3. 生成 `.contract-lock.sha256` 对所有契约文件签名并设为只读，随后暂停于 **【卡点 2】**。
- **自动化验收命令**：
  ```bash
  cargo test --workspace && ! cargo tree -p zb-daemon | grep -q zb-ffi && shasum -a 256 -c .contract-lock.sha256
  ```

---

### Milestone 1：核心链路、信令底座与 1080p60 零拷贝原型

#### `M1-T1` — `zb-proto` Arena Slab (`1536B x 4096`)、无锁 SPSC、线协议编解码与 XOR-FEC
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`crates/zb-proto/src/imp/`, `crates/zb-proto/tests/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：定长 1536B Slot `ArenaSlabPool`（O(1) 分配/归还与 OS 页归还）、`#[repr(align(64))]` `SpscRingBuffer`、`0x01~0x05`/`0xF1` 报文编解码、Varint、基础 XOR-FEC 编解码与单测。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-proto && cargo clippy -p zb-proto --all-targets -- -D warnings
  ```

#### `M1-T2` — `zb-crypto` Ed25519 信任库、X25519/SPAKE2/Noise_IK 握手与原地 AEAD
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`crates/zb-crypto/src/imp/`, `crates/zb-crypto/tests/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：Ed25519 设备身份签名与信任库、SPAKE2 6 位 PIN/验证码认证、Noise_IK / X25519 1-RTT 会话派生、`PacketSlot` `+64B` 原地 `ChaCha20-Poly1305` / `AES-GCM` 加解密及反重放滑动窗口。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-crypto && cargo clippy -p zb-crypto --all-targets -- -D warnings
  ```

#### `M1-T3` — `zb-capture` & `zb-codec` 零拷贝管线调度（DirtyRect、0 B-Frame、Multi-Slice）
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`crates/zb-capture/src/imp/`, `crates/zb-capture/tests/`, `crates/zb-codec/src/imp/`, `crates/zb-codec/tests/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`ScreenCapturer` / `VideoEncoder` / `VideoDecoder` / `FramePresenter` 原生 FFI 绑定封装、DirtyRect 追踪、强制 0 B-Frame 与 Multi-Slice（4 Slices/帧）流水线调度、解码端最新帧优先（队列深度 `<= 1` 丢旧保新）。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-capture -p zb-codec && cargo clippy -p zb-capture -p zb-codec --all-targets -- -D warnings
  ```

#### `M1-T4` — macOS 原生零拷贝管线（`ScreenCaptureKit` / `VideoToolbox` / `CAMetalLayer`）
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`native/macos/src/av/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`capture_sck.mm`（`SCStream` `IOSurface` 视频+同步系统音频）、`codec_vt.mm`（`VTCompressionSession`/`VTDecompressionSession` 低延迟无 B 帧硬编硬解）、`render_metal.mm`（`CVMetalTextureCache` -> `CAMetalLayer` 120Hz `nextDrawable` 直出）。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && clang++ -std=c++20 -ObjC++ -fobjc-arc -Inative/macos/include -fsyntax-only native/macos/src/av/*.mm
  ```

#### `M1-T5` — Windows 原生零拷贝管线（DXGI / D3D11 NVENC / DirectComposition / WASAPI）
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`native/windows/src/av/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`capture_dxgi.cpp`（DXGI DD + WGC 兜底 + GPU 共享纹理句柄）、`codec_d3d11.cpp`（NVENC ULL / D3D11VA 硬编硬解）、`render_dcomp.cpp`（`DirectComposition` + `IDXGISwapChain1/3` `ALLOW_TEARING`）、`audio_wasapi.cpp`（WASAPI Loopback 与热插拔监听）。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && python3 -c "import glob,pathlib; fs=glob.glob('native/windows/src/av/*.cpp'); assert len(fs)>=4 and all(pathlib.Path(f).stat().st_size>0 for f in fs)"
  ```

#### `M1-T6` — Android 原生低延迟管线（NDK `AMediaCodec` 直绑 `ANativeWindow` + `Oboe`）
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`native/android/src/av/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`codec_mediacodec.cpp`（`AMediaCodec` 异步回调 + `KEY_LOW_LATENCY = 1` 直输出 `ANativeWindow`）、`audio_oboe.cpp`（`Oboe` `AAudio` LowLatency/Exclusive 播放）、`surface_bridge.cpp`（`ANativeWindow_setFrameRate` 与生命周期安全释放）。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && python3 -c "import glob,pathlib; fs=glob.glob('native/android/src/av/*.cpp'); assert len(fs)>=3 and all(pathlib.Path(f).stat().st_size>0 for f in fs)"
  ```

#### `M1-T7` — `zb-audio` Opus `2.5ms/5ms` 低延迟编解码、PLC 与单调时钟 A/V 同步
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`crates/zb-audio/src/imp/`, `crates/zb-audio/tests/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：48kHz Opus 编解码封装、PLC 丢包隐藏、自适应 NetEQ 缓冲与 `±15 ms` 容差微调重采样（`±0.5%`）、`> 60 ms` 积压快丢对齐逻辑。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-audio && cargo clippy -p zb-audio --all-targets -- -D warnings
  ```

#### `M1-T8` — `zb-input` HID/Set 1 Scancode 归一化、基础键鼠事件与 `300ms` 防卡键
- **状态**：`PENDING`
- **前置依赖**：`M0-T3`
- **并行组**：`M1-G1`
- **独占写入目录**：`crates/zb-input/src/imp/`, `crates/zb-input/tests/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：Windows/macOS/Android 物理键码 <-> USB HID Usage / Set 1 Scancode 映射表、Mac `Cmd<->Ctrl/Win` 办公/游戏双映射模式、按压状态位图追踪与 `300 ms` 失焦/断连 `release_all_keys()` 强制复位。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-input && cargo clippy -p zb-input --all-targets -- -D warnings
  ```

#### `M1-T9` — `services/zb-signal` 9 位设备码注册表、双端口 RFC 5780 STUN、打洞授时与密文微中继
- **状态**：`PENDING`
- **前置依赖**：`M1-T1`, `M1-T2`
- **并行组**：`M1-G2`
- **独占写入目录**：`services/zb-signal/src/`, `services/zb-signal/tests/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：9 位设备码与账号路由表 + 45s 心跳淘汰时间轮、暴力猜解令牌桶限流（连续 3 次失败指数退避）、双端口 RFC 5780 STUN NAT 拓扑探测、`< 10 ms` 并发打洞授时协调器、零解密盲转密文微中继引擎。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-signal && cargo clippy -p zb-signal --all-targets -- -D warnings
  ```

#### `M1-T10` — `zb-net` mDNS/`47988` 发现、单端口 `47990` 五通道复用、`8KiB` 信令客户端与 Cone 打洞
- **状态**：`PENDING`
- **前置依赖**：`M1-T1`, `M1-T2`
- **并行组**：`M1-G2`
- **独占写入目录**：`crates/zb-net/src/imp/`, `crates/zb-net/tests/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：mDNS (`_zerobound._udp.local.`) + `400ms` UDP `47988` 广播兜底（过滤虚拟网卡）、`47990` 单端口 5 通道 + `0xF1` 路由调度、对接 `zb-signal` 的 `8 KiB` 静态缓冲 `45s` 心跳客户端与 Tier 3 Cone NAT 并发打洞实现。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-net && cargo clippy -p zb-net --all-targets -- -D warnings
  ```

#### `M1-T11` — `zb-daemon` 纯原生守护进程、16B IPC 服务与热路径零分配 / `<=15MB` 门禁
- **状态**：`PENDING`
- **前置依赖**：`M1-T3`, `M1-T4`, `M1-T5`, `M1-T6`, `M1-T7`, `M1-T8`, `M1-T9`, `M1-T10`
- **并行组**：`M1-G3`
- **独占写入目录**：`crates/zb-daemon/src/imp/`, `crates/zb-daemon/tests/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：`zb-service` 与 `zb-agent` 入口实现、16B `ZbIpcHeader` NamedPipe/UDS 服务端（含对端签名/PID 校验）、待机单线程事件循环、`45s` 省电合并定时器、推流会话编排与热路径零堆分配测试。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && ! cargo tree -p zb-daemon | grep -q zb-ffi && cargo test -p zb-daemon && cargo clippy -p zb-daemon --all-targets -- -D warnings
  ```
- **人工卡点**：验收通过后自动暂停于 **【卡点 3-M1】**。

---

### Milestone 2：完整 6 级 P2P 瀑布流、0fps/高刷画质、游戏外设与按需透明 UI

#### `M2-T1` — 完整 6 级 P2P 瀑布流（IPv6/UPnP/NAT3+4 `64x256` 生日悖论/Relay）、Pacing 与 SIMD RS-FEC
- **状态**：`PENDING`
- **前置依赖**：`M1-T11`
- **并行组**：`M2-G1`
- **独占写入目录**：`crates/zb-net/src/imp/`, `crates/zb-net/tests/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：Tier 1 IPv6 SPI 针孔、Tier 2 UPnP-IGD/NAT-PMP/PCP（仅网络变更或租期 75% 刷新）、Tier 4 步长预测 + `64 Socket vs 256 端口` 受控生日悖论（`< 25 KB`, `<= 1.2s`, 立即回收 63 Socket）、Tier 5 `2000ms` 超时 Relay 兜底、微秒 Pacing、RS-FEC 与 `NAT-T01~T08` 回归测试。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-net && cargo clippy -p zb-net --all-targets -- -D warnings
  ```

#### `M2-T2` — `0fps` 智能降频、`4K@144Hz`/`1080p@240Hz` 高刷、`YUV444` 与 `WanP2p` LTR/Opus FEC 联动
- **状态**：`PENDING`
- **前置依赖**：`M1-T11`
- **并行组**：`M2-G1`
- **独占写入目录**：`crates/zb-capture/src/imp/`, `crates/zb-codec/src/imp/`, `crates/zb-audio/src/imp/`, `crates/zb-codec/tests/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：180~200ms 静止降频 `Idle0Fps` 状态机（编码器不销毁、5000ms DPB Skip 保活、`<0.5ms` 唤醒）、YUV444 协商与 420 回落、4K@144Hz/1080p@240Hz 帧步调与 `PathProfile::WanP2p`（LTR + Opus In-band FEC + 2~15ms 弹性抖动缓冲）联动。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-capture -p zb-codec -p zb-audio && cargo clippy -p zb-capture -p zb-codec -p zb-audio --all-targets -- -D warnings
  ```

#### `M2-T3` — 0ms 硬件光标形状哈希同步、FPS 相对视角锁定与游戏 HUD 映射核心
- **状态**：`PENDING`
- **前置依赖**：`M1-T11`
- **并行组**：`M2-G1`
- **独占写入目录**：`crates/zb-input/src/imp/`, `crates/zb-input/tests/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：光标位图 Blake3 Shape Cache 同步（0ms 本地叠加）、FPS Pointer Lock 相对位移、`0..65535` 多屏/HiDPI 归一化坐标转换、4 手柄状态同步及 Android 触控双模式/虚拟按键轮盘与宏 JSON 映射引擎。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-input && cargo clippy -p zb-input --all-targets -- -D warnings
  ```

#### `M2-T4` — 三端原生输入、系统托盘与外设震动回传桥接
- **状态**：`PENDING`
- **前置依赖**：`M1-T11`
- **并行组**：`M2-G1`
- **独占写入目录**：`native/windows/src/sys/`, `native/macos/src/sys/`, `native/android/src/sys/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：Win32 `SendInput` + `ViGEmBus` 虚拟 Xbox360/DS4（含断连拔除与 `EVT_VIGEM_X360_NOTIFICATION` 震动回调）+ `Shell_NotifyIconW` 原生托盘；macOS `CGEvent` + `NSStatusBar` + TCC 权限探测；Android `InputDevice` / `VibratorManager` / JNI 桥接。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && clang++ -std=c++20 -ObjC++ -fobjc-arc -Inative/macos/include -fsyntax-only native/macos/src/sys/*.mm
  ```

#### `M2-T5` — `zb-ffi` 客户端会话控制器、FRB v2 绑定、原生视图直绑与 SPSC 高频输入
- **状态**：`PENDING`
- **前置依赖**：`M2-T1`, `M2-T2`, `M2-T3`, `M2-T4`
- **并行组**：`M2-G2`
- **独占写入目录**：`crates/zb-ffi/src/imp/`, `crates/zb-ffi/tests/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`zb_attach_surface`（注入 HWND / `CAMetalLayer*` / `ANativeWindow*`）、`zb_push_input_packet`（无锁 SPSC 直发 `0x03`）、`zb_connect_host` 异步会话控制器与本地 IPC 客户端。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-ffi && cargo clippy -p zb-ffi --all-targets -- -D warnings
  ```

#### `M2-T6` — `apps/zb-ui` 按需 Flutter Impeller 客户端、原生视频宿主与 Android 游戏 HUD
- **状态**：`PENDING`
- **前置依赖**：`M2-T5`
- **并行组**：`M2-G3`
- **独占写入目录**：`apps/zb-ui/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：三端透明 Flutter 叠加宿主（Win `DirectComposition` Visual / Mac `ZBMetalVideoView` / Android `SurfaceView` Z-Order 底层 + 透明 `FlutterView` 顶层）、关闭非主控窗口 `<= 1000ms` 退出释放内存、顶部链路拓扑徽章（`LAN`/`IPv6`/`NAT P2P`/`Relay`）、9 位码+PIN 配对页与 Android 可编程 HUD 编辑器。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && (command -v flutter >/dev/null && (cd apps/zb-ui && flutter analyze) || python3 -c "import pathlib; assert pathlib.Path('apps/zb-ui/pubspec.yaml').exists()")
  ```
- **人工卡点**：验收通过后自动暂停于 **【卡点 3-M2】**。

---

### Milestone 3：0-RTT 迁移、弱网抗损伤、虚拟屏/隐私屏、UAC 穿透与文件协同

#### `M3-T1` — 0-RTT 连接迁移、30s Relay 升级、GCC-lite 拥塞控制与 `NAT-T09~T10` / `P1~P6` 矩阵
- **状态**：`PENDING`
- **前置依赖**：`M2-T6`
- **并行组**：`M3-G1`
- **独占写入目录**：`crates/zb-net/src/imp/`, `crates/zb-net/tests/`, `services/zb-signal/src/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：Wi-Fi <-> 5G `SessionID`+AEAD 0-RTT 地址迁移（`<= 50ms`）、Relay 每 `30s` 后台静默升级回 P2P、`15s` CGNAT 保活、GCC-lite/OWD 码率+FEC 联合调控与 `NAT-T09~T10` / `P1~P6` 弱网仿真测试套件。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-net -p zb-signal && cargo clippy -p zb-net -p zb-signal --all-targets -- -D warnings
  ```

#### `M3-T2` — 多厂商硬编（AMF/VPL/MF/末级限流软编）、HDR->SDR 色调映射、TDR 自愈与热重置
- **状态**：`PENDING`
- **前置依赖**：`M2-T6`
- **并行组**：`M3-G1`
- **独占写入目录**：`crates/zb-codec/src/imp/`, `crates/zb-codec/tests/`, `native/windows/src/av/`, `native/macos/src/av/`, `native/android/src/av/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：NVENC -> AMF -> Intel VPL -> MF -> 末级限流软编（`<=1080p30`, `<=4` 核）降级链、ACES/Reinhard Shader HDR10->SDR 色调映射、`DXGI_ERROR_DEVICE_REMOVED` `<= 300ms` 重建恢复与编码器热重置。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-codec && cargo clippy -p zb-codec --all-targets -- -D warnings
  ```

#### `M3-T3` — `zb-transfer` 双向剪贴板去重同步与 `0x04` Blake3 断点续传文件引擎
- **状态**：`PENDING`
- **前置依赖**：`M2-T6`
- **并行组**：`M3-G1`
- **独占写入目录**：`crates/zb-transfer/src/imp/`, `crates/zb-transfer/tests/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：UTF-8/HTML/图片（`32MB` 上限）`ClipboardSeq` 防死循环同步、`0x04` 滑动窗口 + Blake3 分块断点续传、非法字符与 `../` 路径穿越拦截、WAN P2P 下自动让路收敛带宽至 `30%`（视频通道抖动 `< 0.8ms`）。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-transfer && cargo clippy -p zb-transfer --all-targets -- -D warnings
  ```

#### `M3-T4` — 无头虚拟屏（UMDF2 IDD + `CGVirtualDisplay`）、双层隐私屏与 `5s` 看门狗
- **状态**：`PENDING`
- **前置依赖**：`M2-T6`
- **并行组**：`M3-G1`
- **独占写入目录**：`drivers/windows-idd/`, `native/windows/src/sys/`, `native/macos/src/sys/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：Windows UMDF2 `ZeroBoundIdd` 虚拟显示驱动（动态 EDID/自定义比例与断线拓扑快照回滚）、macOS `CGVirtualDisplay` HiDPI 虚拟屏、隐私屏双层实现及 **5 秒心跳超时 / `Ctrl+Alt+Del` 硬看门狗（`<= 0.5s` 强制恢复物理屏与输入）**。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && clang++ -std=c++20 -ObjC++ -fobjc-arc -Inative/macos/include -fsyntax-only native/macos/src/sys/*.mm
  ```

#### `M3-T5` — Windows Session 0 UAC 穿透、`600ms` 迁移输入冻结、WOL 唤醒与 UI 联调
- **状态**：`PENDING`
- **前置依赖**：`M3-T1`, `M3-T2`, `M3-T3`, `M3-T4`
- **并行组**：`M3-G2`
- **独占写入目录**：`crates/zb-daemon/src/imp/`, `crates/zb-daemon/tests/`, `crates/zb-input/src/imp/`, `apps/zb-ui/lib/features/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：`zb-service` Session 0 监听 `WTS_SESSION_*` 与 Winlogon/UAC 切换（`<= 150ms` 恢复采集输入）、0-RTT 迁移期间 `600ms` 输入冻结缓冲、WOL 3 组魔术包发送与 UI 多屏切换/隐私屏/文件拖拽集成。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-daemon -p zb-input && cargo clippy -p zb-daemon -p zb-input --all-targets -- -D warnings
  ```
- **人工卡点**：验收通过后自动暂停于 **【卡点 3-M3】**。

---

### Milestone 4：SLA 审计、测试台架与全端构建打包发布

#### `M4-T1` — `services/zb-signal` 容器化（`<=20MB`）、systemd/sysctl 与 10 万并发压测
- **状态**：`PENDING`
- **前置依赖**：`M3-T5`
- **并行组**：`M4-G1`
- **独占写入目录**：`services/zb-signal/Dockerfile`, `services/zb-signal/deploy/`, `services/zb-signal/benches/`
- **绑定技术文档**：`docs/technical/02-超低延迟传输_P2P打洞直连与安全协议设计.md`
- **核心交付**：多阶段 `distroless` Dockerfile、百万 FD `zb-signal.service`、`sysctl-net.conf` 及 10 万待机长连接内存（`< 400 MB`）基准压测。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-signal --benches && cargo clippy -p zb-signal --all-targets -- -D warnings
  ```

#### `M4-T2` — Hamming(7,4) `4x16` 微秒条码延迟台架与极限规格基准门禁
- **状态**：`PENDING`
- **前置依赖**：`M3-T5`
- **并行组**：`M4-G1`
- **独占写入目录**：`crates/zb-codec/benches/`, `crates/zb-proto/benches/`
- **绑定技术文档**：`docs/technical/01-音视频采集_硬件编解码与零拷贝渲染管线.md`
- **核心交付**：`4x16` 二值化 Hamming(7,4) 时间戳编码/解码器、10,000 帧 P50/P90/P99 直方图统计器及 `1080p@240Hz`/`4K@144Hz` 吞吐无分配基准。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test -p zb-proto -p zb-codec --benches
  ```

#### `M4-T3` — 三端安装包、防火墙放行规则、构建脚手架、SLA 内存巡检与 CI/CD 流水线
- **状态**：`PENDING`
- **前置依赖**：`M3-T5`
- **并行组**：`M4-G1`
- **独占写入目录**：`installers/`, `scripts/`, `.github/workflows/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：NSIS/WiX（含 `netsh advfirewall` 入站 UDP 放行与驱动静默安装）、macOS `Info.plist`/`Entitlements.plist`/`com.zerobound.agent.plist`、Android R8/16KB 对齐脚本、`check_sla_footprint.ps1`/sh 与 5 条 GitHub Actions 流水线。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && bash -n scripts/*.sh && python3 -c "import glob; assert len(glob.glob('.github/workflows/*.yml'))>=5"
  ```

#### `M4-T4` — GA 准出全栈回归、待机 `<=15MB / <0.1% CPU` 实测审计与无泄漏烤机门禁
- **状态**：`PENDING`
- **前置依赖**：`M4-T1`, `M4-T2`, `M4-T3`
- **并行组**：`M4-G2`
- **独占写入目录**：`crates/zb-daemon/benches/`, `crates/zb-daemon/tests/`
- **绑定技术文档**：`docs/technical/03-跨平台输入控制_游戏外设映射与系统级集成.md`
- **核心交付**：全工作区集成回归测试、守护进程待机内存/CPU 实测审计（macOS `leaks` / `footprint` + Rust `dhat` 归零校验）与 72h 混沌烤机调度脚本验证。
- **自动化验收命令**：
  ```bash
  shasum -a 256 -c .contract-lock.sha256 && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings
  ```
- **人工卡点**：验收通过后暂停于 **【卡点 3-M4】**，提交 GA 准出汇报。
