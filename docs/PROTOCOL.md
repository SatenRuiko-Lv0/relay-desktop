# 通信协议与流控规范 (Protocol Specification v0.1)

> 本协议专为**“跨代理双通道 TCP/WSS”与“直连 QUIC”双栈统一运行**而设计。核心理念：借鉴 `scrcpy` 的极简帧头实现零冗余传输、借鉴 `Signal/Noise` 思路实现中继不可见的端到端加密（E2EE）、借鉴 `WebRTC/Parsec` 实现针对 TCP 隧道的主动弃帧流控。

---

## 1. 分层模型

```text
+---------------------------------------------------------------+
|  应用语义层：视频帧 / 音频帧 / 键鼠 / 触控 / 光标 / 剪贴板 / 流控 |
+---------------------------------------------------------------+
|  端到端加密层 (E2EE)：X25519 密钥协商 + ChaCha20-Poly1305 AEAD  |
+---------------------------------------------------------------+
|  逻辑双通道层：Channel 0 (Control 控制流) / Channel 1 (Media 媒体流) |
+---------------------------------------------------------------+
|  中继信令封装层 (仅 Relay 可见)：RoomID + Role + ChannelID      |
+---------------------------------------------------------------+
|  可插拔传输层 (Transport)：WSS (双连接) | QUIC (多流/Datagram) |
+---------------------------------------------------------------+
```

- **中继服务器（Relay）零信任原则**：Relay 仅解析最外层的“房间号 + 角色（Host/Client）+ 通道类型（Control/Media）+ 鉴权 Token”，所有内层载荷均为端到端密文，Relay 无法窥探画面或任何输入操作。

---

## 2. 中继接入与房间配对握手（Relay Handshake）

无论是 `WSS`（`wss://relay.yourdomain.com/v1/connect`）还是 `QUIC`，客户端建立连接后的**第 1 个消息**为明文（受外层 TLS 保护）中继注册包：

```text
+--------+----------+-----------+------------+-------------+
| Magic  | Version  | Role (1B) | Channel(1B)| PayloadLen  |
| 2B     | 1B (0x01)| 0=Host    | 0=Control  | 2B (u16 BE) |
| "RP"   |          | 1=Client  | 1=Media    |             |
+--------+----------+-----------+------------+-------------+
| RelayRegisterPayload (Postcard/JSON 序列化):              |
|  - room_id: String (设备唯一标识，如 16字节随机Hex)         |
|  - relay_token: String (防止公开中继被白嫖的访问令牌)        |
|  - conn_id: u64 (将同一会话的 Control 和 Media 两条流绑定)  |
+----------------------------------------------------------+
```

- **配对逻辑**：
  1. Windows Host 启动后先用 `Role=Host, Channel=Control` 挂起长连接待命（低功耗心跳），**无需提前建立媒体通道**。
  2. Android Client 发起连接（`Role=Client, Channel=Control`），Relay 将双方 `Control` 流桥接，并通知 Host “有客户端接入”。
  3. 双方完成 E2EE 握手并认证访问口令后，各自再建立 `Channel=Media` 连接（在 QUIC 下则是开启第 2 条双向 Stream），正式开始串流。
  4. **单会话独占或踢下线策略**：新 Client 验证通过后自动顶掉旧会话，释放旧编码器资源。

---

## 3. 端到端加密握手（E2EE Handshake）

双端 Control 通道打通后，立即执行 **2-RTT 轻量认证密钥交换**（防中间人攻击，即使中继被攻破也无法解密）：

1. **Client → Host (`AuthHello`)**：发送临时公钥 $E_{c\_pub}$（X25519） + 32 字节随机挑战 `nonce_c` + 客户端能力列表（支持 HEVC/H.264/AV1、屏幕物理宽高、刷新率、DPI）。
2. **Host → Client (`AuthChallenge`)**：
   - 计算共享密钥 $K = \text{HKDF-SHA256}(\text{X25519}(E_{h\_priv}, E_{c\_pub}), \text{PreSharedPairingKey})$；
   - 发送临时公钥 $E_{h\_pub}$ + 随机 `nonce_h` + 用会话密钥加密的认证标签 `MAC`。
3. **Client → Host (`AuthConfirm`)**：校验 `MAC` 后回复确认加密包。此后 Control 与 Media 通道的所有帧统一使用 **ChaCha20-Poly1305** 加密（各自独立派生方向密钥 `k_h2c_ctrl`, `k_c2h_ctrl`, `k_h2c_media`, `k_c2h_media` + 单调递增 64-bit `nonce` 防重放）。

---

## 4. 核心二进制帧格式（Wire Framing）

所有经过 E2EE 加密的业务消息，均遵循统一的 **16 字节定长包头 + 变长载荷**（大端序 Big-Endian），保证零拷贝友好与极速解析：

```text
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|  FrameType(1B)|   Flags (1B)  |          Reserved (2B)        |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          SeqId (4B u32)                       |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                    Timestamp / PTS (8B u64 μs)                |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      PayloadLength (4B u32)                   |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                  Encrypted Payload + 16B AEAD Tag             |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```
*(注：完整头为 20 字节固定对齐；AEAD 认证标签 16 字节紧跟密文末尾。)*

### 4.1 `FrameType` 定义

#### 媒体通道 (`Channel = Media`)
| 值 | 名称 | 说明 |
| :--- | :--- | :--- |
| `0x01` | `VIDEO_CONFIG` | 视频解码配置包（H.264 SPS/PPS 或 H.265 VPS/SPS/PPS、宽、高、编码器 ID） |
| `0x02` | `VIDEO_FRAME` | 单帧裸视频 NAL Unit（`Flags bit0=1` 表示 IDR 关键帧） |
| `0x03` | `AUDIO_CONFIG` | Opus 音频配置（采样率 48kHz、声道数） |
| `0x04` | `AUDIO_FRAME` | 单帧 10ms/20ms Opus 音频包 |

#### 控制通道 (`Channel = Control`)
| 值 | 名称 | 方向 | 说明 |
| :--- | :--- | :--- | :--- |
| `0x10` | `PING` / `PONG` | 双向 | 精确 RTT 探测与保活心跳（每 2 秒一次） |
| `0x11` | `MEDIA_ACK` | C → H | 媒体帧接收/解码反馈（`last_decoded_seq`, `decode_ms`, `recv_queue_depth`） |
| `0x12` | `REQUEST_IDR` | C → H | 客户端请求立即插入关键帧（解码异常或弱网恢复后） |
| `0x20` | `MOUSE_MOVE_REL` | C → H | 相对鼠标移动 `(dx: i16, dy: i16)`（触控板模式主力） |
| `0x21` | `MOUSE_MOVE_ABS` | C → H | 绝对坐标移动 `(x_norm: u16, y_norm: u16)`（0~65535 归一化，直点模式） |
| `0x22` | `MOUSE_BUTTON` | C → H | 鼠标按键 `(button: Left/Right/Mid/X1/X2, action: Down/Up)` |
| `0x23` | `MOUSE_WHEEL` | C → H | 高精度平滑滚轮 `(delta_x: i16, delta_y: i16)` |
| `0x24` | `TOUCH_EVENT` | C → H | 多点触控透传（支持最多 10 指的 `pointer_id`, `action`, `x_norm`, `y_norm`） |
| `0x25` | `KEY_EVENT` | C → H | 物理扫描码按键 `(scancode: u16, modifiers: u8, action: Down/Up)` |
| `0x26` | `UNICODE_TEXT` | C → H | UTF-8 文本直接注入（解决手机中文输入法直输电脑痛点） |
| `0x30` | `CURSOR_STATE` | H → C | 光标位置同步 + 可见性 + `cursor_hash`（支持本地 120Hz 光标渲染） |
| `0x31` | `CURSOR_IMAGE` | H → C | 光标图标 RGBA 位图 + 热点 `(hotspot_x, hotspot_y)`（仅在哈希未缓存时发送） |
| `0x32` | `CLIPBOARD_SYNC` | 双向 | UTF-8 文本双向剪贴板同步（带防循环标记） |
| `0x40` | `DISPLAY_CONFIG` | C → H | 请求切换目标分辨率、刷新率、是否启用虚拟屏、是否开启隐私熄屏 |
| `0x41` | `QUALITY_CONFIG` | C → H | 用户手动设定画质偏好（目标码率上下限、编码格式 HEVC/H.264、帧率上限） |
| `0x45` | `SYSTEM_ACTION` | C → H | 远程系统控制（锁屏 `LockScreen`、重启 `Restart`、关机 `Shutdown`、锁屏一键解锁 `UnlockScreen`、查询状态 `QueryLockState`） |
| `0x46` | `HOST_LOCK_STATE` | H → C | 被控端锁屏状态、系统增强服务就绪状态及 UIPI 高权限窗口拦截提示 |

---

## 5. 针对纯 TCP/WSS 跨国代理的“主动弃帧流控算法”

在 WSS（TCP）模式下，发送端必须防止**缓冲膨胀（Bufferbloat）**，核心状态机如下：

1. **指标采集**（Windows Host 实时维护）：
   - `in_flight_frames = last_sent_video_seq - last_decoded_video_seq`（在途未解码帧数）
   - `send_stall_ms`（最近一次写入底层 Transport Socket 的等待耗时）
   - `rtt_ms`（控制通道 Ping/Pong 滑动平均 RTT）
2. **三段式决策**：
   - **绿色（顺畅）**：`in_flight_frames <= 3` 且 `send_stall_ms < 15ms`
     - 逐步缓慢探测回升码率（每次 +5%，直至用户设定的 `max_bitrate`）。
   - **黄色（轻度拥塞）**：`in_flight_frames` 在 `4 ~ 7` 或 `send_stall_ms >= 20ms`
     - 立即将编码器目标码率下调 **25%**（最低不低于 `min_bitrate`，例如 1.5 Mbps），不丢帧，画面略微变柔和但保持丝滑。
   - **红色（严重拥塞 / 蜂窝信号瞬断）**：`in_flight_frames >= 8` 或 `send_stall_ms >= 80ms`
     - **立刻启动主动弃帧**：跳过后续编码与发送（丢弃中间 P-Frame），码率降至安全低位；
     - 待在途队列排空（`in_flight_frames <= 2`）后，强制编码器输出 **1 帧 IDR 关键帧**，瞬间追平实时画面。

---

## 6. 传输层自动选路与回退策略（Auto Transport）

客户端连接一台已配对设备时，支持 3 种模式配置：
- **`Auto`（默认）**：
  1. 若携带了局域网地址，先并行发起 `LAN` 探测（超时 150ms）；
  2. 若走公网/中继，优先发起 `QUIC` 连接（超时 500ms）；
  3. 若 `QUIC` 超时（常见于仅转发 TCP 的代理或屏蔽 UDP 的网络），**立刻无缝回退到 `WSS` 双通道**，并在本次网络环境下缓存偏好 10 分钟避免每次等待。
- **`ForceWss`（代理专用模式）**：跳过所有 UDP/QUIC 探测，0ms 等待直接走 443 WSS 双通道（适合长期处于 `VLESS + REALITY` 代理环境）。
- **`ForceQuic`（直连极速模式）**：强制走 QUIC，用于局域网或高速直连宽带。
