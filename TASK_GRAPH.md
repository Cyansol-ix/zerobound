# TASK_GRAPH.md — ZeroBound（零界远程）任务依赖图、历史归档与 V0.1.4 修复波次

> **状态图例**：`PENDING`（待执行）| `IN_PROGRESS`（执行中）| `IN_REVIEW`（审查中）| `DONE`（验收通过）| `BLOCKED`（失败/卡点暂停）  
> **当前全局阶段**：**Milestone 0~4 历史开发基线与 `V0.1.4` 全部 4 个修复/特性波次（`V014-B1` ~ `V014-B4`）均已验收完成，发布 `V0.1.4` 版本**。  
> **工作模式说明**：日常 `V0.1.x` Bugfix 与小版本维护遵循 [AGENTS.md](https://www.google.com/search?q=.%2FAGENTS.md) 第 5 节的“日常 Bugfix 模式”，按小批次推进，无需重跑历史 M0~M4 里程碑任务。

## 1. 当前活跃：`V0.1.4` 实机回归与特性补齐波次（Post-M4 Maintenance）

> **背景说明**：历史 M1~M4 阶段中，部分跨平台原生任务（如 `M1-T5`、`M1-T6`、`M2-T6`）在无头环境下仅完成了文件存在性或单端语法检查，且 `4K@144Hz / 1080p@240Hz` 与被控端防窥模式尚未完成实机落地。以下 4 个小批次聚焦 `V0.1.3` 实机测试暴露的真实问题与核心特性补齐，**每批独立修改、过三端编译/CI 门禁并真机验收**。

### Batch 1（`V014-B1`）— Linux CI 修复与核心跨端体验 Bug（最高优先级）
- **状态**：`DONE`
- **涉及模块**：`crates/zb-capture`, `crates/zb-codec`, `crates/zb-net`, `crates/zb-input`, `crates/zb-audio`, `native/windows`, `native/macos`
- **修复清单**：
  1. **Linux CI 零警告修复**：清理 `crates/zb-capture/src/contract.rs:2` 的 `unused import: std::ffi::c_void`（经用户批准后按规程同步重算 `.contract-lock.sha256`），并排查全工作区跨平台 `#[cfg(...)]` 导入警告。
  2. **macOS → Windows 键位与组合快捷键修复**：补齐 `F1–F12`、方向键、所有修饰键组合快捷键，并全面补测 `Esc`、`Backspace/Delete`、`Home/End/PageUp/PageDown`、`Tab`、`Win 键`映射、长按连发与 `CapsLock` 同步（统一收敛在 `crates/zb-input`）。
  3. **120Hz 高刷规律性卡顿修复**（已实测排除 Wi-Fi 网络丢包与延迟）：核查并修复固定短周期超大 IDR 无 Pacing 突发（改用微秒级 UDP Pacing + 按需 IDR / Intra-Refresh）、macOS `VT硬解` 与 `CVPixelBufferPool` 缓冲回收/锁竞争、以及 `GCC-lite` 周期性探测码率震荡。
  4. **Windows 被控端特定系统弹窗无法显示**：核查 Session 0 `ZeroBoundService` 对 `Winlogon` / UAC 安全桌面切换的采集链路（允许按 `AGENTS.md` 1.3.1 豁免在安全桌面期间短暂使用兼容抓屏，切回普通桌面即恢复零拷贝）。
  5. **麦克风音频上行透传修复**：打通控制端麦克风权限与采集、Opus `0x02` 上行通道传输及被控端虚拟麦克风注入链路（补齐原 `M1-T7` 遗漏的上行能力）。
- **验收标准**：Linux CI `cargo clippy --workspace --all-targets -- -D warnings` + `cargo test --workspace` + DHAT 零分配全绿；实机验证 Mac→Win 快捷键、120Hz 无规律卡顿、Win UAC 弹窗可见、麦克风双向可用。

### Batch 2（`V014-B2`）— Android 移动端专项修复与体验升级
- **状态**：`DONE`
- **涉及模块**：`native/android`, `apps/zb-ui`（含 Android Platform Channel / Kotlin 桥接）
- **修复清单**：
  1. **Android 端控屏黑屏修复**：核查 `AMediaCodec` 硬解初始化、首帧 IDR 请求、前后台与 `SurfaceView` 生命周期重建逻辑。
  2. **Android 中文输入法（IME）无法输入**：排查移动端组合输入（`Composing Text` / `commitText`）事件监听与 Unicode 字符透传链路，必要时经 Platform Channel 下沉至 Kotlin 原生处理。
  3. **底部导航栏双色块 Bug 修复与毛玻璃升级**：修复 Tab 选中态互斥与动画残留，升级为毛玻璃（Liquid Glass）视觉效果；若评估采用 Kyant 开源方案，须先核查并确认开源协议兼容。
  4. **区分移动端设备角色与设置项裁剪**：不可被控的手机端隐藏“连接/被控”按钮，设置页移除“开机自启动”“防止系统休眠”等电脑端专属配置。
  5. **游戏虚拟 HUD 自定义能力**：支持自定义虚拟按键布局（位置、大小、透明度）、键位映射与多套方案保存。
- **验收标准**：`flutter analyze` + Android `arm64-v8a` APK 真机编译安装通过；实机验证无黑屏、中文输入正常、底栏无双色块、设置项与 HUD 自定义正常。

### Batch 3（`V014-B3`）— 桌面端 UI 与交互细节优化
- **状态**：`DONE`
- **涉及模块**：`apps/zb-ui`, `crates/zb-net`（设备平台元数据）
- **修复清单**：
  1. **设备平台图标映射 Bug**：修复 Android 设备（如 `Xiaomi 23116PN5BC`）错误显示 Windows 图标的问题。
  2. **在线状态圆点引导**：为绿/蓝/灰状态点补充 Tooltip 或连接方式说明（LAN 直连 vs 公网 P2P 在线）。
  3. **收敛重复操作入口**：精简同屏重复出现的“画质与帧率（3 处）”“进入桌面（2 处）”“刷新状态（2 处）”及重复直连地址展示。
  4. **主预览卡片、左上角按钮、设备备注与退出防误触**：预览卡片补充设备状态/缩略图信息；左上角胶囊按钮增加 Tooltip 与边距优化；支持自定义设备备注名与延迟指标；左下角电源图标增加悬停提示与退出确认/最小化区分。
- **验收标准**：`flutter analyze` 通过；macOS 与 Windows 桌面客户端实机视觉核验无截断、无状态不同步。

### Batch 4（`V014-B4`）— 极限高刷实机落地与被控端防窥模式
- **状态**：`DONE`
- **涉及模块**：`crates/zb-capture`, `crates/zb-codec`, `crates/zb-daemon`, `drivers/windows-idd`, `native/windows`, `native/macos`, `apps/zb-ui`
- **开发清单**：
  1. **极限高刷实机实现（`4K@144Hz` / `1080p@240Hz`）**：在 `V014-B1` 解决 120Hz 规律卡顿基础上，打通高分辨/超高帧率采集步调、硬编多 Slice 吞吐、微秒级 UDP Pacing 及控制端 VRR / ProMotion / `ALLOW_TEARING` 渲染提交，实机达标。
  2. **被控端防窥模式（Host Privacy Mode）完整实现**：
     - **控制菜单与交互**：在远程控制菜单中提供 `被控端防窥模式` 子菜单，包含 4 项完整能力：**`不启用`**、**`关闭显示屏`**（熄灭物理屏但保持虚拟屏/采集正常）、**`隐私屏保`**（被控端全屏覆盖隐私屏保，控制端仍正常看到真实桌面）、**`设置隐私屏保`**（支持自定义屏保图片/样式）。
     - **安全看门狗铁律**：严格遵守 `AGENTS.md` 第 4.5 条，强制具备 **5 秒心跳超时** 与 **`Ctrl+Alt+Del` / 本地紧急热键硬看门狗**，断连或异常时 `<= 0.5s` 内自动退出防窥模式并恢复物理显示与本地输入，严禁锁死黑屏。
- **验收标准**：实机验证 `4K@144Hz` / `1080p@240Hz` 流畅无规律顿挫；实机验证被控端“关闭显示屏 / 隐私屏保 / 自定义屏保”切换正常，且强制断网/杀进程后 `<= 5.5s` 内自动恢复物理屏。

## 2. 公共契约冻结与受控变更规则（与 `AGENTS.md` 对齐）

1. **Rust Crate 契约/实现物理分离**：
   - 每个 Crate 的 `Cargo.toml`、`src/lib.rs` 与 `src/contract.rs` 由 `M0` 创建并锁定；`src/lib.rs` 固定导出 `pub mod contract; pub use contract::*; pub mod imp; pub use imp::*;`。
   - 常规任务仅允许写入目标实现目录（`src/imp/`、`tests/`、`benches/`），默认禁止改动锁定契约文件。
2. **受控契约变更豁免流程**：
   - 若确因修复 CI 编译错误（如 `crates/zb-capture/src/contract.rs:2`）或经批准的契约演进必须修改锁定契约文件，须**先向用户说明改动点并获得明确批准**，修改后同步重算 `.contract-lock.sha256` 并通过 `shasum -a 256 -c .contract-lock.sha256` 校验。
3. **原生层（`native/*`）子系统目录物理隔离**：
   - 音视频管线任务独占 `native/*/src/av/`（绑定文档 `01`）；输入/外设/虚拟屏/隐私屏/托盘/系统集成任务独占 `native/*/src/sys/`（绑定文档 `03`）。

## 3. 历史归档：Milestone 0~4 全局任务拓扑依赖图（已完成）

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
    GATE3M1 --> M2T2["M2-T2: 0fps降频/高刷骨架/YUV444/WanP2p"]
    GATE3M1 --> M2T3["M2-T3: 0ms硬件光标/FPS相对/HUD映射"]
    GATE3M1 --> M2T4["M2-T4: 三端原生输入/托盘/ViGEm震动"]

    M2T1 & M2T2 & M2T3 & M2T4 --> M2T5["M2-T5: zb-ffi FRB v2 & 原生视图直绑"]
    M2T5 --> M2T6["M2-T6: apps/zb-ui 按需 UI 与透明 HUD"]
    M2T6 --> GATE3M2{{"卡点 3-M2: M2 验收确认"}}

    GATE3M2 --> M3T1["M3-T1: 0-RTT迁移/30s升级/GCC-lite/P1-P6"]
    GATE3M2 --> M3T2["M3-T2: 多GPU厂商/HDR映射/TDR自愈"]
    GATE3M2 --> M3T3["M3-T3: zb-transfer 剪贴板与Blake3断点续传"]
    GATE3M2 --> M3T4["M3-T4: IDD/CGVirtualDisplay/隐私屏骨架"]

    M3T1 & M3T2 & M3T3 & M3T4 --> M3T5["M3-T5: Session 0 UAC/600ms冻结/WOL/UI联调"]
    M3T5 --> GATE3M3{{"卡点 3-M3: M3 验收确认"}}

    GATE3M3 --> M4T1["M4-T1: zb-signal 容器化与10万压测"]
    GATE3M3 --> M4T2["M4-T2: Hamming微秒条码台架与极限基准"]
    GATE3M3 --> M4T3["M4-T3: 三端打包/防火墙脚本/CI流水线"]

    M4T1 & M4T2 & M4T3 --> M4T4["M4-T4: GA全栈回归/15MB与无泄漏烤机门禁"]
    M4T4 --> V013["V0.1.3 发布（已完成）"]
    V013 --> V014B1["V014-B1: CI/键位/高刷卡顿/UAC/麦克风"]
    V014B1 --> V014B2["V014-B2: Android黑屏/IME/底栏/HUD"]
    V014B2 --> V014B3["V014-B3: 桌面端UI与交互细节优化"]
    V014B3 --> V014B4["V014-B4: 4K144/1080p240 & 被控端防窥模式"]
    V014B4 --> V014["V0.1.4 发布（已完成）"]
```

## 4. 历史波次归档总览（M0 ~ M4，均已 `DONE`）

| 波次 | 所属里程碑 | 包含 Task | 状态 | 备注 |
| :---: | :---: | :--- | :---: | :--- |
| **Wave 0.1~0.3** | M0 | `M0-T1` ~ `M0-T3` | `DONE` | Monorepo 骨架、公共契约与 `.contract-lock.sha256` 加锁（工具链版本现以 `rust-toolchain.toml` 为唯一事实源） |
| **Wave 1.1~1.3** | M1 | `M1-T1` ~ `M1-T11` | `DONE` | 核心协议、加密、音视频调度、三端 AV 初版、音频下行、基础输入、信令与 `zb-daemon`（注：Windows/Android 原生实机回归与麦克风上行归入 `V014-B1/B2`） |
| **Wave 2.1~2.3** | M2 | `M2-T1` ~ `M2-T6` | `DONE` | 6 级 P2P、0fps/高刷骨架、硬件光标、三端原生 sys、`zb-ffi` 与 `apps/zb-ui` 初版（注：UI 角色隔离、HUD 自定义归入 `V014-B2/B3`；`4K@144Hz / 1080p@240Hz` 实机落地归入 `V014-B4`） |
| **Wave 3.1~3.2** | M3 | `M3-T1` ~ `M3-T5` | `DONE` | 0-RTT 迁移、多厂商 GPU/TDR、剪贴板/文件、虚拟屏与 Session 0 UAC 初版（注：UAC 特定弹窗真机兼容归入 `V014-B1`；被控端防窥模式完整交互与看门狗实机落地归入 `V014-B4`） |
| **Wave 4.1~4.2** | M4 | `M4-T1` ~ `M4-T4` | `DONE` | 容器压测、条码延迟台架、三端打包/CI 流水线与初版回归，已产出 `V0.1.3` Release |
