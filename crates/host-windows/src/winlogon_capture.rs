//! On-demand live `winsta0\Winlogon` capture bridge using hardened Windows Named Shared Memory.
//!
//! While the interactive Windows console session is locked, the non-elevated host cannot capture
//! the secure desktop directly. When a remote client is connected and the session is locked,
//! `RelayDesktopService` spawns `--winlogon-capture-worker` on `winsta0\Winlogon`, which writes
//! double-buffered BGRA frames (~15 fps, clamped to aspect-preserving even `<= 1920x1080`) into
//! `Global\RelayDesktopWinlogonShm` protected by `PIPE_SDDL` (LocalSystem/Admins RW, Interactive
//! User Medium integrity read-only).

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::capture::{CaptureBounds, CapturedFrame};

pub const WINLOGON_SHM_NAME: &str = r"Global\RelayDesktopWinlogonShm";
pub const WINLOGON_STOP_EVENT_NAME: &str = r"Global\RelayDesktopWinlogonStop";
pub const WINLOGON_SHM_MAGIC: u32 = 0x524C_574C; // "RLWL"
pub const WINLOGON_SHM_VERSION: u32 = 1;
pub const WINLOGON_MAX_WIDTH: u32 = 1920;
pub const WINLOGON_MAX_HEIGHT: u32 = 1080;
pub const WINLOGON_SLOT_CAP_BYTES: usize = (WINLOGON_MAX_WIDTH * WINLOGON_MAX_HEIGHT * 4) as usize;
pub const WINLOGON_LEASE_MS: u64 = 5_000;
pub const WINLOGON_FRAME_INTERVAL_MS: u64 = 66; // ~15 fps

/// Fixed 64-byte header preceding the two BGRA frame slots inside `Global\RelayDesktopWinlogonShm`.
///
/// Writers use an odd/even seqlock on `seq`:
/// 1. Advance `seq` to odd before touching metadata or slot data.
/// 2. Write frame pixels into the inactive slot `1 - (active_slot & 1)`.
/// 3. Update `width`, `height`, `stride`, `bounds_*`, and store `active_slot` (`Release`).
/// 4. Advance `seq` to even (`Release`).
#[repr(C)]
pub struct WinlogonShmHeader {
    pub magic: u32,
    pub version: u32,
    pub seq: AtomicU64,
    pub active_slot: AtomicU32,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub slot_cap_bytes: u32,
    pub bounds_left: i32,
    pub lease_until_ms: AtomicU64,
    pub bounds_top: i32,
    pub bounds_width: i32,
    pub bounds_height: i32,
    pub _reserved: u32,
}

pub const WINLOGON_SHM_HEADER_SIZE: usize = std::mem::size_of::<WinlogonShmHeader>();
pub const WINLOGON_SHM_TOTAL_BYTES: usize = WINLOGON_SHM_HEADER_SIZE + 2 * WINLOGON_SLOT_CAP_BYTES;

/// Returns the current Unix epoch timestamp in milliseconds.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Computes aspect-preserving, even output dimensions strictly `<= 1920x1080` (`>= 2x2`).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn compute_winlogon_frame_dims(src_w: u32, src_h: u32) -> (u32, u32) {
    let sw = src_w.max(2);
    let sh = src_h.max(2);
    let (mut dw, mut dh) = if sw <= WINLOGON_MAX_WIDTH && sh <= WINLOGON_MAX_HEIGHT {
        (sw, sh)
    } else {
        let scale_w = WINLOGON_MAX_WIDTH as f64 / sw as f64;
        let scale_h = WINLOGON_MAX_HEIGHT as f64 / sh as f64;
        let scale = scale_w.min(scale_h);
        (
            ((sw as f64 * scale).round() as u32).clamp(2, WINLOGON_MAX_WIDTH),
            ((sh as f64 * scale).round() as u32).clamp(2, WINLOGON_MAX_HEIGHT),
        )
    };
    dw = (dw & !1).clamp(2, WINLOGON_MAX_WIDTH);
    dh = (dh & !1).clamp(2, WINLOGON_MAX_HEIGHT);
    (dw, dh)
}

/// Returns the byte offset of slot `0` or `1` inside the shared mapping.
#[inline]
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const fn slot_byte_offset(slot: u32, slot_cap_bytes: usize) -> Option<usize> {
    if slot >= 2 {
        return None;
    }
    WINLOGON_SHM_HEADER_SIZE.checked_add((slot as usize) * slot_cap_bytes)
}

/// Copies or area-averages a packed/strided BGRA frame into `dst` (`dst_w * 4` stride).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn copy_or_downscale_bgra(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    let dst_stride = (dst_w as usize) * 4;
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return;
    }
    if dst.len() < dst_stride * (dst_h as usize) {
        return;
    }
    if src_w == dst_w && src_h == dst_h {
        let row_bytes = dst_stride;
        for y in 0..src_h as usize {
            let s_off = y * src_stride;
            let d_off = y * dst_stride;
            if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
                dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
            }
        }
        return;
    }

    // Fast 2x2/area box sampling with precomputed axis spans and reciprocal scaling
    // (eliminates millions of inner-loop u64 integer divisions on >1080p lock screens).
    let sw = src_w as u64;
    let sh = src_h as u64;
    let dw = dst_w as u64;
    let dh = dst_h as u64;
    let mut sy_spans = Vec::with_capacity(dst_h as usize);
    for dy in 0..dst_h as usize {
        let sy0 = ((dy as u64 * sh) / dh) as usize;
        let mut sy1 = (((dy as u64 + 1) * sh) / dh) as usize;
        if sy1 <= sy0 {
            sy1 = (sy0 + 1).min(src_h as usize);
        }
        sy_spans.push((sy0, sy1));
    }
    let mut sx_spans = Vec::with_capacity(dst_w as usize);
    for dx in 0..dst_w as usize {
        let sx0 = ((dx as u64 * sw) / dw) as usize;
        let mut sx1 = (((dx as u64 + 1) * sw) / dw) as usize;
        if sx1 <= sx0 {
            sx1 = (sx0 + 1).min(src_w as usize);
        }
        sx_spans.push((sx0, sx1));
    }
    for (dy, &(sy0, sy1)) in sy_spans.iter().enumerate() {
        let d_row = dy * dst_stride;
        for (dx, &(sx0, sx1)) in sx_spans.iter().enumerate() {
            let mut b_acc = 0u32;
            let mut g_acc = 0u32;
            let mut r_acc = 0u32;
            let mut a_acc = 0u32;
            let mut count = 0u32;
            for sy in sy0..sy1 {
                let s_row = sy * src_stride;
                for sx in sx0..sx1 {
                    let s_off = s_row + sx * 4;
                    if s_off + 4 <= src.len() {
                        b_acc += src[s_off] as u32;
                        g_acc += src[s_off + 1] as u32;
                        r_acc += src[s_off + 2] as u32;
                        a_acc += src[s_off + 3] as u32;
                        count += 1;
                    }
                }
            }
            if count > 0 {
                let d_off = d_row + dx * 4;
                let (b, g, r, a) = if count == 4 {
                    (b_acc >> 2, g_acc >> 2, r_acc >> 2, a_acc >> 2)
                } else {
                    let inv = (1u32 << 16).div_ceil(count);
                    (
                        (b_acc * inv) >> 16,
                        (g_acc * inv) >> 16,
                        (r_acc * inv) >> 16,
                        (a_acc * inv) >> 16,
                    )
                };
                dst[d_off] = b as u8;
                dst[d_off + 1] = g as u8;
                dst[d_off + 2] = r as u8;
                dst[d_off + 3] = a as u8;
            }
        }
    }
}

/// Validates and initializes a raw shared-memory buffer's header (`LocalSystem` writer).
///
/// # Safety
/// `base` must point to a valid, writable, 8-byte-aligned buffer of at least `total_len` bytes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) unsafe fn init_shm_header(
    base: *mut u8,
    total_len: usize,
    slot_cap_bytes: usize,
    lease_until_ms: u64,
) {
    if total_len < WINLOGON_SHM_HEADER_SIZE + 2 * slot_cap_bytes {
        return;
    }
    let hdr = &mut *(base as *mut WinlogonShmHeader);
    hdr.magic = WINLOGON_SHM_MAGIC;
    hdr.version = WINLOGON_SHM_VERSION;
    hdr.seq.store(0, Ordering::Release);
    hdr.active_slot.store(0, Ordering::Release);
    hdr.width = 0;
    hdr.height = 0;
    hdr.stride = 0;
    hdr.slot_cap_bytes = slot_cap_bytes as u32;
    hdr.bounds_left = 0;
    hdr.lease_until_ms.store(lease_until_ms, Ordering::Release);
    hdr.bounds_top = 0;
    hdr.bounds_width = 0;
    hdr.bounds_height = 0;
    hdr._reserved = 0;
}

/// Writes one BGRA frame into the inactive double-buffer slot under an odd/even seqlock.
///
/// # Safety
/// `base` must point to an initialized, writable shared-memory mapping of at least
/// `WINLOGON_SHM_HEADER_SIZE + 2 * slot_cap_bytes` bytes with exclusive writer ownership.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) unsafe fn write_shm_frame(
    base: *mut u8,
    total_len: usize,
    src_bgra: &[u8],
    src_w: u32,
    src_h: u32,
    src_stride: usize,
    bounds: CaptureBounds,
) -> bool {
    if total_len < WINLOGON_SHM_HEADER_SIZE {
        return false;
    }
    let hdr = &mut *(base as *mut WinlogonShmHeader);
    if hdr.magic != WINLOGON_SHM_MAGIC || hdr.version != WINLOGON_SHM_VERSION {
        return false;
    }
    let slot_cap = hdr.slot_cap_bytes as usize;
    if slot_cap == 0 || total_len < WINLOGON_SHM_HEADER_SIZE + 2 * slot_cap {
        return false;
    }
    let (dst_w, dst_h) = compute_winlogon_frame_dims(src_w, src_h);
    let dst_stride = (dst_w as usize) * 4;
    let needed = match dst_stride.checked_mul(dst_h as usize) {
        Some(n) if n <= slot_cap => n,
        _ => return false,
    };

    let next_slot = 1 - (hdr.active_slot.load(Ordering::Relaxed) & 1);
    let Some(slot_off) = slot_byte_offset(next_slot, slot_cap) else {
        return false;
    };
    if slot_off + needed > total_len {
        return false;
    }

    // Write frame pixels into the inactive slot BEFORE advancing `seq` to odd so the seqlock
    // critical section covers only metadata + slot flip (single writer owns the inactive slot).
    let dst = std::slice::from_raw_parts_mut(base.add(slot_off), needed);
    copy_or_downscale_bgra(src_bgra, src_w, src_h, src_stride, dst, dst_w, dst_h);

    let prev_seq = hdr.seq.load(Ordering::Relaxed);
    let even_base = prev_seq & !1;
    let odd_seq = even_base.wrapping_add(1);
    let next_even = even_base.wrapping_add(2);
    hdr.seq.store(odd_seq, Ordering::Release);
    fence(Ordering::Release);

    hdr.width = dst_w;
    hdr.height = dst_h;
    hdr.stride = dst_stride as u32;
    hdr.bounds_left = bounds.left;
    hdr.bounds_top = bounds.top;
    hdr.bounds_width = bounds.width;
    hdr.bounds_height = bounds.height;
    hdr.active_slot.store(next_slot, Ordering::Release);
    fence(Ordering::Release);
    hdr.seq.store(next_even, Ordering::Release);
    true
}

/// Attempts a tear-free seqlock read of the latest BGRA frame if `seq != *last_seq`.
///
/// # Safety
/// `base` must point to a valid readable shared-memory mapping of at least `total_len` bytes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) unsafe fn read_shm_frame(
    base: *const u8,
    total_len: usize,
    last_seq: &mut u64,
    reuse_buf: &mut Option<Vec<u8>>,
) -> Option<(CapturedFrame, CaptureBounds)> {
    if total_len < WINLOGON_SHM_HEADER_SIZE {
        return None;
    }
    let hdr = &*(base as *const WinlogonShmHeader);
    if hdr.magic != WINLOGON_SHM_MAGIC || hdr.version != WINLOGON_SHM_VERSION {
        return None;
    }
    let s1 = hdr.seq.load(Ordering::Acquire);
    if s1 == 0 || (s1 & 1) == 1 || s1 == *last_seq {
        return None;
    }
    let slot = hdr.active_slot.load(Ordering::Acquire);
    let w = hdr.width;
    let h = hdr.height;
    let stride = hdr.stride as usize;
    let slot_cap = hdr.slot_cap_bytes as usize;
    let b_left = hdr.bounds_left;
    let b_top = hdr.bounds_top;
    let b_w = hdr.bounds_width;
    let b_h = hdr.bounds_height;

    if slot >= 2
        || w < 2
        || h < 2
        || w > WINLOGON_MAX_WIDTH
        || h > WINLOGON_MAX_HEIGHT
        || !w.is_multiple_of(2)
        || !h.is_multiple_of(2)
    {
        return None;
    }
    let min_stride = (w as usize) * 4;
    if stride < min_stride {
        return None;
    }
    let byte_len = stride.checked_mul(h as usize)?;
    if byte_len > slot_cap {
        return None;
    }
    let slot_off = slot_byte_offset(slot, slot_cap)?;
    if slot_off.checked_add(byte_len)? > total_len {
        return None;
    }

    let mut buf = reuse_buf.take().unwrap_or_default();
    if buf.len() != byte_len {
        buf.resize(byte_len, 0);
    }
    std::ptr::copy_nonoverlapping(base.add(slot_off), buf.as_mut_ptr(), byte_len);

    fence(Ordering::Acquire);
    let s2 = hdr.seq.load(Ordering::Acquire);
    if s1 != s2 {
        *reuse_buf = Some(buf);
        return None;
    }

    *last_seq = s1;
    let bounds = if b_w >= 2 && b_h >= 2 {
        CaptureBounds {
            left: b_left,
            top: b_top,
            width: b_w,
            height: b_h,
        }
    } else {
        CaptureBounds::from_dimensions(w as u16, h as u16)
    };
    let hash = CapturedFrame::compute_hash(&buf);
    let frame = CapturedFrame {
        seq: s1,
        timestamp_us: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64,
        width: w as u16,
        height: h as u16,
        stride,
        bgra: Arc::new(buf),
        #[cfg(windows)]
        gpu_surface: None,
        dirty: true,
        frame_hash: hash,
        is_dual_atlas: false,
    };
    Some((frame, bounds))
}

/// Read-only consumer of `Global\RelayDesktopWinlogonShm` used by the non-elevated capture thread.
pub struct WinlogonShmReader {
    #[cfg(windows)]
    inner: win_impl::ShmMapping,
    #[cfg_attr(not(windows), allow(dead_code))]
    last_seq: u64,
    #[cfg_attr(not(windows), allow(dead_code))]
    pool: [Option<Arc<Vec<u8>>>; 2],
    #[cfg_attr(not(windows), allow(dead_code))]
    scratch: Option<Vec<u8>>,
}

impl WinlogonShmReader {
    pub fn open() -> Option<Self> {
        #[cfg(windows)]
        {
            let inner = win_impl::ShmMapping::open_readonly()?;
            Some(Self {
                inner,
                last_seq: 0,
                pool: [None, None],
                scratch: None,
            })
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    pub fn poll_latest_frame(&mut self) -> Option<(CapturedFrame, CaptureBounds)> {
        #[cfg(windows)]
        {
            if self.scratch.is_none() {
                for slot in &mut self.pool {
                    if slot.as_ref().is_some_and(|a| Arc::strong_count(a) == 1) {
                        if let Some(arc) = slot.take() {
                            if let Ok(buf) = Arc::try_unwrap(arc) {
                                self.scratch = Some(buf);
                                break;
                            }
                        }
                    }
                }
            }
            let res = unsafe {
                read_shm_frame(
                    self.inner.ptr.cast_const(),
                    WINLOGON_SHM_TOTAL_BYTES,
                    &mut self.last_seq,
                    &mut self.scratch,
                )
            };
            if let Some((ref frame, _)) = res {
                for slot in &mut self.pool {
                    if slot.is_none() {
                        *slot = Some(Arc::clone(&frame.bgra));
                        break;
                    }
                }
            }
            res
        }
        #[cfg(not(windows))]
        {
            None
        }
    }
}

/// `RelayDesktopService` helper that owns the read/write `Global\RelayDesktopWinlogonShm`
/// mapping and `Global\RelayDesktopWinlogonStop` event while the capture worker is active.
#[cfg(windows)]
pub(crate) struct WinlogonShmHost {
    shm: win_impl::ShmMapping,
    stop_event: windows::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
impl WinlogonShmHost {
    pub(crate) fn create_or_open() -> Result<Self, String> {
        let shm = win_impl::ShmMapping::create_rw()?;
        unsafe {
            init_shm_header(
                shm.ptr,
                WINLOGON_SHM_TOTAL_BYTES,
                WINLOGON_SLOT_CAP_BYTES,
                now_unix_ms().saturating_add(WINLOGON_LEASE_MS),
            );
        }
        let stop_event = win_impl::create_stop_event()?;
        unsafe {
            let _ = windows::Win32::System::Threading::ResetEvent(stop_event);
        }
        Ok(Self { shm, stop_event })
    }

    pub(crate) fn renew_lease(&self, lease_ms: u64) {
        unsafe {
            let hdr = &*(self.shm.ptr as *const WinlogonShmHeader);
            let until = now_unix_ms().saturating_add(lease_ms);
            hdr.lease_until_ms.store(until, Ordering::Release);
            let _ = windows::Win32::System::Threading::ResetEvent(self.stop_event);
        }
    }

    pub(crate) fn signal_stop_and_clear(&self) {
        unsafe {
            let hdr = &mut *(self.shm.ptr as *mut WinlogonShmHeader);
            hdr.lease_until_ms.store(0, Ordering::Release);
            hdr.seq.store(0, Ordering::Release);
            hdr.active_slot.store(0, Ordering::Release);
            let _ = windows::Win32::System::Threading::SetEvent(self.stop_event);
        }
    }
}

#[cfg(windows)]
impl Drop for WinlogonShmHost {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.stop_event);
        }
    }
}

/// Internal `SYSTEM` worker executed on `winsta0\Winlogon` (`--winlogon-capture-worker`).
pub fn run_winlogon_capture_worker() -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::run_worker()
    }
    #[cfg(not(windows))]
    {
        Err("only supported on Windows".into())
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HBITMAP,
        HDC, HGDIOBJ, SRCCOPY,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, OpenEventW, WaitForSingleObject, SYNCHRONIZATION_SYNCHRONIZE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetCursorInfo, GetIconInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING,
        DI_NORMAL, ICONINFO, SM_CXSCREEN, SM_CYSCREEN,
    };

    use super::*;
    use crate::capture::{DxgiCapturer, ScreenCapturer};
    use crate::system_ops::{
        attach_locked_input_desktop_strict, is_explicitly_wts_locked,
        is_lock_curtain_desktop_name, is_session_locked, is_winlogon_desktop_name,
        query_active_input_desktop_name, PIPE_SDDL,
    };

    const STOP_EVENT_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)S:(ML;;NW;;;ME)";
    const MAX_DXGI_EMPTY_TICKS: u32 = 2;
    const WINLOGON_STARTUP_GRACE: Duration = Duration::from_millis(600);

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    struct SdGuard(PSECURITY_DESCRIPTOR);
    impl Drop for SdGuard {
        fn drop(&mut self) {
            if !self.0 .0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.0 .0)));
                }
            }
        }
    }

    fn sd_from_sddl(sddl: &str) -> Result<SdGuard, String> {
        let wide = to_wide_null(sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(wide.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(|e| format!("SDDL parse failed: {e}"))?;
        }
        if sd.0.is_null() {
            return Err("SDDL returned null security descriptor".into());
        }
        Ok(SdGuard(sd))
    }

    pub(crate) struct ShmMapping {
        handle: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        pub(crate) ptr: *mut u8,
    }

    // SAFETY: `ShmMapping` owns a Win32 file mapping view guarded by atomic seqlock reads/writes.
    unsafe impl Send for ShmMapping {}

    impl ShmMapping {
        pub(crate) fn create_rw() -> Result<Self, String> {
            let sd = sd_from_sddl(PIPE_SDDL)?;
            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0 .0,
                bInheritHandle: false.into(),
            };
            let name = to_wide_null(WINLOGON_SHM_NAME);
            let total = WINLOGON_SHM_TOTAL_BYTES;
            let high = ((total as u64) >> 32) as u32;
            let low = (total as u64 & 0xFFFF_FFFF) as u32;
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    Some(&sa),
                    PAGE_READWRITE,
                    high,
                    low,
                    PCWSTR(name.as_ptr()),
                )
                .map_err(|e| format!("CreateFileMappingW failed: {e}"))?
            };
            let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, total) };
            if view.Value.is_null() {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err("MapViewOfFile(RW) failed".into());
            }
            Ok(Self {
                handle,
                view,
                ptr: view.Value.cast::<u8>(),
            })
        }

        pub(crate) fn open_rw() -> Result<Self, String> {
            let name = to_wide_null(WINLOGON_SHM_NAME);
            let handle = unsafe {
                OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, PCWSTR(name.as_ptr()))
                    .map_err(|e| format!("OpenFileMappingW(RW) failed: {e}"))?
            };
            let view = unsafe {
                MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, WINLOGON_SHM_TOTAL_BYTES)
            };
            if view.Value.is_null() {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err("MapViewOfFile(RW) failed".into());
            }
            Ok(Self {
                handle,
                view,
                ptr: view.Value.cast::<u8>(),
            })
        }

        pub(crate) fn open_readonly() -> Option<Self> {
            let name = to_wide_null(WINLOGON_SHM_NAME);
            let handle =
                unsafe { OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(name.as_ptr())).ok()? };
            let view =
                unsafe { MapViewOfFile(handle, FILE_MAP_READ, 0, 0, WINLOGON_SHM_TOTAL_BYTES) };
            if view.Value.is_null() {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
            Some(Self {
                handle,
                view,
                ptr: view.Value.cast::<u8>(),
            })
        }
    }

    impl Drop for ShmMapping {
        fn drop(&mut self) {
            unsafe {
                if !self.view.Value.is_null() {
                    let _ = UnmapViewOfFile(self.view);
                }
                if !self.handle.is_invalid() && self.handle != INVALID_HANDLE_VALUE {
                    let _ = CloseHandle(self.handle);
                }
            }
        }
    }

    pub(crate) fn create_stop_event() -> Result<HANDLE, String> {
        let sd = sd_from_sddl(STOP_EVENT_SDDL)?;
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0 .0,
            bInheritHandle: false.into(),
        };
        let name = to_wide_null(WINLOGON_STOP_EVENT_NAME);
        unsafe {
            CreateEventW(Some(&sa), true, false, PCWSTR(name.as_ptr()))
                .map_err(|e| format!("CreateEventW(winlogon stop) failed: {e}"))
        }
    }

    fn open_stop_event_readonly() -> Option<HANDLE> {
        let name = to_wide_null(WINLOGON_STOP_EVENT_NAME);
        unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())).ok() }
    }

    struct GdiCapturer {
        mem_dc: HDC,
        dib: HBITMAP,
        old_obj: HGDIOBJ,
        bits: *mut u8,
        width: i32,
        height: i32,
    }

    impl GdiCapturer {
        fn new(width: i32, height: i32) -> Result<Self, String> {
            unsafe {
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    return Err("GetDC(None) failed".into());
                }
                let mem_dc = CreateCompatibleDC(Some(screen_dc));
                if mem_dc.is_invalid() {
                    let _ = ReleaseDC(None, screen_dc);
                    return Err("CreateCompatibleDC failed".into());
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        // Negative height requests top-down BGRA scanline ordering.
                        biHeight: -height,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let dib = CreateDIBSection(
                    Some(screen_dc),
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut bits,
                    None,
                    0,
                )
                .map_err(|e| {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    format!("CreateDIBSection failed: {e}")
                })?;
                let _ = ReleaseDC(None, screen_dc);
                if bits.is_null() {
                    let _ = DeleteObject(HGDIOBJ(dib.0));
                    let _ = DeleteDC(mem_dc);
                    return Err("CreateDIBSection returned null bits".into());
                }
                let old_obj = SelectObject(mem_dc, HGDIOBJ(dib.0));
                Ok(Self {
                    mem_dc,
                    dib,
                    old_obj,
                    bits: bits.cast::<u8>(),
                    width,
                    height,
                })
            }
        }

        fn capture_and_write(&mut self, shm_ptr: *mut u8) -> Result<(), String> {
            let cur_w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(2) };
            let cur_h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(2) };
            if cur_w != self.width || cur_h != self.height {
                *self = Self::new(cur_w, cur_h)?;
            }
            unsafe {
                let screen_dc = GetDC(None);
                if screen_dc.is_invalid() {
                    return Err("GetDC(None) failed".into());
                }
                let blt_res = BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    self.width,
                    self.height,
                    Some(screen_dc),
                    0,
                    0,
                    SRCCOPY | CAPTUREBLT,
                );
                let _ = ReleaseDC(None, screen_dc);
                blt_res.map_err(|e| format!("BitBlt failed: {e}"))?;

                // Overlay live mouse cursor on the lock screen so remote taps have visual feedback.
                let mut ci = CURSORINFO {
                    cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                    ..Default::default()
                };
                if GetCursorInfo(&mut ci).is_ok()
                    && (ci.flags.0 & CURSOR_SHOWING.0) != 0
                    && !ci.hCursor.is_invalid()
                {
                    let mut ii = ICONINFO::default();
                    let (hx, hy) = if GetIconInfo(ci.hCursor.into(), &mut ii).is_ok() {
                        if !ii.hbmMask.is_invalid() {
                            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
                        }
                        if !ii.hbmColor.is_invalid() {
                            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
                        }
                        (ii.xHotspot as i32, ii.yHotspot as i32)
                    } else {
                        (0, 0)
                    };
                    let _ = DrawIconEx(
                        self.mem_dc,
                        ci.ptScreenPos.x - hx,
                        ci.ptScreenPos.y - hy,
                        ci.hCursor.into(),
                        0,
                        0,
                        0,
                        None,
                        DI_NORMAL,
                    );
                }

                let stride = (self.width as usize) * 4;
                let byte_len = stride * (self.height as usize);
                let src = std::slice::from_raw_parts(self.bits, byte_len);
                let bounds = CaptureBounds {
                    left: 0,
                    top: 0,
                    width: self.width,
                    height: self.height,
                };
                let _ = write_shm_frame(
                    shm_ptr,
                    WINLOGON_SHM_TOTAL_BYTES,
                    src,
                    self.width as u32,
                    self.height as u32,
                    stride,
                    bounds,
                );
            }
            Ok(())
        }
    }

    impl Drop for GdiCapturer {
        fn drop(&mut self) {
            unsafe {
                let _ = SelectObject(self.mem_dc, self.old_obj);
                let _ = DeleteObject(HGDIOBJ(self.dib.0));
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }

    fn should_stop(
        shm_ptr: *mut u8,
        stop_event: Option<HANDLE>,
        startup_grace_until: Instant,
    ) -> bool {
        if Instant::now() >= startup_grace_until && !is_session_locked() {
            return true;
        }
        if let Some(ev) = stop_event {
            if unsafe { WaitForSingleObject(ev, 0) } == WAIT_OBJECT_0 {
                return true;
            }
        }
        let lease_until = unsafe {
            let hdr = &*(shm_ptr as *const WinlogonShmHeader);
            hdr.lease_until_ms.load(Ordering::Acquire)
        };
        now_unix_ms() > lease_until
    }

    pub(crate) fn run_worker() -> Result<(), String> {
        let shm = ShmMapping::open_rw()?;
        let stop_ev = open_stop_event_readonly();
        let _stop_guard = stop_ev.map(HandleGuard);
        let shm_addr = shm.ptr as usize;
        let stop_ev_addr = stop_ev.map(|h| h.0 as usize).unwrap_or(0);
        let startup_grace_until = Instant::now() + WINLOGON_STARTUP_GRACE;

        let frame_interval = Duration::from_millis(WINLOGON_FRAME_INTERVAL_MS);

        // Outer supervisor follows Windows 11 lock-screen desktop transitions (`Default` for
        // `LockApp.exe` curtain <-> `Winlogon` for `LogonUI.exe`) strictly while WTS is locked,
        // spawning a clean thread per desktop so `SetThreadDesktop` never hits `ERROR_BUSY (170)`.
        while !should_stop(shm.ptr, stop_ev, startup_grace_until) {
            if !is_explicitly_wts_locked() {
                if Instant::now() < startup_grace_until {
                    std::thread::sleep(Duration::from_millis(30));
                    continue;
                }
                break;
            }
            let Some(target_desktop) = query_active_input_desktop_name() else {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            };
            if !is_winlogon_desktop_name(&target_desktop)
                && !is_lock_curtain_desktop_name(&target_desktop)
            {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            if target_desktop.eq_ignore_ascii_case("screen-saver") {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }

            let target_cmp = target_desktop;
            let handle = std::thread::Builder::new()
                .name("relay-wl-cap-desk".into())
                .spawn(move || {
                    let shm_ptr = shm_addr as *mut u8;
                    let stop_ev_opt = if stop_ev_addr != 0 {
                        Some(HANDLE(stop_ev_addr as *mut _))
                    } else {
                        None
                    };
                    if attach_locked_input_desktop_strict().is_err() {
                        std::thread::sleep(Duration::from_millis(100));
                        return;
                    }

                    let mut dxgi = DxgiCapturer::new_for_monitor(0, 15).ok();
                    let mut dxgi_empty_ticks: u32 = 0;
                    let mut dxgi_has_frame = false;
                    let mut gdi: Option<GdiCapturer> = None;

                    while !should_stop(shm_ptr, stop_ev_opt, startup_grace_until) {
                        if let Some(cur_desk) = query_active_input_desktop_name() {
                            if !cur_desk.eq_ignore_ascii_case(&target_cmp) {
                                break;
                            }
                        }
                        let tick_start = Instant::now();
                        let mut captured = false;

                        if let Some(ref mut d) = dxgi {
                            match d.capture_next() {
                                Ok(Some(frame)) => {
                                    dxgi_has_frame = true;
                                    dxgi_empty_ticks = 0;
                                    captured = true;
                                    unsafe {
                                        let _ = write_shm_frame(
                                            shm_ptr,
                                            WINLOGON_SHM_TOTAL_BYTES,
                                            &frame.bgra,
                                            frame.width as u32,
                                            frame.height as u32,
                                            frame.stride,
                                            d.capture_bounds(),
                                        );
                                    }
                                }
                                Ok(None) => {
                                    if !dxgi_has_frame {
                                        dxgi_empty_ticks = dxgi_empty_ticks.saturating_add(1);
                                        if dxgi_empty_ticks >= MAX_DXGI_EMPTY_TICKS {
                                            dxgi = None;
                                        }
                                    }
                                }
                                Err(_) => {
                                    dxgi = None;
                                }
                            }
                        }

                        if dxgi.is_none() && !captured {
                            if gdi.is_none() {
                                let w = unsafe { GetSystemMetrics(SM_CXSCREEN).max(2) };
                                let h = unsafe { GetSystemMetrics(SM_CYSCREEN).max(2) };
                                gdi = GdiCapturer::new(w, h).ok();
                            }
                            if let Some(ref mut g) = gdi {
                                if g.capture_and_write(shm_ptr).is_err() {
                                    gdi = None;
                                }
                            }
                        }

                        let elapsed = tick_start.elapsed();
                        if elapsed < frame_interval {
                            let wait_ms = (frame_interval - elapsed).as_millis() as u32;
                            if let Some(ev) = stop_ev_opt {
                                if unsafe { WaitForSingleObject(ev, wait_ms) } == WAIT_OBJECT_0 {
                                    break;
                                }
                            } else {
                                std::thread::sleep(Duration::from_millis(wait_ms as u64));
                            }
                        }
                    }
                });
            match handle {
                Ok(jh) => {
                    let _ = jh.join();
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        Ok(())
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_winlogon_frame_dims_preserves_aspect_even_and_caps_1080p() {
        assert_eq!(compute_winlogon_frame_dims(1920, 1080), (1920, 1080));
        assert_eq!(compute_winlogon_frame_dims(1280, 720), (1280, 720));
        assert_eq!(compute_winlogon_frame_dims(1365, 767), (1364, 766));
        assert_eq!(compute_winlogon_frame_dims(1, 1), (2, 2));

        // 4K 16:9 -> exact 1920x1080
        assert_eq!(compute_winlogon_frame_dims(3840, 2160), (1920, 1080));
        // 2560x1440 -> 1920x1080
        assert_eq!(compute_winlogon_frame_dims(2560, 1440), (1920, 1080));
        // 2560x1600 (16:10) -> height-constrained <= 1080, even width
        let (w, h) = compute_winlogon_frame_dims(2560, 1600);
        assert!(w <= 1920 && h <= 1080);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert_eq!((w, h), (1728, 1080));

        // Portrait 1440x2560 -> height-constrained <= 1080
        let (pw, ph) = compute_winlogon_frame_dims(1440, 2560);
        assert!(pw <= 1920 && ph <= 1080);
        assert_eq!(pw % 2, 0);
        assert_eq!(ph % 2, 0);
        assert_eq!((pw, ph), (608, 1080));
    }

    #[test]
    fn shm_header_layout_and_seqlock_roundtrip_work_without_tearing() {
        assert_eq!(WINLOGON_SHM_HEADER_SIZE, 64);
        assert_eq!(std::mem::align_of::<WinlogonShmHeader>(), 8);

        let slot_cap = 64 * 64 * 4;
        let total_len = WINLOGON_SHM_HEADER_SIZE + 2 * slot_cap;
        let mut backing = vec![0u64; total_len.div_ceil(8)];
        let base = backing.as_mut_ptr() as *mut u8;

        unsafe {
            init_shm_header(base, total_len, slot_cap, 999_999);
            let mut last_seq = 0u64;
            let mut scratch = None;
            assert!(read_shm_frame(base, total_len, &mut last_seq, &mut scratch).is_none());

            // Write a 4x4 frame into inactive slot 1.
            let src = vec![0x42u8; 4 * 4 * 4];
            let bounds = CaptureBounds::from_rect(0, 0, 2560, 1440);
            assert!(write_shm_frame(base, total_len, &src, 4, 4, 16, bounds));

            let (frame, out_bounds) =
                read_shm_frame(base, total_len, &mut last_seq, &mut scratch)
                    .expect("even published frame must be readable");
            assert_eq!(frame.width, 4);
            assert_eq!(frame.height, 4);
            assert_eq!(frame.stride, 16);
            assert_eq!(frame.bgra.as_slice(), src.as_slice());
            assert_eq!(out_bounds, bounds);
            assert_eq!(last_seq, 2);

            // Re-reading the same sequence returns None.
            assert!(read_shm_frame(base, total_len, &mut last_seq, &mut scratch).is_none());

            // Odd sequence (mid-write) must be rejected cleanly.
            let hdr = &*(base as *const WinlogonShmHeader);
            hdr.seq.store(3, Ordering::Release);
            assert!(read_shm_frame(base, total_len, &mut last_seq, &mut scratch).is_none());

            // Publishing next even sequence advances cleanly to slot 0.
            let src2 = vec![0xABu8; 4 * 4 * 4];
            assert!(write_shm_frame(base, total_len, &src2, 4, 4, 16, bounds));
            let (frame2, _) = read_shm_frame(base, total_len, &mut last_seq, &mut scratch)
                .expect("second even frame must be readable");
            assert_eq!(frame2.bgra.as_slice(), src2.as_slice());
            assert_eq!(last_seq, 4);
        }
    }

    #[test]
    fn downscale_bgra_averages_2x2_block_accurately() {
        // 4x2 source: left 2x2 block = (0, 100, 200, 255), right 2x2 = (100, 200, 50, 255)
        let mut src = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            for x in 0..4 {
                let off = (y * 4 + x) * 4;
                if x < 2 {
                    src[off..off + 4].copy_from_slice(&[0, 100, 200, 255]);
                } else {
                    src[off..off + 4].copy_from_slice(&[100, 200, 50, 255]);
                }
            }
        }
        let mut dst = vec![0u8; 2 * 2 * 4];
        copy_or_downscale_bgra(&src, 4, 2, 16, &mut dst, 2, 1);
        assert_eq!(&dst[0..4], &[0, 100, 200, 255]);
        assert_eq!(&dst[4..8], &[100, 200, 50, 255]);
    }
}
