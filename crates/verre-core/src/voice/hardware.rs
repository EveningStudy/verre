#[cfg(any(target_os = "windows", target_os = "linux"))]
use std::{ffi::c_uint, path::PathBuf};
use std::{
    ffi::{c_char, c_int, c_void, CStr},
    path::Path,
    sync::OnceLock,
};

use libloading::Library;
use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::ErrorCode;

use crate::bad_request;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Accelerator {
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Cuda,
    #[cfg_attr(
        not(all(target_os = "macos", target_arch = "aarch64")),
        allow(dead_code)
    )]
    Metal,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Vulkan,
    Cpu,
}

impl Accelerator {
    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Cuda => "cuda",
            Self::Metal => "metal",
            Self::Vulkan => "vulkan",
            Self::Cpu => "cpu",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Cuda => "NVIDIA CUDA",
            Self::Metal => "Apple Metal",
            Self::Vulkan => "Vulkan",
            Self::Cpu => "CPU",
        }
    }

    pub(super) fn is_gpu(self) -> bool {
        !matches!(self, Self::Cpu)
    }
}

pub(super) fn detect_accelerator() -> Accelerator {
    static DETECTED: OnceLock<Accelerator> = OnceLock::new();
    *DETECTED.get_or_init(probe_host_accelerator)
}

fn probe_host_accelerator() -> Accelerator {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Accelerator::Metal
    }
    #[cfg(all(target_os = "macos", not(target_arch = "aarch64")))]
    {
        Accelerator::Cpu
    }
    #[cfg(target_os = "windows")]
    {
        if has_live_cuda_gpu() {
            Accelerator::Cuda
        } else if has_windows_system_dll("vulkan-1.dll") {
            Accelerator::Vulkan
        } else {
            Accelerator::Cpu
        }
    }
    #[cfg(target_os = "linux")]
    {
        if has_live_cuda_gpu() {
            Accelerator::Cuda
        } else if has_linux_shared_lib("libvulkan.so.1") {
            Accelerator::Vulkan
        } else {
            Accelerator::Cpu
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
    {
        Accelerator::Cpu
    }
}

/// Calls `cuInit(0)` and `cuDeviceGetCount` on the CUDA driver library so driver remnants without
/// an active NVIDIA GPU do not trigger an 800 MB CUDA runtime download.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn has_live_cuda_gpu() -> bool {
    type CuInitFn = unsafe extern "C" fn(c_uint) -> c_int;
    type CuDeviceGetCountFn = unsafe extern "C" fn(*mut c_int) -> c_int;

    #[cfg(target_os = "windows")]
    let driver = {
        let root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let path = root.join("System32").join("nvcuda.dll");
        if !path.is_file() {
            return false;
        }
        load_library(&path).ok()
    };
    #[cfg(target_os = "linux")]
    let driver = unsafe { Library::new("libcuda.so.1").ok() };

    let Some(lib) = driver else {
        return false;
    };
    unsafe {
        let Ok(cu_init) = lib.get::<CuInitFn>(b"cuInit\0") else {
            return false;
        };
        let Ok(cu_count) = lib.get::<CuDeviceGetCountFn>(b"cuDeviceGetCount\0") else {
            return false;
        };
        if cu_init(0) != 0 {
            return false;
        }
        let mut count: c_int = 0;
        cu_count(&mut count) == 0 && count > 0
    }
}

/// Inspects the loaded `ggml` device registry inside `lib_dir` to confirm whether a real GPU
/// backend (`CUDA`, `Metal`, `Vulkan`) is active at runtime rather than relying solely on host
/// driver detection.
pub(super) fn probe_ggml_accelerator(lib_dir: &Path) -> Option<Accelerator> {
    type DevCountFn = unsafe extern "C" fn() -> usize;
    type DevGetFn = unsafe extern "C" fn(usize) -> *mut c_void;
    type DevNameFn = unsafe extern "C" fn(*mut c_void) -> *const c_char;
    type DevTypeFn = unsafe extern "C" fn(*mut c_void) -> c_int;

    #[cfg(target_os = "windows")]
    let (ggml_names, base_names): (&[&str], &[&str]) = (&["ggml.dll"], &["ggml-base.dll"]);
    #[cfg(target_os = "macos")]
    let (ggml_names, base_names): (&[&str], &[&str]) = (
        &["libggml.1.dylib", "libggml.dylib"],
        &["libggml-base.1.dylib", "libggml-base.dylib"],
    );
    #[cfg(all(unix, not(target_os = "macos")))]
    let (ggml_names, base_names): (&[&str], &[&str]) = (
        &["libggml.so.1", "libggml.so"],
        &["libggml-base.so.1", "libggml-base.so"],
    );

    let ggml_path = ggml_names
        .iter()
        .map(|name| lib_dir.join(name))
        .find(|p| p.exists())?;
    let base_path = base_names
        .iter()
        .map(|name| lib_dir.join(name))
        .find(|p| p.exists())?;

    let ggml_lib = load_library(&ggml_path).ok()?;
    let base_lib = load_library(&base_path).ok()?;

    unsafe {
        let dev_count = ggml_lib
            .get::<DevCountFn>(b"ggml_backend_dev_count\0")
            .ok()?;
        let dev_get = ggml_lib.get::<DevGetFn>(b"ggml_backend_dev_get\0").ok()?;
        let dev_name = base_lib.get::<DevNameFn>(b"ggml_backend_dev_name\0").ok()?;
        let dev_type = base_lib.get::<DevTypeFn>(b"ggml_backend_dev_type\0").ok()?;

        let count = dev_count();
        if count == 0 {
            return None;
        }
        let mut best = Accelerator::Cpu;
        for idx in 0..count {
            let dev = dev_get(idx);
            if dev.is_null() {
                continue;
            }
            // GGML_BACKEND_DEVICE_TYPE_GPU = 1, GGML_BACKEND_DEVICE_TYPE_IGPU = 2.
            let kind = dev_type(dev);
            if kind != 1 && kind != 2 {
                continue;
            }
            let name_ptr = dev_name(dev);
            if name_ptr.is_null() {
                continue;
            }
            let name = CStr::from_ptr(name_ptr)
                .to_string_lossy()
                .to_ascii_lowercase();
            if name.contains("cuda") {
                return Some(Accelerator::Cuda);
            }
            if name.contains("metal") || name.contains("mtl") {
                return Some(Accelerator::Metal);
            }
            if name.contains("vulkan") {
                best = Accelerator::Vulkan;
            }
        }
        Some(best)
    }
}

/// Queries free CUDA GPU memory via the bundled/system CUDA 12 runtime (`cudaMemGetInfo`).
/// Returns `None` on non-CUDA platforms or if CUDA runtime is unavailable.
pub(super) fn cuda_free_vram_bytes(lib_dir: &Path) -> Option<u64> {
    #[cfg(target_os = "windows")]
    let rt_path = lib_dir.join("cudart64_12.dll");
    #[cfg(target_os = "linux")]
    let rt_path = {
        let bundled = lib_dir.join("libcudart.so.12");
        if bundled.exists() {
            bundled
        } else {
            PathBuf::from("libcudart.so.12")
        }
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = lib_dir;
        None
    }
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        type CudaMemGetInfoFn = unsafe extern "C" fn(*mut usize, *mut usize) -> i32;
        #[cfg(target_os = "windows")]
        if !rt_path.is_file() {
            return None;
        }
        let lib = load_library(&rt_path).ok()?;
        unsafe {
            let mem_info = lib.get::<CudaMemGetInfoFn>(b"cudaMemGetInfo\0").ok()?;
            let mut free: usize = 0;
            let mut total: usize = 0;
            if mem_info(&mut free, &mut total) == 0 && total > 0 {
                Some(free as u64)
            } else {
                None
            }
        }
    }
}

/// Whether the host already has CUDA 12 runtime shared libraries (`cudart` + `cublas`) available
/// on Linux, where CrispASR's CUDA build dynamically links against the system CUDA 12 toolkit.
#[cfg(target_os = "linux")]
pub(super) fn has_system_cuda12_runtime() -> bool {
    has_linux_shared_lib("libcudart.so.12") && has_linux_shared_lib("libcublas.so.12")
}

/// Whether Vulkan is available on Linux.
#[cfg(target_os = "linux")]
pub(super) fn has_vulkan() -> bool {
    has_linux_shared_lib("libvulkan.so.1")
}

#[cfg(target_os = "windows")]
fn has_windows_system_dll(name: &str) -> bool {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join(name).is_file()
}

#[cfg(target_os = "linux")]
fn has_linux_shared_lib(name: &str) -> bool {
    let mut dirs: Vec<PathBuf> = vec![
        PathBuf::from("/usr/lib/x86_64-linux-gnu"),
        PathBuf::from("/usr/lib/aarch64-linux-gnu"),
        PathBuf::from("/usr/lib64"),
        PathBuf::from("/usr/lib"),
        PathBuf::from("/lib/x86_64-linux-gnu"),
        PathBuf::from("/lib/aarch64-linux-gnu"),
        PathBuf::from("/usr/local/cuda/lib64"),
        PathBuf::from("/usr/local/cuda-12/lib64"),
    ];
    if let Some(ld) = std::env::var_os("LD_LIBRARY_PATH") {
        dirs.extend(std::env::split_paths(&ld));
    }
    dirs.into_iter().any(|dir| dir.join(name).exists())
}

pub(super) fn load_library(path: &Path) -> Result<Library> {
    #[cfg(windows)]
    let loaded = unsafe {
        const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
        const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;
        libloading::os::windows::Library::load_with_flags(
            path,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
        )
        .map(Library::from)
    };
    #[cfg(not(windows))]
    let loaded = unsafe { Library::new(path) };
    loaded.map_err(|error| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!(
                "Could not load voice shared library {}: {error}",
                path.display()
            ),
        )
    })
}

pub(super) fn symbol<T: Copy>(lib: &Library, name: &[u8]) -> Result<T> {
    let resolved = unsafe { lib.get::<T>(name) }.map_err(|error| {
        let label = String::from_utf8_lossy(name);
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Missing symbol {label} in voice library: {error}"),
        )
    })?;
    Ok(*resolved)
}

/// Decodes a 16-bit mono PCM WAV payload into 16 kHz float32 samples in `[-1.0, 1.0]`.
pub(super) fn decode_wav_pcm16_f32(bytes: &[u8]) -> Result<(u32, Vec<f32>)> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad_request("Audio must be a 16 kHz mono PCM WAV recording"));
    }
    let mut cursor = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut bits_per_sample = 0u16;
    let mut audio_format = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes([
            bytes[cursor + 4],
            bytes[cursor + 5],
            bytes[cursor + 6],
            bytes[cursor + 7],
        ]) as usize;
        let payload_start = cursor + 8;
        let payload_end = payload_start.saturating_add(size).min(bytes.len());
        if id == b"fmt " && payload_end - payload_start >= 16 {
            let fmt = &bytes[payload_start..payload_end];
            audio_format = u16::from_le_bytes([fmt[0], fmt[1]]);
            channels = u16::from_le_bytes([fmt[2], fmt[3]]);
            sample_rate = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            bits_per_sample = u16::from_le_bytes([fmt[14], fmt[15]]);
        } else if id == b"data" {
            data_slice = Some(&bytes[payload_start..payload_end]);
            break;
        }
        // Chunks are word-aligned (padded to an even byte boundary).
        let advance = size.saturating_add(size & 1);
        cursor = payload_start.saturating_add(advance);
    }

    if audio_format != 1 || channels != 1 || bits_per_sample != 16 || sample_rate != 16_000 {
        return Err(bad_request(
            "Audio must be a 16 kHz mono 16-bit PCM WAV recording",
        ));
    }
    let data = data_slice.ok_or_else(|| bad_request("WAV audio contains no data chunk"))?;
    let mut samples = Vec::with_capacity(data.len() / 2);
    for &pair in data.as_chunks::<2>().0 {
        let value = i16::from_le_bytes(pair);
        samples.push(f32::from(value) / 32768.0);
    }
    Ok((sample_rate, samples))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct PcmStats {
    pub peak: f32,
    pub rms: f32,
}

impl PcmStats {
    /// Whether the clip contains clear speech-level energy rather than silence or faint room hiss.
    pub(super) fn has_clear_speech_energy(self) -> bool {
        self.peak >= 0.08 && self.rms >= 0.012
    }
}

/// Removes DC bias and gently normalizes quiet speech clips into the optimal dynamic range
/// (`peak ~ 0.65`, capped at `+15.5 dB` / `6x` gain) while leaving pure silence and whisper-level
/// background noise untouched so VAD still rejects empty clips cleanly.
pub(super) fn normalize_speech_pcm(pcm: &[f32]) -> (Vec<f32>, PcmStats) {
    if pcm.is_empty() {
        return (
            Vec::new(),
            PcmStats {
                peak: 0.0,
                rms: 0.0,
            },
        );
    }
    let mean = (pcm.iter().map(|&s| f64::from(s)).sum::<f64>() / pcm.len() as f64) as f32;
    let mut out = Vec::with_capacity(pcm.len());
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &sample in pcm {
        let centered = (sample - mean).clamp(-1.0, 1.0);
        let abs = centered.abs();
        if abs > peak {
            peak = abs;
        }
        sum_sq += f64::from(centered) * f64::from(centered);
        out.push(centered);
    }
    let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
    if (0.015..0.45).contains(&peak) && rms >= 0.0025 {
        let gain = (0.65 / peak).min(6.0);
        let mut new_peak = 0.0f32;
        let mut new_sum_sq = 0.0f64;
        for sample in &mut out {
            *sample = (*sample * gain).clamp(-1.0, 1.0);
            let abs = sample.abs();
            if abs > new_peak {
                new_peak = abs;
            }
            new_sum_sq += f64::from(*sample) * f64::from(*sample);
        }
        return (
            out,
            PcmStats {
                peak: new_peak,
                rms: (new_sum_sq / pcm.len() as f64).sqrt() as f32,
            },
        );
    }
    (out, PcmStats { peak, rms })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_valid_16khz_mono_pcm_wav_with_extra_chunks() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&0u32.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        // Extra metadata chunk before fmt
        wav.extend_from_slice(b"JUNK");
        wav.extend_from_slice(&3u32.to_le_bytes());
        wav.extend_from_slice(b"abc\0");
        // fmt chunk
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        // data chunk: [0, 16384, -32768]
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&6u32.to_le_bytes());
        wav.extend_from_slice(&0i16.to_le_bytes());
        wav.extend_from_slice(&16384i16.to_le_bytes());
        wav.extend_from_slice(&i16::MIN.to_le_bytes());

        let (rate, pcm) = decode_wav_pcm16_f32(&wav).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(pcm.len(), 3);
        assert!((pcm[0] - 0.0).abs() < 1e-6);
        assert!((pcm[1] - 0.5).abs() < 1e-6);
        assert!((pcm[2] + 1.0).abs() < 1e-6);
    }

    #[test]
    fn rejects_non_16khz_or_stereo_wav() {
        let mut wav = vec![0u8; 44];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        wav[12..16].copy_from_slice(b"fmt ");
        wav[16..20].copy_from_slice(&16u32.to_le_bytes());
        wav[20..22].copy_from_slice(&1u16.to_le_bytes());
        wav[22..24].copy_from_slice(&2u16.to_le_bytes()); // stereo
        wav[24..28].copy_from_slice(&16_000u32.to_le_bytes());
        wav[34..36].copy_from_slice(&16u16.to_le_bytes());
        wav[36..40].copy_from_slice(b"data");
        assert!(decode_wav_pcm16_f32(&wav).is_err());
    }

    #[test]
    fn normalizes_quiet_speech_and_dc_offset_without_boosting_silence() {
        let silence = vec![0.0f32; 1600];
        let (_, stats) = normalize_speech_pcm(&silence);
        assert_eq!(stats.peak, 0.0);
        assert!(!stats.has_clear_speech_energy());

        let quiet_hiss: Vec<f32> = (0..1600)
            .map(|i| if i % 2 == 0 { 0.004 } else { -0.004 })
            .collect();
        let (_, hiss_stats) = normalize_speech_pcm(&quiet_hiss);
        assert!(hiss_stats.peak < 0.01);
        assert!(!hiss_stats.has_clear_speech_energy());

        // Quiet speech (peak 0.12) + DC offset 0.05 should be DC-centered and boosted near 0.65.
        let quiet_speech: Vec<f32> = (0..1600)
            .map(|i| 0.05 + 0.12 * (i as f32 * 0.1).sin())
            .collect();
        let (norm, speech_stats) = normalize_speech_pcm(&quiet_speech);
        let mean: f32 = norm.iter().sum::<f32>() / norm.len() as f32;
        assert!(
            mean.abs() < 0.005,
            "DC offset should be removed, got {mean}"
        );
        assert!(
            (speech_stats.peak - 0.65).abs() < 0.02,
            "Quiet speech peak should normalize near 0.65, got {}",
            speech_stats.peak
        );
        assert!(speech_stats.has_clear_speech_energy());
    }
}
