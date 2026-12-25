# 通信协议与流控规范 (Protocol Specification — v1.1.2)

> 本文档对应 **`relay-desktop` v1.1.2** 实际线格式与运行时策略，覆盖默认单端口 **`9444/UDP` `Noise-IKpsk2` 真 0-RTT 协议**、兼容 **`9443/TCP` `RPT1`/WSS/QUIC**、解耦配置 URI、E2EE 握手与身份钉扎、GF(256) RS-FEC + TX Pacing、以及 `VideoContinuityGuard` 与 excess-delay QoS。

---

## 1. 分层模型

```text
+------------------------------------------------------------------------+
| 应用层：视频/音频 / 键鼠 / 触控 / 光标 / 剪贴板 / 锁屏 / 监控列表 / 预览 |
+------------------------------------------------------------------------+
| 端到端加密 (E2EE)：Ed25519 身份钉扎 + X25519 会话协商 +                |
|   AES-256-GCM (优先硬件加速) 或 ChaCha20-Poly1305 AEAD                 |
+------------------------------------------------------------------------+
| 统一内层帧：20 字节定长头 (Big-Endian) + Postcard 载荷 + 16B AEAD Tag   |
+------------------------------------------------------------------------+
| 传输复用：                                                              |
|   • 默认：Noise-IKpsk2 0-RTT (9444/UDP, <=1150B, Stream 0/1 + DGRAM)   |
|   • 兼容：RPT1 Raw TCP / WSS / QUIC (9443/TCP + 9444/UDP)               |
|   • 直连：LAN / RFC 5389+私有 STUN / IPv6 P2P QUIC 升级                 |
+------------------------------------------------------------------------+
```

**零信任原则**：`relay-server` 仅处理路由、鉴权、GeoIP 与中继转发；所有会话内层帧均为双端 E2EE 密文，中继无法解密画面或输入。

---

## 2. 配置与配对 URI 规范

| URI 前缀 | 含义 | 说明 |
| :--- | :--- | :--- |
| `rp-key://v1/` | **推荐**解耦中继密钥 | `base64url_nopad(server_noise_pub[32] || psk[32])`；与域名/端口彻底解耦，可自由修改 DNS 域名而无需重签。 |
| `rp-udp://v1/` | 组合 Noise-UDP 地址 | `rp-udp://v1/<host:port>#<b64(S_pub||PSK)>`，默认端口 `9444`。 |
| `rp-cfg://v1/` | 历史兼容中继配置 | `postcard` 序列化的端点配置（含旧版 TLS/TCP/WSS/QUIC 参数）。 |
| `rp-pair://v1/` | 配对捆绑包 | 含设备配对所需元数据。 |

- **个人 VPS 自动登记**：使用公开标记 `VPSKEY` 时，密码学证明秘密严格通过 `HKDF-SHA256(salt="VPSKEY", ikm=relay_token, info="relay-desktop-vps-auto-enroll-v1")` 派生，仅知晓标记字符串无法绕过校验。
- **凭据迁移（v1.1.1）**：Android `FileCredentialStore` 支持从 v1.0.0 `LegacyPersistedCredentialStateV1` 无损自动迁移，无需清除应用数据。

---

## 3. 默认传输：单端口 `9444/UDP` `Noise-IKpsk2` 真 0-RTT

外层 UDP 报文硬上限 **`NOISE_UDP_MAX_PACKET_BYTES = 1150` 字节**，确保在 `mihomo TUN` + `VLESS XUDP` 链路下不分片。

### 3.1 外层包格式
- **`0x10` (`PKT_INIT_0RTT`)**：
  `type(1) | client_sid(4) | client_ephem_pub(32) | mac1(16) | AEAD(ts_ms(8) | flags(4) | early_payload<=960B)`
  - 服务端在执行任何 X25519 DH 或状态分配之前，先对 `mac1` 做常量时间校验；未授权、畸形或重放报文直接 **0 字节静默丢弃**。
  - 0-RTT 防重放：±`30s` 时间戳窗口 + `65s` 有界 `client_ephem_pub` 去重缓存（上限 `16,384` 条）。
  - `early_payload` 可直接承载 `"DIR:"` JSON 目录 RPC 或 `"RP"` 会话注册，实现真 0-RTT 建连。
- **`0x11` (`PKT_INIT_RESP`)**：
  `type(1) | client_sid(4) | server_sid(4) | server_ephem_pub(32) | AEAD(server_ts_ms(8) | early_resp)`
- **`0x12` (`PKT_DATA`)**：
  `type(1) | remote_sid(4) | pkt_nonce(8) | AEAD(inner_type(1) | payload)`
  - 使用 **`SlidingNonceWindow`**（256 包滑动窗口防重放）与按方向独立的 `ChaCha20-Poly1305` 会话密钥。
  - 合法 AEAD 解密自动触发 **NAT 漫游**（更新对端 `SocketAddr`）。
- **私有 STUN 反射（同端口复用）**：
  请求 `[0x00, 'R', 'P', 'S']`（12B，受 GeoIP 管控），响应 `[0x01, 'R', 'P', 'S']` + `txid` + IPv4/IPv6 + port。

### 3.2 内层复用类型（`inner_type`）
| 值 | 常量 | 用途与关键参数 |
| :--- | :--- | :--- |
| `0x01` | `NOISE_INNER_REL_DATA` | 选择性 ACK 可靠流分片（最大 `1080B`）；`stream 0` = Control / `DIR:` 目录，`stream 1` = 可靠媒体头与 `>96 KiB` 关键帧（含 `reliable_barrier`，最长等待 `400 ms`）。 |
| `0x02` | `NOISE_INNER_REL_ACK` | `stream_id(1) + cum_ack(4) + sack_bits(8) + rx_loss_permille(2)`；回传 **E2E 丢包率遥测（‰）** 驱动自适应 FEC。 |
| `0x03` | `NOISE_INNER_MEDIA_DGRAM` | 低延迟媒体数据报（最大 `1100B`），承载 GF(256) RS-FEC 数据/校验分片。 |
| `0x04` | `NOISE_INNER_KEEPALIVE` | 心跳保活（客户端每 `5s` 发送）；**v1.1.1 起服务端在会话与目录循环中均原样回显**，客户端空闲超时 **`45s`**，中继空闲超时 **`70s`**。 |
| `0x05` | `NOISE_INNER_CLOSE` | 会话关闭/空闲退出前主动发送，通知对端快速回收状态。 |

### 3.3 自适应 GF(256) RS-FEC 与 TX 突发 Pacing
- **`FecMode`**：`Auto`（默认：干净链路 0% 冗余，实测丢包 > 0.5% 时自适应提升至 15%–25%）、`Always`、`Off`。
- **TX Pacing**：
  - 客户端 (`crates/core-transport/src/noise_udp.rs`)：`NOISE_TX_BURST_PKTS = 6`，间隔 `1 ms`，队列上限 `MAX_PACED_TX_PKTS = 1024`（满载优先丢弃不可靠数据报，保留可靠包）。
  - 中继 (`crates/relay-server/src/noise_udp.rs`)：`RELAY_TX_BURST_PKTS = 8`，间隔 `1 ms`，队列上限 `MAX_RELAY_PACED_PKTS = 1024`。

---

## 4. 兼容传输：`RPT1` Raw TCP（`9443/TCP`）与 WSS / `/v1/directory`

- **`RPT1` 协议魔数**（`crates/core-proto/src/relay.rs`）：
  - `RPT1`：客户端/被控端首包魔数（与 TLS `0x16` 区分，同端口复用 Raw TCP 与 WSS）。
  - `RPN1`：服务端挑战 + 反射公网 TCP 地址。
  - `RPR1`：HMAC 认证注册包。
  - `RR`：`RelayReply` 应答；`reason` 字段向后兼容附加 `;rpt-ka=1`（支持 0 长度 `[0, 0, 0, 0]` Control 保活探测吞并）与 `;peer_conn_id=<id>`。
  - `RPS1`：36B 服务端互认证 HMAC 证明（`magic(4) + server_mac(32)`）。
- **在线目录**：Noise-UDP 模式下复用 `stream 0` `DIR:` JSON RPC；兼容模式下使用 `/v1/directory`。平台字段 `platform` 支持 `"windows"` 与 `"android"`。

---

## 5. 端到端加密（E2EE）与身份钉扎

1. **长期身份**：双端持有 **Ed25519** 身份密钥对并做设备 ID 钉扎校验（防中间人及中继伪造）。
2. **2-RTT 会话密钥交换**：`AuthHello` (`0x08`) -> `AuthChallenge` (`0x09`) -> `AuthConfirm` (`0x0A`)（失败返回 `AuthReject` `0x0B`）。
3. **密码套件协商**：
   - 客户端若支持硬件加速，置位 `FLAG_AUTH_HELLO_AES256GCM (0x02)`。
   - 被控端选中则置位 `FLAG_AUTH_CHALLENGE_AES256GCM (0x01)`，否则回退 `ChaCha20-Poly1305`。
   - 方向密钥严格隔离（`Control` / `Media` × `H2C` / `C2H`），载荷反序列化启用 `serde_bounded` 防堆放大。

---

## 6. 核心二进制帧格式（Wire Framing）

所有 E2EE 业务帧采用统一的 **20 字节定长包头**（大端序 Big-Endian）+ 变长载荷（密文末尾紧跟 **16 字节 AEAD Tag**）：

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
|              Encrypted Payload + 16B AEAD Tag                 |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

### 6.1 `FrameType` 注册表（与 `crates/core-proto/src/frame.rs` 一致）

| 值 | 名称 | 通道 | 说明 |
| :--- | :--- | :--- | :--- |
| `0x01` | `VideoConfig` | Media | 视频解码配置（`Flags bit0=1` 表示双屏纵向图集 `832x1024`） |
| `0x02` | `VideoFrame` | Media | 视频帧（`Flags bit0=1` 表示 IDR 关键帧） |
| `0x03` | `AudioConfig` | Media | Opus 音频配置 |
| `0x04` | `AudioFrame` | Media | Opus 音频帧（上限 `64 KiB`） |
| `0x08`–`0x0D` | `AuthHello`/`Challenge`/`Confirm`/`Reject`/`PairRequest`/`PairResponse` | Control | 认证与配对握手（唯一允许在认证前明文/Mode A 出现的控制帧；`AuthHello bit0=1` 表示只读预览会话） |
| `0x10` | `PingPong` | Control | RTT 探测（`Flags bit0=0 Ping, 1 Pong`） |
| `0x11` | `MediaAck` | Control | 解码反馈（含接收与解码延迟指标） |
| `0x12` | `RequestIdr` | Control | 关键帧请求（区分 `Initial` / `Recovery`） |
| `0x13`–`0x15` | `LanCandidates` / `LanProbe` / `LanProbeAck` | Control/UDP | 直连候选与 UDP 探测 |
| `0x20`–`0x26` | `MouseMoveRel` / `Abs` / `Button` / `Wheel` / `TouchEvent` / `KeyEvent` / `UnicodeText` | Control | 键鼠、多点触控（<=10指）与 UTF-8 文本注入 |
| `0x30`–`0x32` | `CursorState` / `CursorImage` / `ClipboardSync` | Control | 120Hz 本地光标状态/位图与双向剪贴板 |
| `0x40`–`0x47` | `DisplayConfig` / `QualityConfig` / `MonitorList` / `SwitchMonitor` / `RequestMonitors` / `SystemAction` / `HostLockState` / `SessionModeConfig` | Control | 显示、画质、多屏切换、系统控制、锁屏状态与会话模式 |

---

## 7. v1.1.2 媒体连续性与流控（取代 v0.1 固定阈值模型）

1. **Excess-Delay QoS (`crates/core-proto/src/flow.rs`)**：
   - 基于相对基准 RTT 的排队超额延迟（excess delay）与发送停滞时间动态划分 `FlowTier`，避免高 RTT 但无拥塞的跨国链路误触发降帧（并在传输切换时重置基准防止漂移）。
2. **`VideoContinuityGuard` (`crates/core-client/src/client_session.rs`)**：
   - 维护期望 `vseq` 与有界乱序缓冲（`VIDEO_REORDER_WINDOW = 6` 帧，最大等待 `VIDEO_REORDER_HOLD = 45 ms`）。
   - **硬性保证**：丢包造成的断序 P 帧绝不送入 `MediaCodec`，超时后立即进入 `awaiting_idr` 并触发带冷却窗口的 `RequestIdr`，彻底消除持续花屏。
   - 切换传输层时清空乱序缓冲并强制等待新 IDR。
3. **被控端 GOP 安全队列 (`crates/host-windows/src/pipeline.rs`)**：
   - `push_gop_safe` 在发送队列满时绝不驱逐 IDR，优先丢弃新到达 P 帧或回收尾部 P 帧以保全关键帧完整送达。
4. **自适应 IDR 冷却**：
   - 区分初始化/切屏重建 IDR（立即放行）与弱网恢复 IDR（按 `EWMA RTT` 自适应冷却，避免单次抖动引发 IDR 风暴）。

---

## 8. 传输选路与自动降级

1. **默认路径**：采用 **`Noise-IKpsk2` 0-RTT (`9444/UDP`)**，配合 RFC 8305 Happy Eyeballs（IPv6 优先，IPv4 `120 ms` 并发）及 `5 min` 热地址缓存。
2. **机会式直连升级**：会话建立后交换 LAN 与私有 STUN/IPv6 反射候选地址（过滤 `198.18.0.0/15` 虚拟网卡）；探测成功后切换至 P2P `QUIC` 媒体路径，断开则无感回落中继。
3. **兼容模式**：针对旧版 `rp-cfg://v1/` 节点保留 `Auto` / `RawTcp` (`RPT1`) / `ForceWss` / `ForceQuic` 选择逻辑与独立路由缓存。
