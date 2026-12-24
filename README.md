# Relay Desktop

[![Release](https://img.shields.io/github/v/release/SatenRuiko-Lv0/relay-desktop?label=Release&color=2563eb)](https://github.com/SatenRuiko-Lv0/relay-desktop/releases/latest)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-10b981)](#许可证)
[![Core](https://img.shields.io/badge/Core-Rust%20%2B%20UniFFI-f97316)](#项目结构)
[![Android](https://img.shields.io/badge/Android-Jetpack%20Compose%20%7C%20Liquid%20Glass-38bdf8)](#3-安装-android-客户端)

**低延迟、零信任端到端加密（E2EE）的跨网 P2P + 极速自建中继远程桌面系统。**

由单一 **Rust 核心引擎**（`core-proto` / `core-transport` / `core-client` / `core-client-ffi`）驱动，包含轻量级 Linux **自建 VPS 中继**（`relay-server`）、免提权即装即用的 **Windows 主机端**（`relay-host-app.exe`）与 **Apple iOS 26 风格 Liquid Glass** 液态玻璃原生 **Android 客户端**（Kotlin + Jetpack Compose）。

---

## 系统架构

```mermaid
flowchart LR
    Phone["Android 客户端<br/>Liquid Glass · 实时视频流预览 · JNI 零拷贝 · 低延迟音频"]
    Host["Windows 主机端<br/>零 UAC · D3D11 GPU 零拷贝 · H.265/H.264 · WASAPI Opus"]
    VPS["自建 Linux VPS 中继<br/>splice(2) 零拷贝 · BBR · GeoIP 握手前静默拦截"]

    Phone <-->|"优先自动直连（双通道 QUIC E2EE）<br/>LAN 直连 > P2P IPv6 > P2P IPv4 (RFC 5389 STUN)"| Host
    Phone <-->|"失败或切网 2.5~4s 无感回退<br/>0-RTT QUIC UDP 中继 (9444/UDP + RS-FEC)"| VPS
    VPS <-->|"双栈 IPv6/IPv4 (9443/TCP 目录 + 9444/UDP 媒体)"| Host
```

---

## 核心特性（v1.0.0）

### 1. 智能 P2P 自动直连（LAN / IPv6 / IPv4）与 0-RTT QUIC UDP 中继
- **多层级自动择优**：`LAN 局域网直连（RFC1918/ULA）` > `公网 IPv6 直连` > `公网 IPv4 双向打洞` > `0-RTT QUIC UDP 中继`。
- **真双栈与 Happy Eyeballs 竞速**：VPS `relay-server` 同时监听 **IPv4 与 IPv6（`[::]` `IPV6_V6ONLY`）** 的 **`9443/TCP`（`/v1/directory` 在线列表与心跳）** 与 **`9444/UDP`（QUIC + 私有 STUN）**；客户端按 **RFC 8305 Happy Eyeballs** 交错排序（IPv6 先起跑、120ms 并发 IPv4），多地址竞速自动规避 0-RTT 黑洞假成功。
- **低延迟 Datagram 媒体与 RS-FEC 抗丢包**：4 端 QUIC 启用 **TLS 1.3 0-RTT 恢复** 与 **BBR**（初始窗口 512 KiB，4 MiB Datagram 缓冲），`VideoConfig`/`AudioConfig`/首帧 IDR 走可靠流，稳态音视频帧走 **RFC 9221 Unreliable Datagram + GF(256) Cauchy Reed-Solomon FEC**，跨境弱网丢包免重传队头阻塞；`9443/TCP` 仅承担 `/v1/directory` 目录发现。
- **内置零依赖 RFC 5389 STUN 引擎**：并行探测自建 RPS STUN 与公共 IPv4/IPv6 STUN 节点，自动识别 Cone / Symmetric NAT 类型；复用持久化 UDP Demux Socket 保留 NAT 洞口，候选地址多轮回退不丢端口。
- **无感容灾与极简双模式**：Wi-Fi ↔ 5G 切网自动刷新候选，P2P 断流 2.5–4s 内无感回退至 UDP 中继；双端统一精简为 **`智能直连（推荐）`** 与 **`仅走中继`**。

### 2. 零信任双层端到端加密（E2EE）
- **第一层（中继准入）**：256-bit `relay_token` 常量时间鉴权 + TLS 证书 SHA-256 指纹锁定（打包为一条 `rp-cfg://v1/...` 个人密钥 URI，随时支持在线热轮换）。
- **第二层（会话端到端加密）**：Ed25519 设备身份长期钉扎 + 每次会话独立协商的临时 **X25519 + HKDF-SHA256** 动态密钥，支持帧头标志位无损协商硬件加速 **`AES-256-GCM`** 与 **`ChaCha20-Poly1305`**（`ring::aead` 缓存密钥上下文）。VPS 中继全程仅转发不透明密文。

### 3. 极致低延迟影音管线（秒清 H.265 + GPU 零拷贝 + 远程声音）
- **秒清起播与默认硬件 H.265/HEVC**：VBV / QP / `PeakConstrainedVBR` 起播调优 + 5s 热态 DXGI 复用，首帧即清晰；双端均支持硬解/硬编且 `max_num_reorder_pics == 0` 时默认协商 H.265（省 40–50% 码率），否则平滑回退 H.264。
- **全链路零拷贝**：Windows 端采用 D3D11 共享设备 **采集 → GPU NV12 → 硬件编码（NVENC / AMF 自动探测 + 双显卡自动回退）**；Android 端启用 JNI **`DirectByteBuffer` 零拷贝拉帧** + 厂商低延迟 `MediaCodec` + `FIXED_SOURCE` 高刷协商（**60 / 90 / 120 / Max**）。
- **远程桌面音频**：Windows **`WASAPI Loopback`** 采集经纯 Rust **Opus（`opus-pure`）** 编码，Android 端低延迟 `AudioTrack` 播放，控制抽屉一键开关「远程声音」。

### 4. 全场景实时视频流首页预览（异构双屏零裁剪）
- **全场景实时预览**：Wi-Fi 与蜂窝网络默认开启（静止桌面 ~0 kbps），内置温度 / 省电 / 低电量 / 生命周期保护。
- **异构双屏等宽可变高合图**：单路硬件编码流垂直拼接双屏（例如 `2560×1600` + `1920×1080` → `832×988`，零裁剪、零畸变）；安卓端 `TextureView` 与 JPEG 兜底均使用等宽比例 `aspect-fit`，切回首页预留双屏槽位不再闪退回单屏。
- **1-RTT 无缝升格秒进**：点击首页任意屏幕卡片，原连接直接升格为 `Interactive` 会话并通过 `MediaCodec.setOutputSurface()` 无缝交接解码器，搭配过渡帧覆盖零黑屏。

### 5. VPS 地域访问策略（Built-in APNIC GeoIP，握手前静默丢弃）
- **精确中国大陆（CN）规则库**：内置官方 APNIC 合并 CIDR 表（仅中国大陆 IP 归类为 `CN`，港澳台按海外处理），零外部网络 API 依赖、微秒级二分查找。
- **开箱即用的智能默认（`auto`）**：海外 VPS 默认 **`block_cn`**，中国大陆 VPS 默认 **`block_non_cn`**；回环 / 私网 / 白名单始终放行。
- **握手前静默丢弃 & 双端热切换**：在 TCP/TLS、QUIC 及私有 STUN 握手前静默丢弃，不泄露任何指纹；Windows WebUI 与 Android 设置页均可在线热修改并原子持久化。

### 6. 免提权 Windows 主机端 & Apple iOS 26 风格 Liquid Glass 安卓端
- **零 UAC Windows 主机端（`relay-host-app.exe`）**：单用户免提权运行、托盘常驻、支持 `HKCU` 开机自启、设备审计与黑白名单；按需一键启用 **系统增强服务（`RelayDesktopService`）** 支持管理员窗口操控与锁屏（Winlogon）一键自动解锁。
- **紧凑 Liquid Glass 安卓端**：Android 13+ AGSL 实时光学折射玻璃（8–12 优雅降级）；首页采用 **全宽两行紧凑顶栏**（`我的电脑` + 在线徽章 + `● 直连/中继 · [点击显示 5s 模糊 IP]`）与 **单行轻薄底条**，完整露出双屏实时预览不碰悬浮底栏；配环形虚拟鼠标、显式双指缩放开关、4 分类设置中心与 `AndroidKeyStore` 加密凭据。

---

## 快速开始

### 1. Linux VPS 一键部署 / 更新 `relay-server`（`x86_64`）

**首次安装**（自动下载最新版本并校验 `SHA256SUMS.txt`、初始化 `/etc/relay-server/relay.toml`、启动 `systemd` 服务、检查 `/health` 并打印你的个人 `rp-cfg://v1/...` 密钥）：

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --public-host <YOUR_VPS_IP_OR_DOMAIN>
```

> 可选参数：`--geo-policy <auto|block_cn|block_non_cn|allow_all>`（默认 `auto`，安装后也可随时在 Windows/Android 客户端在线调整）。

**原地无损更新**（原子替换二进制并重启服务，完整保留既有 `relay.toml`、TLS 证书、端口与个人密钥）：

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --update
```

**迁移现有纯 IP VPS 至双栈域名**（确保域名已同时配置 `A + AAAA` 且为仅 DNS / 关闭代理，完成后将新输出的 `rp-cfg://v1/...` 粘贴至电脑端与手机端）：

```bash
curl -fsSL https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-relay-vps.sh \
  | sudo bash -s -- --force-init --public-host <YOUR_DOMAIN>
```

**防火墙放行（同时放行 IPv4 & IPv6）**：放行 **TCP `9443`**（`/v1/directory` 在线目录与心跳）与 **UDP `9444`**（0-RTT QUIC 中继 + STUN）；**TCP `9445`** 仅监听 `127.0.0.1` 供本机运维使用。

**随时在线轮换中继密钥**：

```bash
sudo -u relay /usr/local/bin/relay-server rotate-token --config /etc/relay-server/relay.toml --kick-existing
```

---

### 2. 安装 / 更新 Windows 主机端（零 UAC）

**PowerShell 一键安装 / 升级**（自动校验 `SHA256SUMS.txt`、安装至 `%LOCALAPPDATA%\RelayDesktop\relay-host-app.exe`、配置开机自启与开始菜单快捷方式并直接启动，无需管理员权限）：

```powershell
irm https://raw.githubusercontent.com/SatenRuiko-Lv0/relay-desktop/main/scripts/install-host-windows.ps1 | iex
```

或前往 [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases/latest) 直接下载 `relay-host-app-windows-x86_64.exe` 双击运行：

1. 粘贴你的 VPS 个人密钥（`rp-cfg://v1/...`）并点击 **「保存并上线」**；
2. 如需远程操控管理员权限窗口或锁屏自动解锁，可在控制面板一键启用 **系统增强服务**；
3. 如需卸载：`.\scripts\install-host-windows.ps1 -Uninstall`。

---

### 3. 安装 Android 客户端

前往 [GitHub Releases](https://github.com/SatenRuiko-Lv0/relay-desktop/releases/latest) 下载 `relay-desktop-android.apk` 并安装：

1. 打开 App，在 **「设置」** 页粘贴同一条 `rp-cfg://v1/...` 个人 VPS 密钥；
2. 切换至 **「电脑」** 页即可看到名下在线的 Windows 主机，点击 **「立即控制」** 进入全屏低延迟横屏投屏；
3. 可在 **「设置」** 页随时切换 **`智能直连（推荐）`** / **`仅走中继`** 与 **VPS 地域访问策略（GeoIP）**。

---

## 项目结构

```text
crates/
  core-proto/        线协议编解码、E2EE (X25519/HKDF/ChaCha20-Poly1305)、BDP 拥塞控制
  core-transport/    Raw TCP (RPT1) / WSS / QUIC / RFC 5389 STUN / LAN & WAN P2P 直连引擎
  core-client/       Host & Client 会话状态机、VPS 目录发现、GeoIP 管理、设备信任库
  core-client-ffi/   基于 UniFFI 的 Android 跨语言桥接层
  relay-server/      零信任双通道 VPS 中继、内置 APNIC GeoIP 守卫、/v1/directory、热轮换
  sim-net/           确定性多跳弱网仿真器（RTT / 抖动 / 丢包 / 断网模拟）
  host-windows/      零 UAC Windows 原生主机端（DXGI / MF H.264 / 键鼠触控 / WebUI / 增强服务）
android/             Kotlin + Jetpack Compose (Material 3 + Liquid Glass) 原生安卓客户端
scripts/             Linux VPS / Windows 主机端安装脚本、Android FFI 构建与 APNIC 规则更新脚本
docs/                系统架构与通信协议规范
```

## 架构与协议文档

- [系统架构文档 (`docs/ARCHITECTURE.md`)](docs/ARCHITECTURE.md)
- [通信与加密协议 (`docs/PROTOCOL.md`)](docs/PROTOCOL.md)

## 许可证

本项目采用 **MIT OR Apache-2.0** 双重许可协议。
