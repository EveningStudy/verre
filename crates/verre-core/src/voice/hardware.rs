use std::path::{Path, PathBuf};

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
        if has_windows_system_dll("nvcuda.dll") {
            Accelerator::Cuda
        } else if has_windows_system_dll("vulkan-1.dll") {
            Accelerator::Vulkan
        } else {
            Accelerator::Cpu
        }
    }
    #[cfg(target_os = "linux")]
    {
        if has_linux_shared_lib("libcuda.so.1") {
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
