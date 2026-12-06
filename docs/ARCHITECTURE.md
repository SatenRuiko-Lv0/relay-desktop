# 系统架构设计文档 (Architecture Design)

> 本文档定义了本项目的核心系统架构、模块边界、跨平台单一核心策略、多节点中继拓扑，以及本地虚拟化仿真测试方案。设计目标：**长期可维护、零重复协议代码、跨代理/跨国弱网稳定、Android 触控体验对标商业顶级远控（网易UU远程 / 无界趣连）**。

---

## 1. 设计原则

1. **单一核心，多端薄壳（Single Core, Thin Shells）**
   - 协议编解码、端到端加密（E2EE）、双通道传输（QUIC / WSS）、自动选路、断线重连、流控状态机，**全仓库只维护唯一一份 Rust 代码**。
   - Android / 未来 iOS 客户端通过 Mozilla **`UniFFI`** 直接调用编译好的 Rust 核心库，移动端零手写网络与加密代码，只专注原生硬解与极致触控体验。
2. **传输层可插拔（Transport Abstraction）**
   - 上层业务完全不感知底层是 `QUIC`、`WSS` 还是 `LAN 直连`。
   - **QUIC 模式**：直连/局域网/正常 UDP 网络下提供 0-RTT、切网迁移与无队头阻塞体验。
   - **WSS 双通道模式**：在 `VLESS + REALITY`、`mihomo/Clash` 透明代理、跨国多节点或严苛防火墙下 100% 穿透，避免 UDP-over-TCP 嵌套拥塞控制冲突。
3. **单向有界管线（Bounded Pipeline）**
   - Windows 被控端内部模块全部通过 **Trait 接口 + 有界通道（容量 1~2 帧，满则丢旧帧）** 解耦，杜绝音视频延迟积压与代码耦合“屎山”。
4. **先本地仿真，后平滑上云**
   - 所有跨节点拓扑（同在日本短接、台湾→日本←美国跨节点、弱网丢包、断网重连）均先在本地沙盒（本机 Windows + 本地/WSL 虚拟中继 + 本地网络仿真代理 + Android 模拟器）验证达标，再部署到真实 VPS。

---

## 2. 总体架构图

```text
                 ┌──────────────────────────────────────────────────────────┐
                 │           共用 Rust 核心层（全平台唯一核心代码）             │
                 │  • core-proto      二进制帧头 / 控制消息 / E2EE 端到端加密  │
                 │  • core-transport  Transport Trait / WSS / QUIC / LAN探测  │
                 │  • core-session    双通道调度 / 心跳重连 / RTT与流控状态机  │
                 └────────────┬──────────────────────┬──────────────────┬───┘
                              │                      │                  │
                         原生直接引用           原生直接引用        UniFFI 自动生成
                              ▼                      ▼            Kotlin / Swift 绑定
                    ┌──────────────────┐   ┌──────────────────┐  ┌───────────────────┐
                    │   Relay Server   │   │  Windows Host    │  │  Android Client   │
                    │  (Linux/WSL/VPS) │   │   (host-windows) │  │  (Kotlin Native)  │
                    ├──────────────────┤   ├──────────────────┤  ├───────────────────┤
                    │ • 仅转发加密密文  │   │ • 虚拟屏管理      │  │ • MediaCodec 硬解 │
                    │ • WSS + QUIC     │   │ • DXGI 零拷贝抓屏 │  │ • 120Hz 本地光标  │
                    │ • 房间配对/鉴权   │   │ • GPU 硬编适配    │  │ • 触控手势状态机   │
                    │ • 单二进制 <15MB │   │ • 主动弃帧流控    │  │ • 悬浮球/快捷栏   │
                    └──────────────────┘   │ • 键鼠/触控/中文  │  └───────────────────┘
                                           └──────────────────┘
```

---

## 3. 网络拓扑：同时兼容“同节点短接”与“跨多国节点”

中继服务器对外表现为标准 443 端口 HTTPS/WSS（及可选 QUIC UDP 443）服务，域名例如 `relay.yourdomain.com`。

### 场景 A：双端恰好使用同一台日本 3x-ui VPS（零绕路短接）
```text
[Windows 电脑] ─▶ [热点机 mihomo (VLESS+REALITY)] ─┐
                                                   ▼
                                         [日本 VPS (3x-ui)]
                                  路由命中 relay.yourdomain.com
                                      └─▶ 直接短接到 127.0.0.1:9443 (relay-server)
                                                   ▲
[Android 手机] ─▶ [手机代理 (VLESS+REALITY)] ───────┘
```
- 无需开放额外公网端口，两头流量抵达日本 VPS 后在内核回环内直接拼通。

### 场景 B：双端分别走不同国家代理节点（如 电脑=台湾节点、手机=美国节点）
```text
[Windows 电脑] ─▶ [热点机 mihomo] ─▶ [台湾节点] ──(公网 443 WSS)──┐
                                                                 ▼
                                                 [日本 VPS: Nginx/Caddy 443]
                                                       └─▶ 127.0.0.1:9443 (relay-server)
                                                                 ▲
[Android 手机] ─▶ [手机代理] ──────▶ [美国节点] ──(公网 443 WSS)──┘
```
- 因为对外是标准 443 端口 WSS 流量，无论哪端切换任何代理协议或直连 Wi-Fi，日本 VPS 均可稳定桥接。

### 场景 C：局域网自动直连
- 握手阶段两端通过加密控制通道交换本地局域网 IP 与临时探测端口；若探测成功（RTT < 5ms），媒体通道自动无缝切到局域网直连（QUIC/TCP），完全不消耗 VPS 流量。

---

## 4. Windows 被控端架构（防“屎山”模块化设计）

### 4.1 进程与 UI 解耦
- **`host-daemon`（无头后台核心）**：独立执行音视频采集、编码、传输、输入注入；不依赖任何 GUI 框架，后续可直接封装为 Windows Service 支持锁屏与 UAC 弹窗控制。
- **`host-tray` / 本地 WebUI（极薄控制壳）**：仅通过本机 IPC/HTTP 读取状态与修改配置，UI 改动与崩溃完全不影响核心串流线程。

### 4.2 单向数据流管线与 Trait 边界

```text
[DisplayManager] (虚拟屏管理 / 按手机分辨率自动切屏 / 熄屏隐私)
       │
       ▼
[ScreenCapturer Trait]  ──(BoundedCh, cap=2)──▶  [VideoEncoder Trait]  ──(BoundedCh, cap=2)──▶  [FlowController]
  ├─ DxgiCapturer (主力，零拷贝)                    ├─ NvencEncoder (NVIDIA)                       • 静止画面跳过
  ├─ WgcCapturer  (Win10/11 兼容)                  ├─ QsvEncoder   (Intel)                        • 写阻塞背压监测
  └─ MockCapturer (本地自动化测试彩条/时间戳源)      ├─ AmfEncoder   (AMD)                          • 动态调码率
                                                   └─ OpenH264Fallback (兜底)                     • 拥塞主动弃帧+IDR
                                                                                                         │
                                                                                                         ▼
[ControlDispatcher] (插件式指令分发，新增功能只注册新 Handler) ◀──────────(控制通道)──────────── [Transport Trait]
  ├─ MouseKeyHandler    (SendInput 相对/绝对键鼠)                                                  ├─ WssTransport
  ├─ TouchHandler       (InjectTouchInput 原生多点触控)                                            ├─ QuicTransport
  ├─ UnicodeImeHandler  (KEYEVENTF_UNICODE 中文直接上屏)                                            └─ LanTransport
  ├─ ClipboardHandler   (双向剪贴板同步)
  ├─ CursorShapeWatcher (隐藏采集光标，增量推送光标形状给手机本地绘制)
  └─ (未来插件：AudioHandler / FileTransferHandler / GamepadHandler)
```

**扩展性保证**：
- 新增音频：独立 `AudioCapturer -> OpusEncoder` 写入 `Transport` 媒体通道，视频代码 0 改动。
- 新增 macOS/Linux 被控端：只需实现 `ScreenCapturer`、`VideoEncoder`、`InputInjector` 三个 Trait，其余 70%+ 核心代码 100% 共享。

---

## 5. Android 主控端架构（对标 UU 远程 / 无界趣连手感）

Android 端采用 **原生 Kotlin + Jetpack Compose**，核心聚焦在以下 4 个组件：

1. **核心桥接层 (`RustBridge`)**：由 `UniFFI` 自动生成 Kotlin 绑定，管理连接生命周期、双通道收发，零手写协议与加密代码。
2. **低延迟硬解渲染层 (`MediaPipeline`)**：
   - 使用 `MediaCodec` + `SurfaceView`，Android 11+ 开启 `KEY_LOW_LATENCY`，收到裸 NAL Unit 立即投递解码并按最低缓冲出帧。
3. **本地 120Hz 光标覆盖层 (`LocalCursorOverlay`)**：
   - 解决跨国高延迟（100~200ms）下“滑动鼠标粘滞/像在泥里划”的核心武器。
   - 电脑端采集画面隐藏系统光标，仅推送光标样式图标（箭头/工字/手型）；手机端本地 120Hz 实时绘制光标，手指一动 0ms 响应。
4. **触控手势状态机 (`TouchEngine`) + 悬浮交互 UI**：
   - **触控板模式（默认办公）**：非线性速度加速曲线（慢移精准、快划飞跃）、单指点左键、双指点右键、双击按住拖拽、双指带惯性阻尼滚轮。
   - **直点/多点触控模式**：支持画面坐标映射与 Windows 原生多点触控透传。
   - **随时双指捏合缩放 + 视野拖拽**：GPU 端本地缩放视频画面，并自动对触控坐标做逆矩阵映射。
   - **贴边半透明悬浮球**：快速切换模式、拉起手机中文输入法直接上屏、快捷组合键条（`Ctrl+C/V/Z`、`Alt+Tab`、`Win`、`Esc`、方向键）、画质/码率调节、虚拟屏与熄屏开关。

---

## 6. 本地多 VPS 虚拟化仿真测试环境 (`sim-lab`)

在部署到真实日本 VPS 之前，利用本机已有工具（Windows 本机 + WSL Linux + Android 模拟器 `Pixel_9_Pro` / `rd_test`）搭建完整的 **100% 本地仿真沙盒**：

```text
[本机 Windows Host] (支持真实 DXGI 抓屏 或 Mock 帧源避免套娃)
       │
       ▼
[sim-net 虚拟出口代理 A] (模拟: 热点机 mihomo → 台湾节点, 如 RTT=45ms ±12ms, 0.5%丢包, 限速 10Mbps)
       │
       ▼
[虚拟日本 VPS: relay-server] (可跑在本机或 WSL Linux 中，127.0.0.1:9443 WSS + 9444 QUIC)
       ▲
       │
[sim-net 虚拟出口代理 B] (模拟: 手机代理 → 美国节点, 如 RTT=130ms ±20ms, 1%丢包, 限速 8Mbps)
       ▲
[Android 模拟器 (Pixel_9_Pro / rd_test，通过 10.0.2.2 接入)]
```

### 本地必测 5 大仿真场景
1. **同在日本节点短接场景**：代理 A/B 均设为 `35ms ± 8ms`，验证低延迟丝滑操控与本地光标同步。
2. **跨国多节点场景（台湾 ↔ 日本 ↔ 美国）**：高 RTT（~180ms）+ 轻微丢包，验证控制通道不被视频通道阻塞、本地光标跟手度。
3. **蜂窝弱网劣化测试**：运行中动态将带宽压至 `2Mbps` 或注入 `3%` 丢包，验证发送端背压降码率 + 主动弃帧 + 快速 IDR 恢复，确认无延迟雪崩。
4. **QUIC 阻断降级测试**：`sim-net` 拦截全部 UDP 包，验证客户端在 500ms 内自动无感降级到 `WSS` 双通道。
5. **断网重连测试**：`sim-net` 强制掐断连接 3 秒后恢复，验证双端自动重建 Session 并恢复画面。

---

## 7. 仓库目录规划（Monorepo）

```text
p2p投屏项目/
├── Cargo.toml                 # Rust Workspace 根配置
├── docs/
│   ├── ARCHITECTURE.md        # 本文档
│   └── PROTOCOL.md            # 二进制协议、E2EE 握手与流控规范
├── crates/
│   ├── core-proto/            # 协议帧头、控制消息枚举、E2EE 加密（全端唯一定义）
│   ├── core-transport/        # Transport Trait + WSS 双通道 + QUIC + 自动选路
│   ├── core-client/           # 通用客户端会话引擎（状态机/重连/ACK/解包）
│   ├── core-client-ffi/       # UniFFI 导出层（一键生成 Kotlin / Swift 绑定）
│   ├── relay-server/          # 中继服务端（Linux/Windows 单文件部署）
│   ├── host-windows/          # Windows 被控端（capture/display/codec/flow/input）
│   └── sim-net/               # 本地多 VPS 代理与弱网仿真器（延迟/抖动/丢包/限速）
├── android/                   # 原生 Android App（Kotlin + Jetpack Compose）
└── scripts/                   # 本地仿真一键启动脚本 / cargo-ndk 编译脚本 / VPS 部署脚本
```
