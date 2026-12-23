//! Runtime dynamic probe for native hardware video encoder SDKs (`nvEncodeAPI64.dll` and
//! `amfrt64.dll`) and multi-GPU hardware MFT ranking.

use std::sync::OnceLock;

/// Discovered native vendor hardware encoder runtimes available on the current Windows host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HwEncoderProbe {
    pub nvenc_available: bool,
    pub nvenc_api_version: u32,
    pub amf_available: bool,
    pub amf_version: u64,
}

#[cfg(windows)]
fn probe_impl() -> HwEncoderProbe {
    use windows::core::{s, w};
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    let mut out = HwEncoderProbe::default();
    unsafe {
        if let Ok(lib) = LoadLibraryW(w!("nvEncodeAPI64.dll")) {
            if let Some(proc_addr) = GetProcAddress(lib, s!("NvEncodeAPIGetMaxSupportedVersion")) {
                type NvMaxVerFn = unsafe extern "system" fn(*mut u32) -> u32;
                let func: NvMaxVerFn = std::mem::transmute(proc_addr);
                let mut ver: u32 = 0;
                // NV_ENC_SUCCESS == 0
                if func(&mut ver) == 0 && ver > 0 {
                    out.nvenc_available = true;
                    out.nvenc_api_version = ver;
                }
            }
            let _ = FreeLibrary(lib);
        }

        if let Ok(lib) = LoadLibraryW(w!("amfrt64.dll")) {
            if let Some(proc_addr) = GetProcAddress(lib, s!("AMFQueryVersion")) {
                type AmfQueryVerFn = unsafe extern "system" fn(*mut u64) -> i32;
                let func: AmfQueryVerFn = std::mem::transmute(proc_addr);
                let mut ver: u64 = 0;
                // AMF_OK == 0
                if func(&mut ver) == 0 && ver > 0 {
                    out.amf_available = true;
                    out.amf_version = ver;
                }
            }
            let _ = FreeLibrary(lib);
        }
    }
    out
}

#[cfg(not(windows))]
fn probe_impl() -> HwEncoderProbe {
    HwEncoderProbe::default()
}

/// Probes native NVENC/AMF runtimes once and caches the result for the process lifetime.
pub fn probe_native_hw_runtimes() -> HwEncoderProbe {
    static CACHE: OnceLock<HwEncoderProbe> = OnceLock::new();
    *CACHE.get_or_init(probe_impl)
}

/// Scores a hardware MFT candidate (higher is better) so discrete NVENC/AMF encoders rank
/// ahead of integrated encoders and generic MFTs on multi-GPU systems.
pub fn score_hw_mft_candidate(
    vendor_id: Option<&str>,
    friendly_name: &str,
    probe: HwEncoderProbe,
) -> u32 {
    let vendor = vendor_id.unwrap_or("").to_ascii_uppercase();
    let name = friendly_name.to_ascii_uppercase();

    if vendor.contains("10DE") || name.contains("NVIDIA") || name.contains("NVENC") {
        300 + if probe.nvenc_available { 20 } else { 0 }
    } else if vendor.contains("1002") || name.contains("AMD") || name.contains("AMF") {
        200 + if probe.amf_available { 15 } else { 0 }
    } else if vendor.contains("8086") || name.contains("INTEL") || name.contains("QSV") {
        100
    } else {
        50
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn score_hw_mft_candidate_orders_nvenc_over_amf_over_intel_over_other() {
        let probe = HwEncoderProbe {
            nvenc_available: true,
            nvenc_api_version: 0x000C_0001,
            amf_available: true,
            amf_version: 0x0001_0004,
        };
        let nv = score_hw_mft_candidate(Some("VEN_10DE"), "NVIDIA H.264 Encoder MFT", probe);
        let amd = score_hw_mft_candidate(Some("VEN_1002"), "AMDh264Encoder", probe);
        let intel = score_hw_mft_candidate(Some("VEN_8086"), "Intel Quick Sync Video H.264 Encoder", probe);
        let other = score_hw_mft_candidate(None, "Generic HW Encoder", probe);

        assert!(nv > amd);
        assert!(amd > intel);
        assert!(intel > other);
        assert_eq!(nv, 320);
        assert_eq!(amd, 215);
    }

    #[test]
    fn score_hw_mft_candidate_handles_missing_native_runtime_gracefully() {
        let none = HwEncoderProbe::default();
        let nv = score_hw_mft_candidate(Some("VEN_10DE"), "NVIDIA HEVC", none);
        let amd = score_hw_mft_candidate(Some("VEN_1002"), "AMD HEVC", none);
        assert!(nv > amd);
        assert_eq!(nv, 300);
        assert_eq!(amd, 200);
    }
}
