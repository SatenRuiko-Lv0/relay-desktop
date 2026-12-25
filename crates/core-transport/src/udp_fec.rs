//! Pure-Rust GF(256) Cauchy Reed-Solomon FEC framing and bounded reassembly for
//! unreliable RFC 9221 QUIC datagram media transport (VideoFrame + AudioFrame).
//!
//! Wire format (`UDP_FEC_HEADER_LEN = 14` bytes):
//! - `[0..2]`: magic `[0x52, 0x44]` (`"RD"`)
//! - `[2]`: flags (`bit0 = is_parity`, `bit1 = high_redundancy`)
//! - `[3]`: `data_k` (`1..=96`)
//! - `[4]`: `parity_m` (`0..=24`)
//! - `[5]`: `shard_idx` (`0..data_k` for data shards, `0..parity_m` for parity shards)
//! - `[6..10]`: `msg_id` (`u32` big-endian)
//! - `[10..14]`: `msg_len` (`u32` big-endian, `1..=UDP_FEC_MAX_MSG_BYTES`)

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;

pub const UDP_FEC_MAGIC: [u8; 2] = [0x52, 0x44]; // "RD"
pub const UDP_FEC_HEADER_LEN: usize = 14;
pub const UDP_FEC_MAX_DATA_SHARDS: usize = 96;
pub const UDP_FEC_MAX_PARITY_SHARDS: usize = 24;
pub const UDP_FEC_MAX_MSG_BYTES: usize = 96 * 1024;
const UDP_FEC_FLAG_PARITY: u8 = 0x01;
const UDP_FEC_FLAG_HIGH_REDUNDANCY: u8 = 0x02;

const MAX_INFLIGHT_MSGS: usize = 64;
const COMPLETED_RING_CAP: usize = 128;
const INFLIGHT_MAX_AGE: Duration = Duration::from_millis(600);
const MAX_BEHIND_HIGHEST_COMPLETED: u32 = 64;

/// Precomputed GF(256) log/exp + 256×256 multiply tables with primitive polynomial `0x11D`
/// (`x^8+x^4+x^3+x^2+1`).
struct GfTables {
    exp: [u8; 512],
    log: [u8; 256],
    mul: Box<[[u8; 256]; 256]>,
}

fn gf_tables() -> &'static GfTables {
    static TABLES: OnceLock<GfTables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = [0u8; 512];
        let mut log = [0u8; 256];
        let mut x: u16 = 1;
        for i in 0..255usize {
            exp[i] = x as u8;
            exp[i + 255] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1;
            if (x & 0x100) != 0 {
                x ^= 0x11D;
            }
        }
        exp[510] = exp[0];
        exp[511] = exp[1];
        let mut mul = Box::new([[0u8; 256]; 256]);
        for a in 1..=255usize {
            let log_a = log[a] as usize;
            let row = &mut mul[a];
            for b in 1..=255usize {
                row[b] = exp[log_a + log[b] as usize];
            }
        }
        GfTables { exp, log, mul }
    })
}

#[inline]
fn gf_inv(a: u8) -> u8 {
    debug_assert_ne!(a, 0);
    let t = gf_tables();
    t.exp[255 - t.log[a as usize] as usize]
}

/// Cauchy encoding coefficient `1 / (x_r ^ y_c)` with disjoint sets `x_r = r` and
/// `y_c = 128 + c` (`r < 24`, `c < 96`) so `x_r ^ y_c` is strictly nonzero for every pair
/// and every square submatrix is guaranteed invertible over GF(256).
#[inline]
fn cauchy_coeff(parity_row: usize, data_col: usize) -> u8 {
    debug_assert!(parity_row < UDP_FEC_MAX_PARITY_SHARDS);
    debug_assert!(data_col < UDP_FEC_MAX_DATA_SHARDS);
    let x_r = parity_row as u8;
    let y_c = 128u8.wrapping_add(data_col as u8);
    gf_inv(x_r ^ y_c)
}

#[inline]
fn mul_acc_slice(dst: &mut [u8], src: &[u8], coeff: u8) {
    if coeff == 0 {
        return;
    }
    if coeff == 1 {
        for (d, &s) in dst.iter_mut().zip(src.iter()) {
            *d ^= s;
        }
        return;
    }
    let row = &gf_tables().mul[coeff as usize];
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d ^= row[s as usize];
    }
}

/// Splits `payload` into `data_k` equal-sized shards plus Cauchy RS parity shards governed by
/// `parity_pct` (`0` = zero parity overhead; `1..=30` = proportional parity shards).
pub fn encode_fec_datagrams_with_parity_pct(
    msg_id: u32,
    payload: &[u8],
    max_datagram_bytes: usize,
    parity_pct: u8,
) -> Option<Vec<Vec<u8>>> {
    if max_datagram_bytes < UDP_FEC_HEADER_LEN + 64 {
        return None;
    }
    let msg_len = payload.len();
    if msg_len == 0 || msg_len > UDP_FEC_MAX_MSG_BYTES {
        return None;
    }
    let max_shard_payload = max_datagram_bytes - UDP_FEC_HEADER_LEN;
    let data_k = msg_len.div_ceil(max_shard_payload);
    if data_k == 0 || data_k > UDP_FEC_MAX_DATA_SHARDS {
        return None;
    }
    let high_redundancy = parity_pct >= 25;
    let parity_m = if parity_pct == 0 {
        0
    } else if data_k == 1 {
        usize::from(parity_pct >= 15)
    } else {
        (data_k * usize::from(parity_pct.min(35)))
            .div_ceil(100)
            .clamp(1, UDP_FEC_MAX_PARITY_SHARDS)
    };

    // Equal-sized compact shards reduce last-shard zero padding while preserving exact `msg_len`.
    let shard_len = if data_k == 1 {
        msg_len
    } else {
        msg_len.div_ceil(data_k)
    };
    if shard_len > max_shard_payload {
        return None;
    }

    let base_flags = if high_redundancy {
        UDP_FEC_FLAG_HIGH_REDUNDANCY
    } else {
        0
    };
    let mut out = Vec::with_capacity(data_k + parity_m);
    let mut data_slices: Vec<&[u8]> = Vec::with_capacity(data_k);

    for i in 0..data_k {
        let mut pkt = Vec::with_capacity(UDP_FEC_HEADER_LEN + shard_len);
        pkt.extend_from_slice(&UDP_FEC_MAGIC);
        pkt.push(base_flags);
        pkt.push(data_k as u8);
        pkt.push(parity_m as u8);
        pkt.push(i as u8);
        pkt.extend_from_slice(&msg_id.to_be_bytes());
        pkt.extend_from_slice(&(msg_len as u32).to_be_bytes());

        let start = i * shard_len;
        let end = (start + shard_len).min(msg_len);
        let chunk = if start < end { &payload[start..end] } else { &[] };
        pkt.extend_from_slice(chunk);
        if chunk.len() < shard_len {
            pkt.resize(UDP_FEC_HEADER_LEN + shard_len, 0);
        }
        data_slices.push(chunk);
        out.push(pkt);
    }

    for r in 0..parity_m {
        let mut pkt = vec![0u8; UDP_FEC_HEADER_LEN + shard_len];
        pkt[0..2].copy_from_slice(&UDP_FEC_MAGIC);
        pkt[2] = base_flags | UDP_FEC_FLAG_PARITY;
        pkt[3] = data_k as u8;
        pkt[4] = parity_m as u8;
        pkt[5] = r as u8;
        pkt[6..10].copy_from_slice(&msg_id.to_be_bytes());
        pkt[10..14].copy_from_slice(&(msg_len as u32).to_be_bytes());

        let parity_dst = &mut pkt[UDP_FEC_HEADER_LEN..];
        for (c, &src) in data_slices.iter().enumerate() {
            if !src.is_empty() {
                let coeff = cauchy_coeff(r, c);
                mul_acc_slice(&mut parity_dst[..src.len()], src, coeff);
            }
        }
        out.push(pkt);
    }

    Some(out)
}

/// Splits `payload` into `data_k` equal-sized shards plus `parity_m` Cauchy RS parity shards,
/// each prefixed with the 14-byte FEC datagram header. Returns `None` if payload is empty,
/// exceeds `UDP_FEC_MAX_MSG_BYTES`, requires `> 96` shards, or `max_datagram_bytes` is too small.
pub fn encode_fec_datagrams(
    msg_id: u32,
    payload: &[u8],
    max_datagram_bytes: usize,
    high_redundancy: bool,
) -> Option<Vec<Vec<u8>>> {
    let parity_pct = if high_redundancy { 30 } else { 20 };
    encode_fec_datagrams_with_parity_pct(msg_id, payload, max_datagram_bytes, parity_pct)
}

/// Solves `A * X = B` in-place over GF(256) via Gauss-Jordan elimination where `A` is `m x m`
/// (row-major) and `B` holds `m` row slices of length `shard_len`. Returns `false` if singular.
fn solve_gf256_linear_system(a: &mut [u8], b: &mut [Vec<u8>], m: usize, shard_len: usize) -> bool {
    let tables = gf_tables();
    let mut pivot_b = vec![0u8; shard_len];
    for col in 0..m {
        let mut pivot_row = None;
        for row in col..m {
            if a[row * m + col] != 0 {
                pivot_row = Some(row);
                break;
            }
        }
        let pivot_row = match pivot_row {
            Some(r) => r,
            None => return false,
        };
        if pivot_row != col {
            for j in col..m {
                a.swap(col * m + j, pivot_row * m + j);
            }
            b.swap(col, pivot_row);
        }
        let pivot = a[col * m + col];
        if pivot != 1 {
            let inv = gf_inv(pivot);
            let inv_row = &tables.mul[inv as usize];
            for j in col..m {
                a[col * m + j] = inv_row[a[col * m + j] as usize];
            }
            for byte in &mut b[col][..shard_len] {
                *byte = inv_row[*byte as usize];
            }
        }
        if m == 1 {
            break;
        }
        pivot_b.copy_from_slice(&b[col][..shard_len]);
        for row in 0..m {
            if row == col {
                continue;
            }
            let factor = a[row * m + col];
            if factor == 0 {
                continue;
            }
            a[row * m + col] = 0;
            let fac_row = &tables.mul[factor as usize];
            for j in (col + 1)..m {
                let p_val = a[col * m + j];
                if p_val != 0 {
                    a[row * m + j] ^= fac_row[p_val as usize];
                }
            }
            for (d, &s) in b[row][..shard_len].iter_mut().zip(pivot_b.iter()) {
                *d ^= fac_row[s as usize];
            }
        }
    }
    true
}

struct InFlightMsg {
    data_k: usize,
    parity_m: usize,
    msg_len: usize,
    shard_len: usize,
    created_at: Instant,
    data_shards: Vec<Option<Vec<u8>>>,
    parity_shards: Vec<Option<Vec<u8>>>,
    received_data: usize,
    received_parity: usize,
}

impl InFlightMsg {
    fn try_reconstruct(&self) -> Option<Bytes> {
        if self.received_data + self.received_parity < self.data_k {
            return None;
        }
        // Fast path: every data shard arrived intact (zero matrix math).
        if self.received_data == self.data_k {
            let mut out = Vec::with_capacity(self.msg_len);
            for shard_opt in &self.data_shards {
                let shard = shard_opt.as_ref()?;
                let take = (self.msg_len - out.len()).min(shard.len());
                out.extend_from_slice(&shard[..take]);
                if out.len() >= self.msg_len {
                    break;
                }
            }
            return (out.len() == self.msg_len).then(|| Bytes::from(out));
        }

        // Recovery path: subtract known data shards from `m_lost` chosen parity rows, then
        // solve only the small `m_lost x m_lost` Cauchy submatrix over GF(256).
        let k = self.data_k;
        let missing_cols: Vec<usize> = self
            .data_shards
            .iter()
            .enumerate()
            .filter_map(|(c, opt)| opt.is_none().then_some(c))
            .collect();
        let m_lost = missing_cols.len();
        let mut matrix = vec![0u8; m_lost * m_lost];
        let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(m_lost);
        let mut row = 0usize;

        for (p_idx, p_opt) in self.parity_shards.iter().enumerate() {
            if row >= m_lost {
                break;
            }
            let Some(p_shard) = p_opt else {
                continue;
            };
            for (j, &miss_col) in missing_cols.iter().enumerate() {
                matrix[row * m_lost + j] = cauchy_coeff(p_idx, miss_col);
            }
            let mut acc = p_shard.clone();
            for (c, d_opt) in self.data_shards.iter().enumerate() {
                if let Some(d_shard) = d_opt {
                    mul_acc_slice(&mut acc[..self.shard_len], &d_shard[..self.shard_len], cauchy_coeff(p_idx, c));
                }
            }
            rhs.push(acc);
            row += 1;
        }
        if row < m_lost {
            return None;
        }
        if !solve_gf256_linear_system(&mut matrix, &mut rhs, m_lost, self.shard_len) {
            return None;
        }

        // Assemble final output using present data shards and the recovered `missing_cols`.
        let mut out = Vec::with_capacity(self.msg_len);
        let mut miss_idx = 0usize;
        for c in 0..k {
            let shard = if let Some(ref present) = self.data_shards[c] {
                present.as_slice()
            } else {
                let recovered = rhs[miss_idx].as_slice();
                miss_idx += 1;
                recovered
            };
            let take = (self.msg_len - out.len()).min(shard.len());
            out.extend_from_slice(&shard[..take]);
            if out.len() >= self.msg_len {
                break;
            }
        }
        (out.len() == self.msg_len).then(|| Bytes::from(out))
    }
}

/// Bounded zero-HoL-blocking FEC reassembler keeping at most `32` incomplete messages.
pub struct FecReassembler {
    inflight: HashMap<u32, InFlightMsg>,
    completed_ring: VecDeque<u32>,
    completed_set: HashSet<u32>,
    highest_completed: Option<u32>,
}

impl Default for FecReassembler {
    fn default() -> Self {
        Self::new()
    }
}

impl FecReassembler {
    pub fn new() -> Self {
        Self {
            inflight: HashMap::new(),
            completed_ring: VecDeque::new(),
            completed_set: HashSet::new(),
            highest_completed: None,
        }
    }

    fn is_completed(&self, msg_id: u32) -> bool {
        self.completed_set.contains(&msg_id)
    }

    fn mark_completed(&mut self, msg_id: u32) {
        self.inflight.remove(&msg_id);
        if self.completed_set.insert(msg_id) {
            if self.completed_ring.len() >= COMPLETED_RING_CAP {
                if let Some(evicted) = self.completed_ring.pop_front() {
                    self.completed_set.remove(&evicted);
                }
            }
            self.completed_ring.push_back(msg_id);
        }
        self.highest_completed = Some(match self.highest_completed {
            None => msg_id,
            Some(prev) => {
                // Wrapping-aware forward comparison.
                if msg_id.wrapping_sub(prev) < (u32::MAX / 2) {
                    msg_id
                } else {
                    prev
                }
            }
        });
    }

    fn is_too_stale(&self, msg_id: u32) -> bool {
        let Some(hi) = self.highest_completed else {
            return false;
        };
        let diff = hi.wrapping_sub(msg_id);
        diff > MAX_BEHIND_HIGHEST_COMPLETED && diff < (u32::MAX / 2)
    }

    fn evict_stale(&mut self, now: Instant) {
        let hi = self.highest_completed;
        self.inflight.retain(|&id, entry| {
            if now.saturating_duration_since(entry.created_at) > INFLIGHT_MAX_AGE {
                return false;
            }
            if let Some(h) = hi {
                let diff = h.wrapping_sub(id);
                if diff > MAX_BEHIND_HIGHEST_COMPLETED && diff < (u32::MAX / 2) {
                    return false;
                }
            }
            true
        });
    }

    /// Feeds one raw FEC datagram into the reassembler, returning the fully reconstructed
    /// payload bytes as soon as any `k` shards arrive for `msg_id`.
    pub fn push_datagram(&mut self, pkt: &[u8], now: Instant) -> Option<Bytes> {
        if pkt.len() <= UDP_FEC_HEADER_LEN || pkt[0..2] != UDP_FEC_MAGIC {
            return None;
        }
        let flags = pkt[2];
        let is_parity = (flags & UDP_FEC_FLAG_PARITY) != 0;
        let data_k = pkt[3] as usize;
        let parity_m = pkt[4] as usize;
        let shard_idx = pkt[5] as usize;
        let msg_id = u32::from_be_bytes([pkt[6], pkt[7], pkt[8], pkt[9]]);
        let msg_len = u32::from_be_bytes([pkt[10], pkt[11], pkt[12], pkt[13]]) as usize;
        let shard_payload = &pkt[UDP_FEC_HEADER_LEN..];

        if data_k == 0 || data_k > UDP_FEC_MAX_DATA_SHARDS || parity_m > UDP_FEC_MAX_PARITY_SHARDS {
            return None;
        }
        if msg_len == 0 || msg_len > UDP_FEC_MAX_MSG_BYTES {
            return None;
        }
        if is_parity {
            if shard_idx >= parity_m {
                return None;
            }
        } else if shard_idx >= data_k {
            return None;
        }
        let expected_shard_len = if data_k == 1 {
            msg_len
        } else {
            msg_len.div_ceil(data_k)
        };
        if shard_payload.len() != expected_shard_len {
            return None;
        }

        self.evict_stale(now);
        if self.is_completed(msg_id) || self.is_too_stale(msg_id) {
            return None;
        }

        // Zero-overhead fast path for single-shard messages.
        if data_k == 1 && !is_parity {
            self.mark_completed(msg_id);
            return Some(Bytes::copy_from_slice(shard_payload));
        }

        if !self.inflight.contains_key(&msg_id) && self.inflight.len() >= MAX_INFLIGHT_MSGS {
            if let Some(oldest_id) = self
                .inflight
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(&id, _)| id)
            {
                self.inflight.remove(&oldest_id);
            }
        }

        let entry = self.inflight.entry(msg_id).or_insert_with(|| InFlightMsg {
            data_k,
            parity_m,
            msg_len,
            shard_len: expected_shard_len,
            created_at: now,
            data_shards: vec![None; data_k],
            parity_shards: vec![None; parity_m],
            received_data: 0,
            received_parity: 0,
        });

        // Reject inconsistent metadata for the same msg_id.
        if entry.data_k != data_k
            || entry.parity_m != parity_m
            || entry.msg_len != msg_len
            || entry.shard_len != expected_shard_len
        {
            return None;
        }

        if is_parity {
            if entry.parity_shards[shard_idx].is_some() {
                return None;
            }
            entry.parity_shards[shard_idx] = Some(shard_payload.to_vec());
            entry.received_parity += 1;
        } else {
            if entry.data_shards[shard_idx].is_some() {
                return None;
            }
            entry.data_shards[shard_idx] = Some(shard_payload.to_vec());
            entry.received_data += 1;
        }

        let completed = entry.try_reconstruct();
        if completed.is_some() {
            self.mark_completed(msg_id);
        }
        completed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect()
    }

    #[test]
    fn single_shard_roundtrip_and_duplicate_suppression() {
        let now = Instant::now();
        let payload = make_payload(180);
        let dgrams = encode_fec_datagrams(1, &payload, 1200, true).unwrap();
        assert_eq!(dgrams.len(), 2, "single shard with high_redundancy duplicates once");

        let mut rx = FecReassembler::new();
        assert_eq!(rx.push_datagram(&dgrams[0], now).as_deref(), Some(payload.as_slice()));
        assert!(rx.push_datagram(&dgrams[1], now).is_none(), "duplicate parity must be ignored");

        // Losing data shard 0 still recovers immediately via parity shard 0
        let mut rx2 = FecReassembler::new();
        assert_eq!(rx2.push_datagram(&dgrams[1], now).as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn multi_shard_zero_loss_and_single_loss_recover() {
        let now = Instant::now();
        let payload = make_payload(14_321);
        let dgrams = encode_fec_datagrams(42, &payload, 1200, false).unwrap();
        let k = dgrams[0][3] as usize;
        let m = dgrams[0][4] as usize;
        assert!(k > 1 && m >= 1);

        // Zero loss
        let mut rx = FecReassembler::new();
        let mut out = None;
        for d in &dgrams[..k] {
            if let Some(b) = rx.push_datagram(d, now) {
                out = Some(b);
            }
        }
        assert_eq!(out.as_deref(), Some(payload.as_slice()));

        // Drop one data shard (middle), deliver remaining + 1 parity shard
        let mut rx_loss = FecReassembler::new();
        let mut recovered = None;
        for (idx, d) in dgrams.iter().enumerate() {
            if idx == k / 2 {
                continue;
            }
            if let Some(b) = rx_loss.push_datagram(d, now) {
                recovered = Some(b);
                break;
            }
        }
        assert_eq!(recovered.as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn burst_loss_of_mixed_data_and_parity_shards_recovers_with_high_redundancy() {
        let now = Instant::now();
        let payload = make_payload(28_777);
        let dgrams = encode_fec_datagrams(7, &payload, 1200, true).unwrap();
        let k = dgrams[0][3] as usize;
        let m = dgrams[0][4] as usize;
        assert!(m >= 4, "expected >=4 parity shards for ~29KB high-redundancy frame, got {m}");

        // Drop 4 data shards and 1 parity shard (within budget m)
        let mut rx = FecReassembler::new();
        let mut recovered = None;
        for (idx, d) in dgrams.iter().enumerate() {
            if idx == 0 || idx == 3 || idx == k / 2 || idx == k - 1 || idx == k + 1 {
                continue;
            }
            if let Some(b) = rx.push_datagram(d, now) {
                recovered = Some(b);
                break;
            }
        }
        assert_eq!(recovered.as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn rejects_corrupt_truncated_oversized_and_stale_packets() {
        let t0 = Instant::now();
        let mut rx = FecReassembler::new();
        assert!(rx.push_datagram(&[0u8; 5], t0).is_none());
        assert!(encode_fec_datagrams(1, &[], 1200, false).is_none());
        assert!(encode_fec_datagrams(1, &vec![0u8; UDP_FEC_MAX_MSG_BYTES + 1], 1200, false).is_none());
        assert!(encode_fec_datagrams(1, &make_payload(100), 30, false).is_none());

        let old_frame = encode_fec_datagrams(1, &make_payload(2500), 1200, false).unwrap();
        assert!(rx.push_datagram(&old_frame[0], t0).is_none());

        // Complete a much newer msg_id -> old_frame becomes stale and is evicted
        let new_frame = encode_fec_datagrams(70, &make_payload(500), 1200, false).unwrap();
        assert!(rx.push_datagram(&new_frame[0], t0).is_some());
        for d in &old_frame[1..] {
            assert!(rx.push_datagram(d, t0).is_none(), "stale frame must remain evicted");
        }

        // Age-based eviction after 600ms
        let aged = encode_fec_datagrams(71, &make_payload(2500), 1200, false).unwrap();
        assert!(rx.push_datagram(&aged[0], t0).is_none());
        let t_later = t0 + Duration::from_millis(650);
        assert!(rx.push_datagram(&aged[1], t_later).is_none());
        assert!(rx.push_datagram(&aged[2], t_later).is_none());
    }

    #[test]
    fn zero_parity_pct_emits_only_data_shards_and_reconstructs() {
        let payload = make_payload(5000);
        let dgrams = encode_fec_datagrams_with_parity_pct(7, &payload, 1100, 0).unwrap();
        let data_k = dgrams[0][3] as usize;
        let parity_m = dgrams[0][4] as usize;
        assert_eq!(parity_m, 0);
        assert_eq!(dgrams.len(), data_k);

        let mut rx = FecReassembler::new();
        let now = Instant::now();
        let mut out = None;
        for d in &dgrams {
            if let Some(b) = rx.push_datagram(d, now) {
                out = Some(b);
            }
        }
        assert_eq!(out.as_deref(), Some(payload.as_slice()));
    }

    #[test]
    fn single_shard_parity_15_pct_emits_recovery_shard_for_audio() {
        let audio = make_payload(120);
        let dgrams = encode_fec_datagrams_with_parity_pct(9, &audio, 1100, 15).unwrap();
        assert_eq!(dgrams.len(), 2, "1-shard audio at 15% parity must emit 1 parity shard");
        assert_eq!(dgrams[0][3], 1);
        assert_eq!(dgrams[0][4], 1);

        let mut rx = FecReassembler::new();
        let recovered = rx.push_datagram(&dgrams[1], Instant::now());
        assert_eq!(recovered.as_deref(), Some(audio.as_slice()));
    }

    #[test]
    fn submatrix_recovery_large_frame_scattered_loss() {
        let payload = make_payload(UDP_FEC_MAX_MSG_BYTES - 123);
        let dgrams = encode_fec_datagrams_with_parity_pct(55, &payload, 1100, 25).unwrap();
        let k = dgrams[0][3] as usize;
        assert!(k >= 80);
        let mut rx = FecReassembler::new();
        let now = Instant::now();
        let mut recovered = None;
        for (idx, d) in dgrams.iter().enumerate() {
            if matches!(idx, 0 | 17 | 42 | 63) {
                continue;
            }
            if let Some(b) = rx.push_datagram(d, now) {
                recovered = Some(b);
                break;
            }
        }
        assert_eq!(recovered.as_deref(), Some(payload.as_slice()));
    }
}
