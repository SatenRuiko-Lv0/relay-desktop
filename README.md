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
    Phone["Android 客户端<br/>Liquid Glass · MediaCodec · Direct Touch"]
    Host["Windows 主机端<br/>零 UAC · DXGI · 硬件 H.264 · 可选增强服务"]
    VPS["自建 Linux VPS 中继<br/>GeoIP 握手前静默拦截 · /v1/directory · 密文转发"]

    Phone <-->|"优先自动直连（双通道 QUIC E2EE）<br/>LAN 直连 > P2P IPv6 > P2P IPv4 (RFC 5389 STUN)"| Host
    Phone <-->|"失败或切网 2.5~4s 无感回退<br/>极速中继 (RPT1 / WSS / QUIC)"| VPS
    VPS <-->|"双通道分离：Control 优先 + Media 流"| Host
```

---

## 核心特性（v1.0.0）

### 1. 智能 P2P 自动直连（LAN / IPv6 / IPv4）与无感回退极速中继
- **多层级自动择优**：`LAN 局域网直连（RFC1918/ULA）` > `公网 IPv6 直连` > `公网 IPv4 双向打洞` > `极速中继`。
- **内置零依赖 RFC 5389 STUN 引擎**：并行探测自建 RPS STUN 与公共 IPv4/IPv6 STUN 节点，自动识别 Cone / Symmetric NAT 类型；复用持久化 UDP Demux Socket 保留 NAT 洞口，候选地址多轮回退不丢端口。
- **控制 + 媒体双通道分离与无缝切换**：独立 Control 通道（3 级优先级队列，鼠键零队头阻塞）与 Media 通道（超额时延 BDP 拥塞控制，按 `LAN 直连` / `P2P WAN` / `中继` 分级动态码率）。
- **无感容灾与切网恢复**：Wi-Fi ↔ 5G 切换自动触发 Android `ConnectivityManager.NetworkCallback` 刷新候选并重探；P2P 链路断流 2.5–4s 内自动静默回退至极速中继（含闲置中继 Media 自动重开与瞬时 IDR 恢复），会话全程不断连。
- **极简双模式网络交互**：告别繁杂协议选项，双端统一精简为 **`智能直连（推荐）`** 与 **`仅走中继`** 两种模式，支持会话中实时热切换。

### 2. 零信任双层端到端加密（E2EE）
- **第一层（中继准入）**：256-bit `relay_token` 常量时间鉴权 + TLS 证书 SHA-256 指纹锁定（打包为一条 `rp-cfg://v1/...` 个人密钥 URI，随时支持在线热轮换）。
- **第二层（会话端到端加密）**：Ed25519 设备身份长期钉扎 + 每次会话独立协商的临时 **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** 动态密钥。VPS 中继全程仅转发不透明密文，无法窥探任何画面、输入与剪贴板内容。

### 3. VPS 地域访问策略（Built-in APNIC GeoIP，握手前静默丢弃）
- **精确中国大陆（CN）规则库**：内置官方 APNIC 合并 CIDR 表（仅中国大陆 IP 归类为 `CN`，港澳台按海外处理），零外部网络 API 依赖、微秒级二分查找。
- **开箱即用的智能默认（`auto`）**：
  - 部署在**海外 VPS** → 自动生效 **`拦截中国大陆 IP（block_cn）`**；
  - 部署在**中国大陆 VPS** → 自动生效 **`拦截海外 IP（block_non_cn）`**；
  - 本地回环 / 私网 / 局域网 / 白名单 CIDR 始终自动放行，避免测试与运维锁死。
- **握手前静默丢弃（零指纹泄露）**：受限 IP 在 TCP/TLS 握手、QUIC 握手（IPv4 & IPv6）及私有 STUN 探测前直接静默丢弃，不返回任何 TLS 证书或协议响应。
- **双端实时在线热切换**：Windows WebUI 与 Android 设置页均可实时查看节点区域、拦截计数并热修改策略（原子持久化至 `relay.toml`），内置防自锁二次确认弹窗。

### 4. 个人 VPS 统一密钥 & 全量设备审计
- 在 Windows 与 Android 粘贴同一条个人 VPS 密钥（`rp-cfg://v1/...`），主机端自动上报至 `/v1/directory`，手机端 **「电脑」** 页秒级自动发现，一键加密直控，告别 5 分钟过期配对码。
- Windows 端内置完整设备审计与黑白名单（查看设备名、Ed25519 设备指纹、连接次数、在线状态），支持一键 **踢出 / 拉黑 / 解封 / 移除**。

### 5. 免提权 Windows 主机端（`relay-host-app.exe`）
- **零 UAC 即装即用**：单用户免管理员权限运行（`%LOCALAPPDATA%\RelayDesktop\relay-host-app.exe`），系统托盘常驻、支持 `HKCU` 开机自启。
- **极致低占用管线**：DXGI 桌面采集 + Media Foundation 硬件 H.264 编码 + 静态画面零带宽过滤 + 无连接时 0Hz 休眠零渲染；原生硬件光标同步、隐私黑屏模式与多显示器实时切换。
- **可选一键系统级增强服务（`RelayDesktopService`）**：按需启用后自动将受保护副本部署至 `%ProgramData%\RelayDesktop\service` 并配置强 SDDL 命名管道，支持远程点击/关闭管理员权限窗口（如任务管理器、UAC 界面）与锁屏（Winlogon）一键自动解锁。

### 6. Apple iOS 26 风格 Liquid Glass 安卓端
- **全应用液态玻璃设计**：Android 13+ 启用 AGSL 实时光学折射玻璃材质，Android 8–12 自动优雅降级为通透水晶玻璃，全栈适配横屏投屏边栏、控制抽屉、HUD 与虚拟鼠标。
- **顺手直观的远程触控体系**：
  - 默认原生直触操控 + 随时呼出紧凑液态玻璃 **环形虚拟鼠标**；
  - 显式 **双指画面放大** 开关（默认关闭，杜绝误触）；
  - 左上滑出自定义快捷键栏（锁屏免确认、重启/关机二次防误触确认）+ 左侧边缘一键切屏（`屏1 / 屏2`）；
  - 纯自动双向剪贴板同步 + 原生输入法直连（兼容拼音退格与长按连删）；
  - 本地 `AndroidKeyStore` AES-256-GCM 安全加密凭据，支持 **锁屏界面一键自动解锁**。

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

**防火墙放行**：放行 **TCP `9443`**（Raw TCP + WSS）与 **UDP `9444`**（QUIC + STUN）；**TCP `9445`** 仅监听 `127.0.0.1` 供本机运维使用。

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
