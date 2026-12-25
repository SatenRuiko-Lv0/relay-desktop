# 系统架构设计文档 (Architecture Design — v1.1.2)

> 本文档对应 **`relay-desktop` v1.1.2** 实际代码架构，定义单一 Rust 核心策略、模块边界、单端口 `Noise-IKpsk2` 0-RTT 中继、双栈 P2P 直连、Windows/Android 双平台被控端，以及内置 PC WebCodecs 远程查看器。所有网络示例仅使用 RFC 5737 (`203.0.113.10`) 与 `relay.example` 占位符。

---

## 1. 核心设计原则

1. **单一核心，多端薄壳（Single Core, Thin Shells）**
   - 协议编解码、端到端加密（E2EE）、传输抽象（Noise-UDP / P2P / 兼容 WSS & RPT1 & QUIC）、会话状态机、流控与连续性保护，全部收敛于共享 Rust Workspace（`crates/core-proto`, `crates/core-transport`, `crates/core-client`）。
   - Android 端通过 Mozilla **`UniFFI`**（`crates/core-client-ffi`）调用共享核心，提供主控端 `SessionController` 与被控端 `AndroidHostController`。
2. **单端口零证书 `Noise-IKpsk2` 0-RTT 优先**
   - 默认通过单端口 **`9444/UDP`（IPv4 + IPv6 双栈）** 复用私有 STUN 反射、目录服务（`DIR:`）与中继转发。
   - **静默丢弃（Zero-Byte Silent Drop）**：未通过常量时间 `mac1` 校验或被 APNIC GeoIP 策略拦截的报文直接丢弃，0 字节回复，消除扫描面与放大攻击。
   - 配置解耦：中继域名/端口与 `rp-key://v1/` 密钥完全分离，客户端可自由切换域名而无需重签密钥（同时保留 `rp-udp://v1/` 与历史 `rp-cfg://v1/` 兼容）。
3. **抗高延迟抖动与防花屏管线**
   - 传输层结合 **自适应 GF(256) RS-FEC**、**TX 突发平滑 Pacing**、**E2E 丢包率遥测（`rx_loss_permille`）**、客户端 **`VideoContinuityGuard`** 与被控端 **GOP 安全队列（`push_gop_safe`）**，杜绝丢包 P 帧进入硬解引发持续花屏。
4. **统一双平台主控/被控生态**
   - **被控端**：Windows（`host-windows`）与 Android Root 宿主（`RootHostDaemon` + `AndroidHostService`）。
   - **主控端**：Android 原生 Compose + `MediaCodec` 硬解客户端，以及 Windows Host 内置浏览器 **WebCodecs 远程查看器**（`/host/remote/hosts` + `/ws/viewer`）。

---

## 2. 总体架构图

```text
          ┌─────────────────────────────────────────────────────────────────┐
          │                共享 Rust 核心层 (Workspace 单一实现)              │
          │  • core-proto      20B 帧头 / Noise-IKpsk2 0-RTT / E2EE / URI    │
          │  • core-transport  Noise-UDP / RS-FEC / TX Pacing / P2P STUN    │
          │                    + 兼容 RPT1 / WSS / QUIC                      │
          │  • core-client     ClientSession / HostSession / Directory /    │
          │                    VideoContinuityGuard / 自动重连与路由缓存     │
          └──────────┬───────────────────────┬───────────────────────┬──────┘
                     │                       │                       │
                原生直接依赖            原生直接依赖            UniFFI 绑定
                     ▼                       ▼                       ▼
        ┌─────────────────────┐  ┌──────────────────────┐  ┌────────────────────┐
        │    relay-server     │  │     host-windows     │  │    Android App     │
        │  (Linux musl / VPS) │  │  (Windows Host + UI) │  │ (Client + RootHost)│
        ├─────────────────────┤  ├──────────────────────┤  ├────────────────────┤
        │ • 9444/UDP 双栈     │  │ • DXGI/WGC 采集      │  │ • MediaCodec 硬解  │
        │ • Noise-IKpsk2 0RTT │  │ • GPU NV12 + MF 硬编 │  │ • 120Hz 本地光标   │
        │ • 私有 STUN 反射    │  │ • 系统音频 (WASAPI)  │  │ • 液态玻璃触控 UI  │
        │ • DIR: 在线目录     │  │ • 锁屏/Winlogon 捕获 │  │ • RootHostDaemon   │
        │ • GeoIP APNIC 守卫  │  │ • GOP 安全队列       │  │ • AndroidHostSvc   │
        │ • Paced TX & 回显   │  │ • 内置 WebCodecs 查看 │  │ • BootHostReceiver │
        │ • 127.0.0.1:9445    │  │   (/ws/viewer)       │  │ • 平台徽章/竖屏锁  │
        └─────────────────────┘  └──────────────────────┘  └────────────────────┘
```

---

## 3. 网络拓扑与连接建立

### 3.1 默认路径：单端口 `9444/UDP` Noise-IKpsk2 0-RTT
```text
[Windows/Android Host] ──(UDP 9444, Noise-IKpsk2, <=1150B)──┐
                                                             ▼
                                                [relay-server (relay.example)]
                                                 • IPv4 + [::] IPv6 双栈
                                                 • APNIC GeoIP (auto/block_cn/...)
                                                 • Keepalive Echo (45s/70s)
                                                 • Paced TX (8 pkts / 1 ms)
                                                             ▲
[Android App / PC Viewer] ─(UDP 9444, Happy Eyeballs 120ms)─┘
```
- **DNS 与选路**：使用 RFC 8305 Happy Eyeballs（IPv6 优先，IPv4 并发延迟 `120 ms`），进程内缓存可达地址 `5 min` 实现热连接真 0-RTT。
- **NAT 漫游**：已建会话收到合法 AEAD `0x12` (`PKT_DATA`) 包后自动更新对端 `SocketAddr`，支持蜂窝/Wi-Fi 切换无感漫游。
- **兼容路径**：仍支持历史 `9443/TCP` `RPT1` Raw TCP（含 `;rpt-ka=1` 保活协商）、`WSS` 与 `QUIC`（可通过 `rp-cfg://v1/` 或兼容配置接入）。

### 3.2 直连升级（LAN & STUN/IPv6 P2P）
- `relay-server` 在同一 `9444/UDP` 端口内响应私有 STUN 反射请求（`[0x00, 'R', 'P', 'S']`，12B，受 GeoIP 保护）。
- 双端在加密控制通道交换局域网与反射候选地址（过滤 `198.18.0.0/15` 等 FakeIP/虚拟网卡），通过探测后无感切换至直连 `QUIC` 媒体路径，失败时保留中继不中断。

---

## 4. `crates/host-windows` 架构

- **多进程/入口**：
  - `relay_host_app`：桌面整合入口（托盘 + 后台核心 + 内置 WebUI）。
  - `host_daemon`：无头核心服务。
  - `host_tray` / `host_cli`：托盘壳与命令行工具。
- **核心模块**：
  - **采集 (`capture/`)**：`dxgi.rs`（主力，零拷贝）、`wgc.rs`（Windows Graphics Capture 兼容）、`mock.rs`（自动化测试源）；锁屏/UAC 场景由 `winlogon_capture.rs` 处理。
  - **编码与缩放 (`encode/`)**：`mf_h264.rs`（Media Foundation 硬编）、`gpu_nv12.rs`（`ID3D11VideoProcessor` GPU 缩放与 CSC）、`hw_probe.rs`（硬件能力探测）、`color.rs`。
  - **音频 (`audio.rs` / `control/audio.rs`)**：已实现系统音频采集与编码发送，不再是远期规划。
  - **管线与流控 (`pipeline.rs`, `flow.rs`)**：`push_gop_safe` 保证队列满载时优先丢弃中间 P 帧、为 IDR 腾退旧尾帧；`flow.rs` 驱动基于 excess-delay 的 `FlowTier` 码率/帧率自适应。
  - **控制注入 (`control/`)**：`mouse_key.rs`, `touch.rs`, `unicode.rs`, `clipboard.rs`, `cursor.rs`。
  - **预览图集与系统操作 (`preview.rs`, `preview_atlas.rs`, `system_ops.rs`, `autostart.rs`)**：双屏纵向预览图集（`832x1024`）、锁屏/重启/关机/解锁状态同步。
  - **内置 PC WebCodecs 远程查看器 (`viewer.rs`, `webui.html`, `ipc.rs`)**：
    - `GET /host/remote/hosts` 查询同中继下在线的 `windows` 与 `android` 被控端（标记 `is_self`）。
    - `GET /ws/viewer` 通过 `127.0.0.1` WebSocket 桥接浏览器 WebCodecs 硬解渲染与键鼠/触控/剪贴板回传，实现免客户端浏览器远控 Android 或其他 PC。

---

## 5. Android 客户端与内置 Root 被控端

位于 `android/app/src/main/java/com/remotedesktop/client/`：

1. **主控端 UI 与渲染**：
   - Jetpack Compose + iOS 26 液态玻璃组件（`ui/liquid/`，`isOpticalLiquidGlassActive` 基于 API 33+ `RuntimeShader` 与真实 `LayerBackdrop` 自动降级，避免 `ColorBackdrop` 无效离屏模糊与 API 31–32 透明滑块）。
   - `MediaPipeline`（`MediaCodec` 低延迟硬解）+ `LocalCursorOverlay`（120Hz 本地光标）+ 触控/手势/快捷栏。
   - 主界面支持平台徽章（Windows / Android）、排除自身在线预览、竖屏锁定与 Android 快捷导航栏。
2. **统一 APK 内置 Root 被控端 (`host/`)**：
   - `HostProtocolCodec.kt`：与 Rust 共享协议对接的帧编解码。
   - `RootHostDaemon.kt`：Root 权限守护进程（捕获/输入注入）。
   - `AndroidHostService.kt`：前台保活服务与会话生命周期管理。
   - `AndroidHostManager.kt` & `BootHostReceiver.kt`：启停管理与开机自启。
   - 通过 `crates/core-client-ffi/src/host_controller.rs` (`AndroidHostController`) 注册至同一个 `9444/UDP` 中继目录（`platform = "android"`），可被另一台 Android 手机或 PC 浏览器 WebCodecs 查看器直接远控。

---

## 6. 仓库目录结构（实际 Crate 映射）

```text
relay-desktop/
├── Cargo.toml                     # Rust Workspace 根配置
├── docs/
│   ├── ARCHITECTURE.md            # 本文档（v1.1.2）
│   ├── PROTOCOL.md                # 协议与流控规范（v1.1.2）
│   ├── RELAY_UPGRADE_RUNBOOK.md   # relay-server 升级与回滚手册（v1.1.2）
│   └── PROTOCOL_RESEARCH_HIGH_RTT_PROXY.md  # v0.4.0 历史基线研究 + v1.1.2 演进表
├── crates/
│   ├── core-proto/                # 20B 帧头、Noise-IKpsk2、RS-FEC 选择器、URI、E2EE、FlowTier
│   ├── core-transport/            # Noise-UDP 0-RTT、RS-FEC、TX Pacing、LAN/STUN P2P、RPT1/WSS/QUIC
│   ├── core-client/               # ClientSession、HostSession、Directory、VideoContinuityGuard、凭据迁移
│   ├── core-client-ffi/           # UniFFI 导出层（SessionController & AndroidHostController）
│   ├── relay-server/              # 单端口 9444/UDP 中继、STUN、DIR:、GeoIP、Paced TX、127.0.0.1:9445
│   ├── host-windows/              # Windows 被控端 + 音视频硬编 + GOP 安全队列 + PC WebCodecs 查看器
│   └── sim-net/                   # 双代理/高 RTT/丢包/抖动仿真与 benchmark
├── android/                       # Android 主控端 + 内置 Root 被控端（Kotlin + Compose）
└── scripts/                       # install-relay-vps.sh, deploy-relay-vps.sh, build-android-ffi.ps1, update-cn-geoip.py 等
```
