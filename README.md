<div align="center">

# ZeroBound · 零界远程

**超低延迟 · 全链路显存零拷贝 · 极致轻量的跨平台远程桌面**

支持 **Windows** / **macOS** / **Android** · 最高 **4K@144Hz / 1080p@240Hz** · 纯原生待机 **≤ 15 MB**

[下载最新版本 (Releases)](https://github.com/Cyansol-ix/zerobound/releases/latest) · [架构文档](#1-核心架构速览) · [性能指标](#2-核心-sla-性能红线与目标规格)

</div>

---

### 为什么做 ZeroBound？

ZeroBound（零界远程）是一款围绕 **Three Zero（零拷贝、零多余开销、零配置直连）** 原则打造的开源远程桌面与串流工具，兼顾日常高刷办公与低延迟远程游戏：

- **极致流畅与高刷**：全链路显存零拷贝（DXGI / ScreenCaptureKit / SurfaceView 直出），支持 **4K@144Hz** 与 **1080p@240Hz**、微秒级 UDP Pacing、硬件光标 0ms 体感延迟与 YUV444 锐利文字模式。
- **待机几乎零存在感**：守护进程与 UI 彻底分离，被控待机仅运行纯原生后台服务，内存锁定 **≤ 15 MB**、CPU **< 0.1%**；关闭主界面即刻回收全部 UI 内存。
- **局域网直连 + 跨网 P2P 优先**：局域网 mDNS 毫秒发现，跨网内置 6 级 P2P 打洞瀑布流（IPv6 / UPnP / RFC 5780 / 对称 NAT 预测与生日悖论探测），支持 Wi-Fi ↔ 5G 0-RTT 无缝切换与端到端 Noise_IK 加密。
- **全场景外设与隐私保护**：支持双向 Opus 低延迟语音（含麦克风上行）、Windows UAC 安全桌面采集、虚拟显示器（IDD / `CGVirtualDisplay`）、ViGEm 手柄震动回传、Android 自定义游戏 HUD，以及**被控端防窥模式**（熄屏 / 自定义隐私屏保 + 5 秒断连硬看门狗自动恢复）。

### 平台支持与下载

前往 [GitHub Releases](https://github.com/Cyansol-ix/zerobound/releases/latest) 下载对应安装包：

| 平台 | 系统要求 | 支持角色 | 安装包 |
| :--- | :--- | :--- | :--- |
| **Windows** | Windows 10 2004+ / 11 (`x64`) | 被控端 + 主控端 | `ZeroBound-*-Windows-x64.zip` |
| **macOS** | macOS 13.0+ (Apple Silicon & Intel) | 被控端 + 主控端 | `ZeroBound-*-universal.dmg` |
| **Android** | Android 10+ (`arm64-v8a`) | 主控端 | `ZeroBound-*-arm64.apk` |
