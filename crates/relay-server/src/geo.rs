use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::config::RelayConfig;

static EMBEDDED_GEO_CN_BIN: &[u8] = include_bytes!("../assets/geo_cn_data.bin");
const GEO_BIN_MAGIC: &[u8; 4] = b"CNIP";
static DEFAULT_CN_TABLE: OnceLock<Arc<CnIpTable>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GeoPolicyMode {
    #[default]
    Auto,
    BlockCn,
    BlockNonCn,
    AllowAll,
}

impl GeoPolicyMode {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::BlockCn => 1,
            Self::BlockNonCn => 2,
            Self::AllowAll => 3,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::BlockCn,
            2 => Self::BlockNonCn,
            3 => Self::AllowAll,
            _ => Self::Auto,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::BlockCn => "block_cn",
            Self::BlockNonCn => "block_non_cn",
            Self::AllowAll => "allow_all",
        }
    }
}

impl fmt::Display for GeoPolicyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GeoPolicyMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim() {
            "auto" => Ok(Self::Auto),
            "block_cn" => Ok(Self::BlockCn),
            "block_non_cn" => Ok(Self::BlockNonCn),
            "allow_all" => Ok(Self::AllowAll),
            other => bail!(
                "invalid geo_policy '{other}' (expected auto, block_cn, block_non_cn, or allow_all)"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VpsRegion {
    Cn,
    Overseas,
    Local,
}

impl VpsRegion {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Cn => 0,
            Self::Overseas => 1,
            Self::Local => 2,
        }
    }

    pub const fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Cn,
            1 => Self::Overseas,
            _ => Self::Local,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cn => "cn",
            Self::Overseas => "overseas",
            Self::Local => "local",
        }
    }
}

impl fmt::Display for VpsRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeoPolicyStatus {
    pub configured: GeoPolicyMode,
    pub effective: GeoPolicyMode,
    pub vps_region: VpsRegion,
    pub blocked_count: u64,
    pub cn_v4_ranges: usize,
    pub cn_v6_ranges: usize,
}

/// Canonicalizes IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) into `IpAddr::V4`.
#[inline]
pub fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(v4) => IpAddr::V4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
    }
}

/// Returns `true` for addresses that MUST always bypass GeoIP filtering:
/// loopback (`127.0.0.0/8`, `::1`), RFC1918 (`10/8`, `172.16/12`, `192.168/16`),
/// RFC6598 CGNAT (`100.64/10`), link-local (`169.254/16`, `fe80::/10`), and ULA (`fc00::/7`).
pub fn is_exempt_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => {
            let oct = v4.octets();
            let is_cgnat = oct[0] == 100 && (oct[1] & 0xC0) == 64;
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || is_cgnat
        }
        IpAddr::V6(v6) => {
            let seg0 = v6.segments()[0];
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            v6.is_loopback() || is_link_local || is_ula
        }
    }
}

enum CidrRange {
    V4(u32, u32),
    V6(u128, u128),
}

fn cidr_v4(v4: std::net::Ipv4Addr, prefix: u8) -> CidrRange {
    let val = u32::from(v4);
    let (start, end) = if prefix == 0 {
        (0, u32::MAX)
    } else {
        let mask = u32::MAX << (32 - prefix);
        let s = val & mask;
        (s, s | !mask)
    };
    CidrRange::V4(start, end)
}

fn parse_cidr_entry(raw: &str) -> Result<CidrRange> {
    let trimmed = raw.trim();
    if let Some((ip_part, prefix_part)) = trimmed.split_once('/') {
        let prefix: u8 = prefix_part
            .trim()
            .parse()
            .with_context(|| format!("invalid CIDR prefix length in '{trimmed}'"))?;
        let ip: IpAddr = ip_part
            .trim()
            .parse()
            .with_context(|| format!("invalid IP address in CIDR '{trimmed}'"))?;
        match ip {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    bail!("IPv4 prefix length {prefix} > 32 in '{trimmed}'");
                }
                Ok(cidr_v4(v4, prefix))
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    bail!("IPv6 prefix length {prefix} > 128 in '{trimmed}'");
                }
                if let Some(v4) = v6.to_ipv4_mapped() {
                    if prefix < 96 {
                        bail!("IPv4-mapped IPv6 CIDR prefix length {prefix} < 96 in '{trimmed}'");
                    }
                    Ok(cidr_v4(v4, prefix - 96))
                } else {
                    let val = u128::from(v6);
                    let (start, end) = if prefix == 0 {
                        (0, u128::MAX)
                    } else {
                        let mask = u128::MAX << (128 - prefix);
                        let s = val & mask;
                        (s, s | !mask)
                    };
                    Ok(CidrRange::V6(start, end))
                }
            }
        }
    } else {
        let ip: IpAddr = trimmed
            .parse()
            .with_context(|| format!("invalid IP/CIDR entry '{trimmed}'"))?;
        match canonical_ip(ip) {
            IpAddr::V4(v4) => {
                let v = u32::from(v4);
                Ok(CidrRange::V4(v, v))
            }
            IpAddr::V6(v6) => {
                let v = u128::from(v6);
                Ok(CidrRange::V6(v, v))
            }
        }
    }
}

fn merge_v4_intervals(mut raw: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    raw.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(raw.len());
    for (s, e) in raw {
        if let Some((_, last_end)) = out.last_mut() {
            if s <= last_end.saturating_add(1) {
                *last_end = (*last_end).max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

fn merge_v6_intervals(mut raw: Vec<(u128, u128)>) -> Vec<(u128, u128)> {
    raw.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut out: Vec<(u128, u128)> = Vec::with_capacity(raw.len());
    for (s, e) in raw {
        if let Some((_, last_end)) = out.last_mut() {
            if s <= last_end.saturating_add(1) {
                *last_end = (*last_end).max(e);
                continue;
            }
        }
        out.push((s, e));
    }
    out
}

pub type V4Intervals = Vec<(u32, u32)>;
pub type V6Intervals = Vec<(u128, u128)>;
pub type ParsedCidrRanges = (V4Intervals, V6Intervals);

/// Parses and merges CIDR strings (`a.b.c.d/p`, `v6/p`, or bare IPs) into disjoint IPv4/IPv6 intervals.
pub fn parse_cidr_list(cidrs: &[String]) -> Result<ParsedCidrRanges> {
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for entry in cidrs {
        let line = entry.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        match parse_cidr_entry(line)? {
            CidrRange::V4(s, e) => v4.push((s, e)),
            CidrRange::V6(s, e) => v6.push((s, e)),
        }
    }
    Ok((merge_v4_intervals(v4), merge_v6_intervals(v6)))
}

#[inline]
fn contains_u32(ranges: &[(u32, u32)], val: u32) -> bool {
    let idx = ranges.partition_point(|&(start, _)| start <= val);
    idx > 0 && val <= ranges[idx - 1].1
}

#[inline]
fn contains_u128(ranges: &[(u128, u128)], val: u128) -> bool {
    let idx = ranges.partition_point(|&(start, _)| start <= val);
    idx > 0 && val <= ranges[idx - 1].1
}

/// Sorted, disjoint IPv4/IPv6 interval table for Mainland China (`CN`, excluding HK/MO/TW).
#[derive(Debug, Clone)]
pub struct CnIpTable {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

impl CnIpTable {
    /// Returns the shared process-wide embedded APNIC Mainland China table.
    pub fn embedded() -> Arc<Self> {
        Arc::clone(DEFAULT_CN_TABLE.get_or_init(|| {
            Arc::new(
                Self::from_bin_bytes(EMBEDDED_GEO_CN_BIN)
                    .expect("embedded geo_cn_data.bin must be valid CNIP interval table"),
            )
        }))
    }

    /// Parses the `CNIP` binary interval table format:
    /// `b"CNIP" + v4_count(u32 LE) + v6_count(u32 LE) + v4[(start_le, end_le)] + v6[(start_le, end_le)]`.
    pub fn from_bin_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 12 {
            bail!("geo_cn_data.bin too short ({} bytes)", bytes.len());
        }
        if &bytes[..4] != GEO_BIN_MAGIC {
            bail!("invalid geo_cn_data.bin magic");
        }
        let v4_count = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        let v6_count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let v4_bytes = v4_count
            .checked_mul(8)
            .context("v4_count overflow in geo_cn_data.bin")?;
        let v6_bytes = v6_count
            .checked_mul(32)
            .context("v6_count overflow in geo_cn_data.bin")?;
        let expected_len = 12usize
            .checked_add(v4_bytes)
            .and_then(|n| n.checked_add(v6_bytes))
            .context("total length overflow in geo_cn_data.bin")?;
        if bytes.len() != expected_len {
            bail!(
                "geo_cn_data.bin length mismatch: expected {expected_len}, got {}",
                bytes.len()
            );
        }

        let mut offset = 12usize;
        let mut v4 = Vec::with_capacity(v4_count);
        for _ in 0..v4_count {
            let start = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
            let end = u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap());
            if start > end {
                bail!("unsorted v4 interval in geo_cn_data.bin");
            }
            if let Some(&(_, prev_end)) = v4.last() {
                if start <= prev_end {
                    bail!("overlapping or unsorted v4 intervals in geo_cn_data.bin");
                }
            }
            v4.push((start, end));
            offset += 8;
        }

        let mut v6 = Vec::with_capacity(v6_count);
        for _ in 0..v6_count {
            let start = u128::from_le_bytes(bytes[offset..offset + 16].try_into().unwrap());
            let end = u128::from_le_bytes(bytes[offset + 16..offset + 32].try_into().unwrap());
            if start > end {
                bail!("unsorted v6 interval in geo_cn_data.bin");
            }
            if let Some(&(_, prev_end)) = v6.last() {
                if start <= prev_end {
                    bail!("overlapping or unsorted v6 intervals in geo_cn_data.bin");
                }
            }
            v6.push((start, end));
            offset += 32;
        }

        Ok(Self { v4, v6 })
    }

    /// Parses a newline-delimited CIDR text override (`a.b.c.d/p` or `v6/p`, ignoring `#` comments)
    /// and merges overlapping/adjacent ranges into a sorted disjoint interval table.
    pub fn from_cidr_str(text: &str) -> Result<Self> {
        let mut raw_v4 = Vec::new();
        let mut raw_v6 = Vec::new();
        for (idx, line) in text.lines().enumerate() {
            let stripped = line.split('#').next().unwrap_or("").trim();
            if stripped.is_empty() {
                continue;
            }
            match parse_cidr_entry(stripped)
                .with_context(|| format!("line {} of CN CIDR override", idx + 1))?
            {
                CidrRange::V4(s, e) => raw_v4.push((s, e)),
                CidrRange::V6(s, e) => raw_v6.push((s, e)),
            }
        }
        let v4 = merge_v4_intervals(raw_v4);
        let v6 = merge_v6_intervals(raw_v6);
        if v4.is_empty() && v6.is_empty() {
            bail!("CN CIDR override contains zero valid CIDR ranges");
        }
        Ok(Self { v4, v6 })
    }

    /// Loads `cn_cidr_path` if configured (replacing the embedded table), or returns [`Self::embedded`].
    pub fn load_with_override(cn_cidr_path: Option<&Path>) -> Result<Arc<Self>> {
        match cn_cidr_path {
            Some(path) => {
                let raw = std::fs::read_to_string(path).with_context(|| {
                    format!("failed to read cn_cidr_path {}", path.display())
                })?;
                let parsed = Self::from_cidr_str(&raw).with_context(|| {
                    format!("failed to parse cn_cidr_path {}", path.display())
                })?;
                Ok(Arc::new(parsed))
            }
            None => Ok(Self::embedded()),
        }
    }

    pub fn v4_count(&self) -> usize {
        self.v4.len()
    }

    pub fn v6_count(&self) -> usize {
        self.v6.len()
    }

    /// Returns `true` iff `ip` falls inside a Mainland China (`CN`) IP range (after unwrapping
    /// IPv4-mapped IPv6 `::ffff:a.b.c.d`). HK/MO/TW and all non-CN ranges return `false`.
    pub fn is_cn_ip(&self, ip: IpAddr) -> bool {
        match canonical_ip(ip) {
            IpAddr::V4(v4) => contains_u32(&self.v4, u32::from(v4)),
            IpAddr::V6(v6) => contains_u128(&self.v6, u128::from(v6)),
        }
    }
}

fn is_public_routable_ip(ip: IpAddr) -> bool {
    let canon = canonical_ip(ip);
    let is_unspec = match canon {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_multicast() || v4.is_broadcast(),
        IpAddr::V6(v6) => v6.is_unspecified() || v6.is_multicast(),
    };
    !is_unspec && !is_exempt_ip(canon)
}

fn parse_public_host_literal(trimmed: &str) -> (Option<IpAddr>, &str) {
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);

    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return (Some(ip), unbracketed);
    }
    if let Ok(sa) = trimmed.parse::<SocketAddr>() {
        return (Some(sa.ip()), unbracketed);
    }
    let host_only = if trimmed.starts_with('[') || !trimmed.contains(':') {
        unbracketed
    } else if let Some((h, _port)) = trimmed.rsplit_once(':') {
        h.strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(h)
    } else {
        unbracketed
    };
    (None, host_only)
}

fn classify_ip_region(ip: IpAddr, table: &CnIpTable) -> VpsRegion {
    if !is_public_routable_ip(ip) {
        VpsRegion::Local
    } else if table.is_cn_ip(ip) {
        VpsRegion::Cn
    } else {
        VpsRegion::Overseas
    }
}

/// Resolves whether `public_host` resides in Mainland China, Overseas, or Local/LAN.
/// Returns `None` if DNS resolution fails (distinguishing DNS outages from local IPs).
pub fn resolve_vps_region(public_host: &str, table: &CnIpTable) -> Option<VpsRegion> {
    let trimmed = public_host.trim();
    if trimmed.is_empty() {
        return Some(VpsRegion::Local);
    }
    let (literal, host_only) = parse_public_host_literal(trimmed);
    if let Some(ip) = literal {
        return Some(classify_ip_region(ip, table));
    }
    let addrs = (host_only, 0u16).to_socket_addrs().ok()?;
    for sa in addrs {
        if is_public_routable_ip(sa.ip()) {
            return Some(classify_ip_region(sa.ip(), table));
        }
    }
    Some(VpsRegion::Local)
}

/// Async non-blocking DNS region detection for server startup/background refresh.
/// Returns `None` on DNS lookup failure so callers can retry loudly instead of failing open silently.
pub async fn detect_vps_region_async(public_host: &str, table: &CnIpTable) -> Option<VpsRegion> {
    let trimmed = public_host.trim();
    if trimmed.is_empty() {
        return Some(VpsRegion::Local);
    }
    let (literal, host_only) = parse_public_host_literal(trimmed);
    if let Some(ip) = literal {
        return Some(classify_ip_region(ip, table));
    }
    let addrs = tokio::net::lookup_host((host_only, 0u16)).await.ok()?;
    for sa in addrs {
        if is_public_routable_ip(sa.ip()) {
            return Some(classify_ip_region(sa.ip(), table));
        }
    }
    Some(VpsRegion::Local)
}

/// Detects whether the relay server's `public_host` resides in Mainland China, Overseas, or Local/LAN.
pub fn detect_vps_region(public_host: &str, table: &CnIpTable) -> VpsRegion {
    resolve_vps_region(public_host, table).unwrap_or(VpsRegion::Local)
}

struct GeoConfigPersister {
    config: Arc<Mutex<RelayConfig>>,
    config_path: Option<PathBuf>,
}

impl GeoConfigPersister {
    fn persist_mode(&self, mode: GeoPolicyMode, configured_mode: &AtomicU8) -> Result<()> {
        let mut guard = self.config.lock().unwrap();
        if let Some(ref path) = self.config_path {
            let mut next = match RelayConfig::load(path) {
                Ok(disk) => disk,
                Err(_) => guard.clone(),
            };
            next.geo_policy = mode;
            next.write_atomic(path)?;
            guard.geo_policy = mode;
        } else {
            guard.geo_policy = mode;
        }
        // Hold config mutex across BOTH atomic disk persistence AND in-memory atomic update so
        // concurrent `set_geo_policy` calls can never desync `relay.toml` and live memory.
        configured_mode.store(mode.as_u8(), Ordering::Release);
        Ok(())
    }
}

/// Thread-safe lock-free GeoIP admission guard evaluated before TCP/TLS/QUIC handshakes.
pub struct GeoAccessGuard {
    configured_mode: AtomicU8,
    blocked_count: AtomicU64,
    vps_region: AtomicU8,
    table: Arc<CnIpTable>,
    allow_v4: Vec<(u32, u32)>,
    allow_v6: Vec<(u128, u128)>,
    persister: Option<GeoConfigPersister>,
}

impl GeoAccessGuard {
    pub fn new(
        configured: GeoPolicyMode,
        vps_region: VpsRegion,
        table: Arc<CnIpTable>,
        allow_cidrs: &[String],
    ) -> Result<Self> {
        let (allow_v4, allow_v6) = parse_cidr_list(allow_cidrs)?;
        Ok(Self {
            configured_mode: AtomicU8::new(configured.as_u8()),
            blocked_count: AtomicU64::new(0),
            vps_region: AtomicU8::new(vps_region.as_u8()),
            table,
            allow_v4,
            allow_v6,
            persister: None,
        })
    }

    pub fn default_local() -> Self {
        Self {
            configured_mode: AtomicU8::new(GeoPolicyMode::Auto.as_u8()),
            blocked_count: AtomicU64::new(0),
            vps_region: AtomicU8::new(VpsRegion::Local.as_u8()),
            table: CnIpTable::embedded(),
            allow_v4: Vec::new(),
            allow_v6: Vec::new(),
            persister: None,
        }
    }

    pub fn load_table_for_config(cfg: &RelayConfig, config_path: Option<&Path>) -> Result<Arc<CnIpTable>> {
        let resolved_cidr_path = cfg.cn_cidr_path.as_deref().map(|raw| {
            let p = Path::new(raw);
            if p.is_absolute() {
                p.to_path_buf()
            } else if let Some(cfg_p) = config_path {
                cfg_p
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .join(p)
            } else {
                p.to_path_buf()
            }
        });
        CnIpTable::load_with_override(resolved_cidr_path.as_deref())
    }

    pub fn from_config(cfg: &RelayConfig, config_path: Option<&Path>) -> Result<Self> {
        let table = Self::load_table_for_config(cfg, config_path)?;
        let region = detect_vps_region(&cfg.public_host, &table);
        Self::new(cfg.geo_policy, region, table, &cfg.geo_allow_cidrs)
    }

    pub fn with_persister(
        mut self,
        config: Arc<Mutex<RelayConfig>>,
        config_path: Option<PathBuf>,
    ) -> Self {
        self.persister = Some(GeoConfigPersister {
            config,
            config_path,
        });
        self
    }

    pub fn table(&self) -> &Arc<CnIpTable> {
        &self.table
    }

    pub fn configured_mode(&self) -> GeoPolicyMode {
        GeoPolicyMode::from_u8(self.configured_mode.load(Ordering::Acquire))
    }

    pub fn vps_region(&self) -> VpsRegion {
        VpsRegion::from_u8(self.vps_region.load(Ordering::Acquire))
    }

    pub fn set_vps_region(&self, region: VpsRegion) {
        self.vps_region.store(region.as_u8(), Ordering::Release);
    }

    pub fn blocked_count(&self) -> u64 {
        self.blocked_count.load(Ordering::Relaxed)
    }

    pub fn effective_mode(&self) -> GeoPolicyMode {
        match (self.configured_mode(), self.vps_region()) {
            (GeoPolicyMode::Auto, VpsRegion::Overseas) => GeoPolicyMode::BlockCn,
            (GeoPolicyMode::Auto, VpsRegion::Cn) => GeoPolicyMode::BlockNonCn,
            (GeoPolicyMode::Auto, VpsRegion::Local) => GeoPolicyMode::AllowAll,
            (explicit, _) => explicit,
        }
    }

    fn is_in_allowlist(&self, ip: IpAddr) -> bool {
        match canonical_ip(ip) {
            IpAddr::V4(v4) => contains_u32(&self.allow_v4, u32::from(v4)),
            IpAddr::V6(v6) => contains_u128(&self.allow_v6, u128::from(v6)),
        }
    }

    /// Evaluates whether a peer `ip` is permitted to initiate a TCP/TLS/QUIC connection.
    /// Increments `blocked_count` on rejection.
    pub fn is_allowed(&self, ip: IpAddr) -> bool {
        let effective = self.effective_mode();
        if matches!(effective, GeoPolicyMode::AllowAll | GeoPolicyMode::Auto) {
            return true;
        }
        if is_exempt_ip(ip) || self.is_in_allowlist(ip) {
            return true;
        }
        let allowed = match effective {
            GeoPolicyMode::BlockCn => !self.table.is_cn_ip(ip),
            GeoPolicyMode::BlockNonCn => self.table.is_cn_ip(ip),
            GeoPolicyMode::AllowAll | GeoPolicyMode::Auto => true,
        };
        if !allowed {
            self.blocked_count.fetch_add(1, Ordering::Relaxed);
        }
        allowed
    }

    /// Atomically updates live GeoIP policy mode in memory.
    pub fn set_mode(&self, mode: GeoPolicyMode) {
        self.configured_mode.store(mode.as_u8(), Ordering::Release);
    }

    /// Updates live GeoIP policy mode AND persists it atomically to `relay.toml` if configured.
    pub fn set_mode_and_persist(&self, mode: GeoPolicyMode) -> Result<GeoPolicyStatus> {
        if let Some(ref persister) = self.persister {
            persister.persist_mode(mode, &self.configured_mode)?;
        } else {
            self.set_mode(mode);
        }
        Ok(self.status())
    }

    pub fn status(&self) -> GeoPolicyStatus {
        GeoPolicyStatus {
            configured: self.configured_mode(),
            effective: self.effective_mode(),
            vps_region: self.vps_region(),
            blocked_count: self.blocked_count(),
            cn_v4_ranges: self.table.v4_count(),
            cn_v6_ranges: self.table.v6_count(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cn_ip_table_distinguishes_mainland_cn_from_hk_mo_tw_and_overseas() {
        let table = CnIpTable::embedded();
        assert!(table.v4_count() > 3_000);
        assert!(table.v6_count() > 1_000);

        // Mainland China DNS / Cloud IPs + IPv4-mapped IPv6
        for cn in [
            "223.5.5.5",
            "114.114.114.114",
            "2400:3200::1",
            "::ffff:223.5.5.5",
            "::ffff:114.114.114.114",
        ] {
            let ip: IpAddr = cn.parse().unwrap();
            assert!(table.is_cn_ip(ip), "expected CN IP: {cn}");
        }

        // HK / MO / TW / JP / US + IPv6 must NOT be classified as Mainland CN
        for overseas in [
            "202.45.84.58",         // HK (HKU)
            "168.95.1.1",           // TW (HiNet)
            "202.175.3.3",          // MO (CTM)
            "210.130.1.1",          // JP
            "8.8.8.8",              // US
            "1.1.1.1",              // AU/Global Anycast
            "2001:4860:4860::8888", // Google IPv6
            "::ffff:8.8.8.8",
        ] {
            let ip: IpAddr = overseas.parse().unwrap();
            assert!(!table.is_cn_ip(ip), "expected non-CN IP: {overseas}");
        }
    }

    #[test]
    fn exempt_ips_and_auto_effective_mode_matrix() {
        for ex in [
            "127.0.0.1",
            "127.10.20.30",
            "::1",
            "10.0.0.1",
            "172.16.5.4",
            "172.31.255.254",
            "192.168.1.100",
            "100.64.0.1",
            "100.127.255.254",
            "169.254.10.20",
            "fe80::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "::ffff:100.64.1.2",
        ] {
            assert!(is_exempt_ip(ex.parse().unwrap()), "expected exempt: {ex}");
        }
        assert!(!is_exempt_ip("100.128.0.1".parse().unwrap()));
        assert!(!is_exempt_ip("172.32.0.1".parse().unwrap()));
        assert!(!is_exempt_ip("8.8.8.8".parse().unwrap()));
        assert!(!is_exempt_ip("223.5.5.5".parse().unwrap()));

        let table = CnIpTable::embedded();
        assert_eq!(detect_vps_region("127.0.0.1", &table), VpsRegion::Local);
        assert_eq!(detect_vps_region("192.168.1.50", &table), VpsRegion::Local);
        assert_eq!(detect_vps_region("223.5.5.5", &table), VpsRegion::Cn);
        assert_eq!(detect_vps_region("8.8.8.8", &table), VpsRegion::Overseas);
        assert_eq!(
            detect_vps_region("[2400:3200::1]", &table),
            VpsRegion::Cn
        );
        assert_eq!(
            detect_vps_region("[2001:4860:4860::8888]", &table),
            VpsRegion::Overseas
        );

        let guard_overseas =
            GeoAccessGuard::new(GeoPolicyMode::Auto, VpsRegion::Overseas, Arc::clone(&table), &["223.5.5.5/32".into()])
                .unwrap();
        assert_eq!(guard_overseas.effective_mode(), GeoPolicyMode::BlockCn);
        assert!(guard_overseas.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(guard_overseas.is_allowed("202.45.84.58".parse().unwrap()));
        assert!(guard_overseas.is_allowed("127.0.0.1".parse().unwrap()));
        // Explicitly allowlisted CN IP passes:
        assert!(guard_overseas.is_allowed("223.5.5.5".parse().unwrap()));
        // Non-allowlisted CN IP blocked:
        assert!(!guard_overseas.is_allowed("114.114.114.114".parse().unwrap()));
        assert!(!guard_overseas.is_allowed("::ffff:114.114.114.114".parse().unwrap()));
        assert_eq!(guard_overseas.blocked_count(), 2);

        // Live toggle to AllowAll immediately permits previously blocked CN IPs:
        guard_overseas.set_mode(GeoPolicyMode::AllowAll);
        assert_eq!(guard_overseas.effective_mode(), GeoPolicyMode::AllowAll);
        assert!(guard_overseas.is_allowed("114.114.114.114".parse().unwrap()));

        let guard_cn =
            GeoAccessGuard::new(GeoPolicyMode::Auto, VpsRegion::Cn, Arc::clone(&table), &[])
                .unwrap();
        assert_eq!(guard_cn.effective_mode(), GeoPolicyMode::BlockNonCn);
        assert!(guard_cn.is_allowed("223.5.5.5".parse().unwrap()));
        assert!(guard_cn.is_allowed("192.168.1.1".parse().unwrap()));
        assert!(!guard_cn.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(!guard_cn.is_allowed("202.45.84.58".parse().unwrap()));
        assert_eq!(guard_cn.blocked_count(), 2);

        let guard_local =
            GeoAccessGuard::new(GeoPolicyMode::Auto, VpsRegion::Local, table, &[]).unwrap();
        assert_eq!(guard_local.effective_mode(), GeoPolicyMode::AllowAll);
        assert!(guard_local.is_allowed("8.8.8.8".parse().unwrap()));
        assert!(guard_local.is_allowed("223.5.5.5".parse().unwrap()));
        assert_eq!(guard_local.blocked_count(), 0);
    }

    #[test]
    fn custom_cidr_override_parses_comments_and_merges_intervals() {
        let raw = "\
            # comment line\n\
            \n\
            203.0.113.0/25 # lower half\n\
            203.0.113.128/25 # adjacent upper half merges into /24\n\
            2001:db8:1::/48\n\
        ";
        let tbl = CnIpTable::from_cidr_str(raw).unwrap();
        assert_eq!(tbl.v4_count(), 1);
        assert_eq!(tbl.v6_count(), 1);
        assert!(tbl.is_cn_ip("203.0.113.42".parse().unwrap()));
        assert!(tbl.is_cn_ip("203.0.113.200".parse().unwrap()));
        assert!(!tbl.is_cn_ip("223.5.5.5".parse().unwrap()));
        assert!(tbl.is_cn_ip("2001:db8:1::1234".parse().unwrap()));
    }

    #[test]
    fn from_config_loads_relative_cn_cidr_override_and_detects_region() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("relay.toml");
        std::fs::write(dir.path().join("custom_cn.txt"), "198.51.100.0/24\n").unwrap();

        let cfg = RelayConfig {
            wss_listen: "127.0.0.1:9443".parse().unwrap(),
            quic_listen: "127.0.0.1:9444".parse().unwrap(),
            admin_listen: "127.0.0.1:9445".parse().unwrap(),
            public_host: "198.51.100.10".into(),
            wss_path: "/v1/connect".into(),
            relay_token: "tok".into(),
            admin_secret: "adm".into(),
            cert_path: "relay.crt".into(),
            key_path: "relay.key".into(),
            tls_sha256_hex: "00".repeat(32),
            allow_insecure_local: false,
            allow_non_loopback_admin: false,
            default_room_id: "room1".into(),
            geo_policy: GeoPolicyMode::Auto,
            geo_allow_cidrs: vec!["8.8.4.4/32".into()],
            cn_cidr_path: Some("custom_cn.txt".into()),
            noise_only: false,
            noise_priv_hex: None,
            noise_pub_hex: None,
        };

        let guard = GeoAccessGuard::from_config(&cfg, Some(&cfg_path)).unwrap();
        assert_eq!(guard.vps_region(), VpsRegion::Cn);
        assert_eq!(guard.effective_mode(), GeoPolicyMode::BlockNonCn);
        assert!(guard.is_allowed("198.51.100.99".parse().unwrap()));
        assert!(guard.is_allowed("8.8.4.4".parse().unwrap()));
        assert!(!guard.is_allowed("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn ipv4_mapped_cidr_and_concurrent_persist_consistency() {
        // P2-2: Valid `::ffff:x.x.x.x/<96..=128>` maps to IPv4 `/<0..=32>`; `< 96` rejected.
        let (v4, v6) = parse_cidr_list(&[
            "::ffff:223.5.5.0/120".into(),
            "::ffff:198.51.100.7/128".into(),
        ])
        .unwrap();
        assert!(v6.is_empty());
        assert!(contains_u32(
            &v4,
            u32::from("223.5.5.42".parse::<std::net::Ipv4Addr>().unwrap())
        ));
        assert!(contains_u32(
            &v4,
            u32::from("198.51.100.7".parse::<std::net::Ipv4Addr>().unwrap())
        ));
        assert!(!contains_u32(
            &v4,
            u32::from("223.5.6.1".parse::<std::net::Ipv4Addr>().unwrap())
        ));
        assert!(parse_cidr_list(&["::ffff:223.5.5.0/64".into()]).is_err());

        // P1-4: Concurrent `set_mode_and_persist` never leaves disk `relay.toml` out of sync with memory.
        let dir = tempfile::tempdir().unwrap();
        let cfg_path = dir.path().join("relay.toml");
        let cfg = RelayConfig {
            wss_listen: "127.0.0.1:9443".parse().unwrap(),
            quic_listen: "127.0.0.1:9444".parse().unwrap(),
            admin_listen: "127.0.0.1:9445".parse().unwrap(),
            public_host: "8.8.8.8".into(),
            wss_path: "/v1/connect".into(),
            relay_token: "tok".into(),
            admin_secret: "adm".into(),
            cert_path: "relay.crt".into(),
            key_path: "relay.key".into(),
            tls_sha256_hex: "00".repeat(32),
            allow_insecure_local: false,
            allow_non_loopback_admin: false,
            default_room_id: "room1".into(),
            geo_policy: GeoPolicyMode::Auto,
            geo_allow_cidrs: vec![],
            cn_cidr_path: None,
            noise_only: false,
            noise_priv_hex: None,
            noise_pub_hex: None,
        };
        cfg.write_atomic(&cfg_path).unwrap();
        let shared_cfg = Arc::new(Mutex::new(cfg.clone()));
        let guard = Arc::new(
            GeoAccessGuard::from_config(&cfg, Some(&cfg_path))
                .unwrap()
                .with_persister(shared_cfg, Some(cfg_path.clone())),
        );

        let mut threads = Vec::new();
        for tid in 0..6 {
            let g = Arc::clone(&guard);
            threads.push(std::thread::spawn(move || {
                for step in 0..15 {
                    let mode = if (tid + step) % 2 == 0 {
                        GeoPolicyMode::BlockCn
                    } else {
                        GeoPolicyMode::AllowAll
                    };
                    g.set_mode_and_persist(mode).unwrap();
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        let disk_cfg = RelayConfig::load(&cfg_path).unwrap();
        assert_eq!(disk_cfg.geo_policy, guard.configured_mode());
    }
}
