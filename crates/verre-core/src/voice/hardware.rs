use std::{
    ffi::{c_char, c_int, c_uint, c_void, CStr},
    path::{Path, PathBuf},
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
}
