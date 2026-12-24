use std::{
    ffi::OsString,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use base64::Engine;
use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use verre_agent_api::{
    process::{Process, SpawnSpec},
    AgentError, Result, WireLog,
};
use verre_proto::{
    rpc::{
        ErrorCode, ServerEvent, VoiceCleanupParams, VoiceCleanupResult, VoiceModelInfo,
        VoiceSettings, VoiceStatus, VoiceTranscribeParams, VoiceTranscribeResult,
    },
    RawDirection, RawEntry,
};

use crate::{bad_request, internal, locations::Moved};

mod crispasr;
mod hardware;
mod native;
mod postprocess;
#[cfg(windows)]
mod windows;

pub(crate) use postprocess::fold_legacy_terms;

const MAX_AUDIO_BYTES: usize = 16 * 1024 * 1024;
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(120);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(45);
const MAX_TERMS: usize = 500;
pub(crate) const CLEANUP_MODEL_ID: &str = "cleanup-qwen3-4b";

#[derive(Clone, Copy)]
enum ArchiveKind {
    TarBz2,
    TarGz,
    #[cfg_attr(not(windows), allow(dead_code))]
    Zip,
    RawFile(&'static str),
}

#[derive(Clone, Copy)]
struct Asset {
    name: &'static str,
    url: &'static str,
    sha256: &'static str,
    bytes: u64,
    archive: ArchiveKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EngineKind {
    SherpaOnnx,
    CrispAsr,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelKind {
    Qwen3Asr17B,
    Qwen3Asr06B,
    FunAsrNano,
    SenseVoice,
}

struct ModelPreset {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    engine: EngineKind,
    kind: ModelKind,
    /// Accepts a recognition language instead of always detecting it.
    language_hint: bool,
    native_punctuation: bool,
    asr: Asset,
    companion: Option<Asset>,
}

const SILERO_VAD_ONNX: Asset = Asset {
    name: "vad",
    url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
    sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
    bytes: 643_854,
    archive: ArchiveKind::RawFile("silero_vad.onnx"),
};

const SILERO_VAD_GGML: Asset = Asset {
    name: "vad",
    url: "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v6.2.0.bin",
    sha256: "2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987",
    bytes: 885_098,
    archive: ArchiveKind::RawFile("ggml-silero-v6.2.0.bin"),
};

const CLEANUP_MODEL_NAME: &str = "Qwen3-4B Instruct (Q4_K_M)";

const CLEANUP_LOCAL_MODEL: Asset = Asset {
    name: "cleanup",
    url: "https://huggingface.co/unsloth/Qwen3-4B-Instruct-2507-GGUF/resolve/main/Qwen3-4B-Instruct-2507-Q4_K_M.gguf",
    sha256: "3605803b982cb64aead44f6c1b2ae36e3acdb41d8e46c8a94c6533bc4c67e597",
    bytes: 2_497_281_120,
    archive: ArchiveKind::RawFile("Qwen3-4B-Instruct-2507-Q4_K_M.gguf"),
};

const ASR_GPU_HEADROOM_BYTES: u64 = 3_500 * 1024 * 1024;
const CLEANUP_GPU_HEADROOM_BYTES: u64 = 3_400 * 1024 * 1024;
const WARMUP_COEXIST_VRAM_BYTES: u64 = 3_600 * 1024 * 1024;
const LOCAL_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
const ENDPOINT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(20);

const MODELS: [ModelPreset; 4] = [
    ModelPreset {
        id: "qwen3-asr-1.7b",
        name: "Qwen3-ASR 1.7B (Q8_0)",
        description: "Recommended high-accuracy multilingual dictation with GPU acceleration and glossary support.",
        engine: EngineKind::CrispAsr,
        kind: ModelKind::Qwen3Asr17B,
        language_hint: true,
        native_punctuation: true,
        asr: Asset {
            name: "model",
            url: "https://huggingface.co/cstr/qwen3-asr-1.7b-GGUF/resolve/main/qwen3-asr-1.7b-q8_0.gguf",
            sha256: "9851ab996591a2d0cb0efb216002764b509c86bd40c95e613d7b65b8e69c8a6e",
            bytes: 2_506_723_200,
            archive: ArchiveKind::RawFile("qwen3-asr-1.7b-q8_0.gguf"),
        },
        companion: None,
    },
    ModelPreset {
        id: "qwen3-asr",
        name: "Qwen3-ASR 0.6B (int8)",
        description: "Compact multilingual dictation with built-in punctuation and glossary support.",
        engine: EngineKind::SherpaOnnx,
        kind: ModelKind::Qwen3Asr06B,
        language_hint: false,
        native_punctuation: true,
        asr: Asset {
            name: "model",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25.tar.bz2",
            sha256: "393f8a14e2f5fb96746aaab342997a40641001fbd5bf9592a080a8329178ee96",
            bytes: 878_702_423,
            archive: ArchiveKind::TarBz2,
        },
        companion: None,
    },
    ModelPreset {
        id: "funasr-nano",
        name: "Fun-ASR-Nano (int8)",
        description: "Lightweight Chinese-English dictation with built-in punctuation and glossary support.",
        engine: EngineKind::SherpaOnnx,
        kind: ModelKind::FunAsrNano,
        language_hint: true,
        native_punctuation: true,
        asr: Asset {
            name: "model",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-funasr-nano-int8-2025-12-30.tar.bz2",
            sha256: "eb43d7ccc2e86b243f6a03b7df361033dda66db9523d1a92bf6aca2b50c9476b",
            bytes: 841_730_611,
            archive: ArchiveKind::TarBz2,
        },
        companion: None,
    },
    ModelPreset {
        id: "sense-voice",
        name: "SenseVoice-Small + Punctuation",
        description: "Fastest low-memory multilingual dictation with a separate Chinese and English punctuation model.",
        engine: EngineKind::SherpaOnnx,
        kind: ModelKind::SenseVoice,
        language_hint: true,
        native_punctuation: false,
        asr: Asset {
            name: "model",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2",
            sha256: "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e",
            bytes: 163_002_883,
            archive: ArchiveKind::TarBz2,
        },
        companion: Some(Asset {
            name: "punctuation",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/punctuation-models/sherpa-onnx-punct-ct-transformer-zh-en-vocab272727-2024-04-12-int8.tar.bz2",
            sha256: "c0d5aa5f8eeb686032345e180bedf39319dc2e0556781c6264bcadba8328a6e1",
            bytes: 64_717_756,
            archive: ArchiveKind::TarBz2,
        }),
    },
];

impl ModelPreset {
    fn dir(&self, root: &Path) -> PathBuf {
        root.join("models").join(self.id)
    }

    fn download_bytes(&self) -> u64 {
        self.asr.bytes + self.companion.as_ref().map_or(0, |asset| asset.bytes)
    }

    fn gpu_accelerated(&self) -> bool {
        !matches!(self.engine, EngineKind::SherpaOnnx)
    }
}

fn default_preset() -> &'static ModelPreset {
    MODELS
        .iter()
        .find(|model| model.id == "sense-voice")
        .unwrap_or(&MODELS[0])
}

fn model_preset(id: Option<&str>) -> Result<&'static ModelPreset> {
    match id {
        None => Ok(default_preset()),
        Some(id) => MODELS
            .iter()
            .find(|model| model.id == id)
            .ok_or_else(|| bad_request(format!("Unknown voice model: {id}"))),
    }
}

fn active_preset(settings: &VoiceSettings) -> &'static ModelPreset {
    model_preset(settings.model_id.as_deref()).unwrap_or_else(|_| default_preset())
}

/// What recognises speech with these settings, for the log.
pub(crate) fn engine_name(settings: &VoiceSettings) -> String {
    if postprocess::non_empty(&settings.endpoint_url).is_some() {
        "endpoint".into()
    } else {
        format!("local {}", active_preset(settings).id)
    }
}

/// Length in milliseconds and peak level (0 to 1) of a base64 16 kHz 16-bit mono WAV clip.
pub(crate) fn audio_level(base64: &str) -> Option<(u64, f32)> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64.trim())
        .ok()?;
    let samples = bytes.get(44..)?;
    let peak = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair).unsigned_abs())
        .max()
        .unwrap_or(0);
    Some(((samples.len() / 32) as u64, f32::from(peak) / 32768.0))
}

fn runtime_dir(root: &Path, engine: EngineKind) -> PathBuf {
    match engine {
        EngineKind::SherpaOnnx => root.join("runtime"),
        EngineKind::CrispAsr => root.join("runtime-crispasr"),
    }
}

fn vad_dir(root: &Path) -> PathBuf {
    root.join("vad")
}

fn cleanup_dir(root: &Path) -> PathBuf {
    root.join("cleanup")
}

fn vad_asset_for(engine: EngineKind) -> &'static Asset {
    match engine {
        EngineKind::SherpaOnnx => &SILERO_VAD_ONNX,
        EngineKind::CrispAsr => &SILERO_VAD_GGML,
    }
}

fn find_vad_model(root: &Path, engine: EngineKind) -> Option<PathBuf> {
    let name = match engine {
        EngineKind::SherpaOnnx => "silero_vad.onnx",
        EngineKind::CrispAsr => "ggml-silero-v6.2.0.bin",
    };
    let path = vad_dir(root).join(name);
    path.is_file().then_some(path)
}

fn find_cleanup_model(root: &Path) -> Option<PathBuf> {
    let path = cleanup_dir(root).join("Qwen3-4B-Instruct-2507-Q4_K_M.gguf");
    path.is_file().then_some(path)
}

fn runtime_asset_for(engine: EngineKind) -> Option<Asset> {
    match engine {
        EngineKind::SherpaOnnx => sherpa_runtime_asset(),
        EngineKind::CrispAsr => crispasr_runtime_asset(),
    }
}

fn sherpa_runtime_asset() -> Option<Asset> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some(Asset {
            name: "runtime",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-win-x64-shared-MT-Release-no-tts.tar.bz2",
            sha256: "e1536db1fcd1dde829f3cf26dfdbf60909aee6984983f6cd16b03b1352ac43fc",
            bytes: 30_850_705,
            archive: ArchiveKind::TarBz2,
        })
    }
    #[cfg(target_os = "macos")]
    {
        Some(Asset {
            name: "runtime",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-osx-universal2-shared-no-tts.tar.bz2",
            sha256: "9fa9f41b28b961a32ff538ae640dd54f7e92c3c2942d1a41728f36153e747ce5",
            bytes: 43_399_439,
            archive: ArchiveKind::TarBz2,
        })
    }
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
    {
        Some(Asset {
            name: "runtime",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-linux-x64-shared-no-tts.tar.bz2",
            sha256: "c16987540bc90cd10bab271023b2dcfb0864892b5af74cb1c9a9c7f1c4efe3af",
            bytes: 27_264_882,
            archive: ArchiveKind::TarBz2,
        })
    }
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"))]
    {
        Some(Asset {
            name: "runtime",
            url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.3/sherpa-onnx-v2.0.3-linux-aarch64-shared-cpu.tar.bz2",
            sha256: "c42748225180235bdd4ba10f8c4575b54beb8d5b26a5303bb3051026a0fe4e53",
            bytes: 29_516_176,
            archive: ArchiveKind::TarBz2,
        })
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        target_os = "macos",
        all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"),
        all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

fn crispasr_runtime_asset() -> Option<Asset> {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        match hardware::detect_accelerator() {
            hardware::Accelerator::Cuda => Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/crispasr-windows-x86_64-cuda.zip",
                sha256: "e5f728c0238c8b89b798954d4ed14461f3f56d1ce13228c45c421477a6a1bd30",
                bytes: 839_104_829,
                archive: ArchiveKind::Zip,
            }),
            hardware::Accelerator::Vulkan => Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/crispasr-windows-x86_64-vulkan.zip",
                sha256: "2cc6efa693eb5bec9cc9bce2d46f4c9e88c6af8d851b571d1f2839358fccdb3d",
                bytes: 38_215_129,
                archive: ArchiveKind::Zip,
            }),
            _ => Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-windows-x86_64.tar.gz",
                sha256: "735f0b4dbb1175989584f8b5674cf1023f23a226b3aaf6492d57d37053fe816f",
                bytes: 65_202_376,
                archive: ArchiveKind::TarGz,
            }),
        }
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        Some(Asset {
            name: "runtime",
            url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-macos-arm64.tar.gz",
            sha256: "010ec952b8cc4c183222439d6220156a63c2f21747ead404573c69fc1b7106f9",
            bytes: 10_481_243,
            archive: ArchiveKind::TarGz,
        })
    }
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
    {
        if hardware::detect_accelerator() == hardware::Accelerator::Cuda
            && hardware::has_system_cuda12_runtime()
        {
            Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-linux-x86_64-cuda.tar.gz",
                sha256: "5def752704baef1573e1d161b167b4e04251099b4875cf0a2f6995a16de8a57d",
                bytes: 248_058_679,
                archive: ArchiveKind::TarGz,
            })
        } else if hardware::has_vulkan() {
            Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-linux-x86_64-vulkan.tar.gz",
                sha256: "b36f382992494d18e419ba84e6edf1af0928aac2d4f9913a3e34a6941d7d331b",
                bytes: 26_240_041,
                archive: ArchiveKind::TarGz,
            })
        } else {
            Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-linux-x86_64.tar.gz",
                sha256: "b534a063084cff136da8d436054147076b4cc4b3d5444239ee6d13ba7172a1e1",
                bytes: 24_061_774,
                archive: ArchiveKind::TarGz,
            })
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"))]
    {
        if hardware::detect_accelerator() == hardware::Accelerator::Cuda
            && hardware::has_system_cuda12_runtime()
        {
            Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-linux-arm64-cuda.tar.gz",
                sha256: "d79721db2547705290b7a2da70283915a5e10c71ddc70168781096a09a8e0e18",
                bytes: 180_859_836,
                archive: ArchiveKind::TarGz,
            })
        } else {
            Some(Asset {
                name: "runtime",
                url: "https://github.com/CrispStrobe/CrispASR/releases/download/v0.8.60/libcrispasr-linux-arm64.tar.gz",
                sha256: "51a83c3e87bbcaafcb09b91833af1d24a8e638032a79e1a4019e3b60793401c1",
                bytes: 18_502_476,
                archive: ArchiveKind::TarGz,
            })
        }
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"),
        all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"),
    )))]
    {
        None
    }
}

fn expected_accelerator_for(engine: EngineKind) -> hardware::Accelerator {
    let detected = hardware::detect_accelerator();
    match engine {
        EngineKind::SherpaOnnx => hardware::Accelerator::Cpu,
        EngineKind::CrispAsr => {
            #[cfg(target_os = "linux")]
            {
                if detected == hardware::Accelerator::Cuda && !hardware::has_system_cuda12_runtime()
                {
                    return if hardware::has_vulkan() {
                        hardware::Accelerator::Vulkan
                    } else {
                        hardware::Accelerator::Cpu
                    };
                }
            }
            detected
        }
    }
}

#[derive(Default)]
pub(crate) struct VoiceManager {
    assets: Arc<RwLock<()>>,
    installing: AtomicBool,
    last_error: Mutex<Option<String>>,
    accel_state: Arc<Mutex<AccelReport>>,
    crisp_lib: Arc<Mutex<Option<Arc<crispasr::CrispLibrary>>>>,
    warm: Arc<AsyncMutex<Option<WarmAsr>>>,
    warm_cleanup: Arc<AsyncMutex<Option<WarmCleanup>>>,
}

#[derive(Default, Clone)]
struct AccelReport {
    asr_backend: Option<hardware::Accelerator>,
    asr_warning: Option<String>,
    cleanup_backend: Option<hardware::Accelerator>,
    cleanup_warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum WarmAsrKey {
    Sherpa {
        lib_path: PathBuf,
        model_id: &'static str,
        files: Vec<PathBuf>,
        punct_model: Option<PathBuf>,
        vad_model: Option<PathBuf>,
        language: Option<&'static str>,
        hotwords: String,
        threads: i32,
    },
    CrispAsr {
        lib_path: PathBuf,
        model_label: &'static str,
        model_path: PathBuf,
        vad_model: Option<PathBuf>,
        threads: i32,
    },
}

enum WarmAsrEngine {
    Sherpa(native::NativeEngine),
    CrispAsr(crispasr::CrispAsrEngine),
}

struct WarmAsr {
    key: WarmAsrKey,
    engine: WarmAsrEngine,
    last_used: Instant,
}

#[derive(Clone, PartialEq, Eq)]
struct WarmCleanupKey {
    lib_path: PathBuf,
    model_path: PathBuf,
    threads: i32,
}

struct WarmCleanup {
    key: WarmCleanupKey,
    engine: crispasr::CrispChatEngine,
    last_used: Instant,
}

struct Runtime {
    binary: PathBuf,
    lib_dirs: Vec<PathBuf>,
}

#[derive(Clone)]
pub(super) enum ModelFiles {
    SenseVoice {
        model: PathBuf,
        tokens: PathBuf,
    },
    Qwen3Asr {
        frontend: PathBuf,
        encoder: PathBuf,
        decoder: PathBuf,
        tokenizer: PathBuf,
    },
    FunAsrNano {
        encoder_adaptor: PathBuf,
        llm: PathBuf,
        embedding: PathBuf,
        tokenizer: PathBuf,
    },
    Qwen3Asr17B {
        model: PathBuf,
    },
}

struct InstallProgress<'a>(&'a AtomicBool);

impl Drop for InstallProgress<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn has_runtime(root: &Path, engine: EngineKind) -> bool {
    match engine {
        EngineKind::SherpaOnnx => find_sherpa_runtime(root).is_some(),
        EngineKind::CrispAsr => {
            crispasr::find_library(&runtime_dir(root, EngineKind::CrispAsr)).is_some()
        }
    }
}

fn is_model_files_installed(root: &Path, model: &ModelPreset) -> bool {
    let dir = model.dir(root);
    find_model(&dir, model.kind).is_some()
        && match model.kind {
            ModelKind::SenseVoice => find_punctuation_model(&dir).is_some(),
            _ => true,
        }
}

fn is_raw_asset_complete(dir: &Path, asset: &Asset) -> bool {
    match asset.archive {
        ArchiveKind::RawFile(filename) => dir
            .join(filename)
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() == asset.bytes),
        _ => false,
    }
}

fn missing_model_assets(root: &Path, model: &ModelPreset) -> (bool, bool) {
    let dir = model.dir(root);
    let missing_primary = match model.kind {
        ModelKind::Qwen3Asr17B => !is_raw_asset_complete(&dir, &model.asr),
        _ => find_model(&dir, model.kind).is_none(),
    };
    let missing_companion = match (&model.companion, model.kind) {
        (Some(_), ModelKind::SenseVoice) => {
            missing_primary || find_punctuation_model(&dir).is_none()
        }
        _ => false,
    };
    (missing_primary, missing_companion)
}

fn remaining_download_bytes(root: &Path, model: &ModelPreset) -> u64 {
    let runtime_extra = if has_runtime(root, model.engine) {
        0
    } else {
        runtime_asset_for(model.engine).map_or(0, |a| a.bytes)
    };
    let vad_extra = if find_vad_model(root, model.engine).is_some() {
        0
    } else {
        vad_asset_for(model.engine).bytes
    };
    let (missing_primary, missing_companion) = missing_model_assets(root, model);
    let primary_extra = if missing_primary { model.asr.bytes } else { 0 };
    let companion_extra = if missing_companion {
        model.companion.as_ref().map_or(0, |c| c.bytes)
    } else {
        0
    };
    primary_extra + companion_extra + runtime_extra + vad_extra
}

impl VoiceManager {
    pub(crate) fn status(&self, root: &Path, settings: &VoiceSettings) -> VoiceStatus {
        let active = active_preset(settings);
        let models: Vec<_> = MODELS
            .iter()
            .filter(|model| {
                runtime_asset_for(model.engine).is_some()
                    || is_model_files_installed(root, model)
                    || dir_size(&model.dir(root)) > 0
            })
            .map(|model| {
                let dir = model.dir(root);
                let files_ready = is_model_files_installed(root, model);
                let runtime_ready = has_runtime(root, model.engine);
                let download_bytes = if files_ready && runtime_ready {
                    model.download_bytes()
                } else {
                    remaining_download_bytes(root, model)
                };
                VoiceModelInfo {
                    id: model.id.into(),
                    name: model.name.into(),
                    description: model.description.into(),
                    download_bytes,
                    installed: files_ready && runtime_ready,
                    installed_bytes: dir_size(&dir),
                    active: model.id == active.id,
                    native_punctuation: model.native_punctuation,
                    gpu_accelerated: model.gpu_accelerated(),
                }
            })
            .collect();

        let active_runtime = has_runtime(root, active.engine);
        let active_files = is_model_files_installed(root, active);
        let installed = active_files && active_runtime;
        let active_vad = find_vad_model(root, active.engine).is_some();
        let active_runtime_asset = runtime_asset_for(active.engine);
        let endpoint = postprocess::non_empty(&settings.endpoint_url);
        let mode = if endpoint.is_some() {
            "endpoint"
        } else if installed {
            "local"
        } else {
            "uninstalled"
        };

        let cleanup_mode = postprocess::CleanupMode::resolve(settings);
        let cleanup_provider = postprocess::CleanupProvider::resolve(settings);
        let crisp_runtime_asset = crispasr_runtime_asset();
        let crisp_runtime_ready = has_runtime(root, EngineKind::CrispAsr);
        let cleanup_model_ready = is_raw_asset_complete(&cleanup_dir(root), &CLEANUP_LOCAL_MODEL);
        let cleanup_installed = crisp_runtime_ready && cleanup_model_ready;
        let cleanup_download_bytes = if cleanup_model_ready {
            0
        } else {
            CLEANUP_LOCAL_MODEL.bytes
        } + if crisp_runtime_ready {
            0
        } else {
            crisp_runtime_asset.as_ref().map_or(0, |a| a.bytes)
        };
        let cleanup_ready = match cleanup_mode {
            postprocess::CleanupMode::Off => false,
            postprocess::CleanupMode::Clean | postprocess::CleanupMode::Polish => {
                match cleanup_provider {
                    postprocess::CleanupProvider::Local => cleanup_installed,
                    postprocess::CleanupProvider::Endpoint => {
                        postprocess::non_empty(&settings.cleanup_url).is_some()
                    }
                }
            }
        };

        let accel_report = self.accel_state.lock().unwrap().clone();
        let (reported_accel, accelerator_verified) = if active.gpu_accelerated() {
            match accel_report.asr_backend {
                Some(verified) => (verified, true),
                None => (expected_accelerator_for(active.engine), false),
            }
        } else if cleanup_ready && cleanup_provider == postprocess::CleanupProvider::Local {
            match accel_report.cleanup_backend {
                Some(verified) => (verified, true),
                None => (expected_accelerator_for(EngineKind::CrispAsr), false),
            }
        } else {
            (hardware::detect_accelerator(), false)
        };
        let accelerator_warning = match (accel_report.asr_warning, accel_report.cleanup_warning) {
            (Some(a), Some(b)) if a != b => Some(format!("{a} {b}")),
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        VoiceStatus {
            supported: active_runtime_asset.is_some(),
            installed,
            installing: self.installing.load(Ordering::Acquire),
            ready: endpoint.is_some() || installed,
            mode: mode.into(),
            model_name: active.name.into(),
            download_bytes: remaining_download_bytes(root, active),
            installed_bytes: dir_size(root),
            error: self.last_error.lock().unwrap().clone(),
            active_model_id: active.id.into(),
            models,
            language_hint: endpoint.is_some() || active.language_hint,
            cleanup: cleanup_ready,
            accelerator: reported_accel.id().into(),
            accelerator_label: reported_accel.label().into(),
            accelerator_verified,
            accelerator_warning,
            vad_installed: endpoint.is_some() || active_vad,
            cleanup_mode: cleanup_mode.as_str().into(),
            cleanup_provider: cleanup_provider.as_str().into(),
            cleanup_supported: crisp_runtime_asset.is_some(),
            cleanup_installed,
            cleanup_download_bytes: if cleanup_installed {
                CLEANUP_LOCAL_MODEL.bytes
            } else {
                cleanup_download_bytes
            },
            cleanup_installed_bytes: dir_size(&cleanup_dir(root)),
            cleanup_model_name: CLEANUP_MODEL_NAME.into(),
        }
    }

    /// `root` is read once the voice files are held, so a folder move cannot slip in between.
    pub(crate) async fn install<F>(
        &self,
        root: impl FnOnce() -> Result<PathBuf>,
        settings: &VoiceSettings,
        model_id: Option<&str>,
        publish: F,
    ) -> Result<VoiceStatus>
    where
        F: Fn(ServerEvent) + Send + Sync + 'static,
    {
        let is_cleanup = model_id == Some(CLEANUP_MODEL_ID);
        let (engine, preset) = if is_cleanup {
            (EngineKind::CrispAsr, None)
        } else {
            let model = match model_id {
                Some(id) => model_preset(Some(id))?,
                None => active_preset(settings),
            };
            (model.engine, Some(model))
        };
        let runtime = runtime_asset_for(engine).ok_or_else(|| {
            bad_request("Automatic local voice installation is not available for this platform")
        })?;
        let _guard = self.assets.try_write().map_err(|_| assets_busy())?;
        let root = root()?;
        self.unload().await;
        cleanup_stale_temp(&root, None);
        self.installing.store(true, Ordering::Release);
        let progress = InstallProgress(&self.installing);
        *self.last_error.lock().unwrap() = None;
        let result = if let Some(model) = preset {
            self.install_asr_inner(&root, &runtime, model, &publish)
                .await
        } else {
            self.install_cleanup_inner(&root, &runtime, &publish).await
        };
        drop(progress);
        match result {
            Ok(total_bytes) => {
                publish(ServerEvent::VoiceProgress {
                    stage: "ready".into(),
                    downloaded_bytes: total_bytes,
                    total_bytes,
                    done: true,
                    error: None,
                });
                Ok(self.status(&root, settings))
            }
            Err(error) => {
                *self.last_error.lock().unwrap() = Some(error.message.clone());
                publish(ServerEvent::VoiceProgress {
                    stage: "error".into(),
                    downloaded_bytes: 0,
                    total_bytes: 0,
                    done: true,
                    error: Some(error.message.clone()),
                });
                Err(error)
            }
        }
    }

    async fn install_asr_inner<F>(
        &self,
        root: &Path,
        runtime: &Asset,
        model: &ModelPreset,
        publish: &F,
    ) -> Result<u64>
    where
        F: Fn(ServerEvent) + Send + Sync,
    {
        fs::create_dir_all(root).map_err(internal)?;
        check_subdir(root, Path::new("models"))?;
        let dir = model.dir(root);
        check_subdir(root, &Path::new("models").join(model.id))?;
        let mut downloads: Vec<(&Asset, PathBuf, Option<EngineKind>)> = Vec::new();
        if !has_runtime(root, model.engine) {
            downloads.push((runtime, runtime_dir(root, model.engine), Some(model.engine)));
        }
        let (missing_primary, missing_companion) = missing_model_assets(root, model);
        if missing_primary {
            downloads.push((&model.asr, dir.clone(), None));
        }
        if let (Some(companion), true) = (&model.companion, missing_companion) {
            let dest = match model.kind {
                ModelKind::SenseVoice => dir.join("punct"),
                _ => dir.clone(),
            };
            downloads.push((companion, dest, None));
        }
        let vad = vad_asset_for(model.engine);
        if find_vad_model(root, model.engine).is_none() {
            downloads.push((vad, vad_dir(root), None));
        }

        let total_bytes = run_downloads(root, &downloads, publish).await?;

        if !has_runtime(root, model.engine) || !is_model_files_installed(root, model) {
            return Err(internal(
                "Downloaded voice archives did not contain the expected binary and model files",
            ));
        }
        Ok(total_bytes)
    }

    async fn install_cleanup_inner<F>(
        &self,
        root: &Path,
        runtime: &Asset,
        publish: &F,
    ) -> Result<u64>
    where
        F: Fn(ServerEvent) + Send + Sync,
    {
        fs::create_dir_all(root).map_err(internal)?;
        check_subdir(root, Path::new("cleanup"))?;
        let mut downloads: Vec<(&Asset, PathBuf, Option<EngineKind>)> = Vec::new();
        if !has_runtime(root, EngineKind::CrispAsr) {
            downloads.push((
                runtime,
                runtime_dir(root, EngineKind::CrispAsr),
                Some(EngineKind::CrispAsr),
            ));
        }
        if !is_raw_asset_complete(&cleanup_dir(root), &CLEANUP_LOCAL_MODEL) {
            downloads.push((&CLEANUP_LOCAL_MODEL, cleanup_dir(root), None));
        }
        let total_bytes = run_downloads(root, &downloads, publish).await?;
        if !has_runtime(root, EngineKind::CrispAsr) || find_cleanup_model(root).is_none() {
            return Err(internal("Downloaded local polishing files were incomplete"));
        }
        Ok(total_bytes)
    }

    pub(crate) async fn uninstall(
        &self,
        root: impl FnOnce() -> Result<PathBuf>,
        settings: &VoiceSettings,
        model_id: Option<&str>,
    ) -> Result<VoiceStatus> {
        let _guard = self.assets.try_write().map_err(|_| assets_busy())?;
        let root = &root()?;
        self.unload().await;
        *self.last_error.lock().unwrap() = None;
        if let Some(CLEANUP_MODEL_ID) = model_id {
            check_subdir(root, Path::new("cleanup"))?;
            remove_dir(&cleanup_dir(root)).map_err(internal)?;
            prune_unused_runtimes(root)?;
        } else if let Some(id) = model_id {
            let model = model_preset(Some(id))?;
            check_subdir(root, Path::new("models"))?;
            remove_dir(&model.dir(root)).map_err(internal)?;
            prune_unused_runtimes(root)?;
        } else {
            remove_dir(root).map_err(internal)?;
        }
        Ok(self.status(root, settings))
    }

    pub(crate) async fn unload(&self) {
        *self.warm.lock().await = None;
        *self.warm_cleanup.lock().await = None;
        *self.crisp_lib.lock().unwrap() = None;
        *self.accel_state.lock().unwrap() = AccelReport::default();
    }

    /// Runs `move_files` while nothing reads or writes the voice files, reporting its progress.
    pub(crate) async fn relocate<F>(
        &self,
        move_files: impl FnOnce(&mut dyn FnMut(u64, u64)) -> Result<Option<Moved>> + Send + 'static,
        publish: F,
    ) -> Result<Option<Moved>>
    where
        F: Fn(ServerEvent) + Send + Sync + 'static,
    {
        let _guard = self.assets.try_write().map_err(|_| assets_busy())?;
        self.unload().await;
        let publish = Arc::new(publish);
        let report = Arc::clone(&publish);
        let result = tokio::task::spawn_blocking(move || {
            let mut reported = 0;
            move_files(&mut |copied, total| {
                if copied - reported >= 16 << 20 || copied == total {
                    reported = copied;
                    report(ServerEvent::VoiceProgress {
                        stage: "moving".into(),
                        downloaded_bytes: copied,
                        total_bytes: total,
                        done: false,
                        error: None,
                    });
                }
            })
        })
        .await
        .map_err(internal)
        .and_then(|result| result);
        if result.as_ref().is_ok_and(Option::is_none) {
            return result;
        }
        publish(ServerEvent::VoiceProgress {
            stage: "moving".into(),
            downloaded_bytes: 0,
            total_bytes: 0,
            done: true,
            error: result.as_ref().err().map(|error| error.message.clone()),
        });
        result
    }

    pub(crate) async fn evict_idle(&self, max_idle: Duration) {
        let mut evicted_any = false;
        if let Ok(mut warm) = self.warm.try_lock() {
            if warm
                .as_ref()
                .is_some_and(|engine| engine.last_used.elapsed() >= max_idle)
            {
                *warm = None;
                evicted_any = true;
            }
        }
        if let Ok(mut cleanup) = self.warm_cleanup.try_lock() {
            if cleanup
                .as_ref()
                .is_some_and(|engine| engine.last_used.elapsed() >= max_idle)
            {
                *cleanup = None;
                evicted_any = true;
            }
        }
        // Release shared CrispASR DLL handle once neither ASR nor cleanup holds a session.
        if evicted_any {
            let asr_free = self.warm.try_lock().is_ok_and(|g| g.is_none());
            let cleanup_free = self.warm_cleanup.try_lock().is_ok_and(|g| g.is_none());
            if asr_free && cleanup_free {
                *self.crisp_lib.lock().unwrap() = None;
            }
        }
    }

    pub(crate) fn warmup(
        &self,
        root: PathBuf,
        settings: VoiceSettings,
        context_terms: Option<Vec<String>>,
    ) {
        let Ok(asset_guard) = Arc::clone(&self.assets).try_read_owned() else {
            return;
        };
        let effective_context = if settings.developer_terms {
            postprocess::sanitize_context_terms(context_terms.as_deref())
        } else {
            Vec::new()
        };
        let language = normalize_language(settings.language.as_deref());
        let asr_target = if postprocess::non_empty(&settings.endpoint_url).is_some() {
            None
        } else {
            warm_asr_key(&root, &settings, language, &effective_context)
        };
        let cleanup_target = warm_cleanup_key(&root, &settings);
        if asr_target.is_none() && cleanup_target.is_none() {
            return;
        }

        let asr_needs_load = match &asr_target {
            Some((key, _, _)) => match self.warm.try_lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(existing) if existing.key == *key => {
                        existing.last_used = Instant::now();
                        false
                    }
                    _ => true,
                },
                Err(_) => false,
            },
            None => false,
        };
        let cleanup_needs_load = match &cleanup_target {
            Some(key) => match self.warm_cleanup.try_lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(existing) if existing.key == *key => {
                        existing.last_used = Instant::now();
                        false
                    }
                    _ => true,
                },
                Err(_) => false,
            },
            None => false,
        };
        if !asr_needs_load && !cleanup_needs_load {
            return;
        }

        let warm = Arc::clone(&self.warm);
        let warm_cleanup = Arc::clone(&self.warm_cleanup);
        let crisp_lib = Arc::clone(&self.crisp_lib);
        let accel_state = Arc::clone(&self.accel_state);
        let asset_guard = Arc::new(asset_guard);
        tokio::spawn(async move {
            if let (true, Some((key, files, engine_kind))) = (asr_needs_load, asr_target) {
                if let WarmAsrKey::CrispAsr { lib_path, .. } = &key {
                    if let Some(dir) = lib_path.parent() {
                        if hardware::cuda_free_vram_bytes(dir)
                            .is_some_and(|free| free < ASR_GPU_HEADROOM_BYTES)
                        {
                            *warm_cleanup.lock().await = None;
                        }
                    }
                }
                let mut guard = warm.lock_owned().await;
                if guard.as_ref().is_none_or(|existing| existing.key != key) {
                    *guard = None;
                    let guard_ref = Arc::clone(&asset_guard);
                    let crisp_ref = Arc::clone(&crisp_lib);
                    let accel_ref = Arc::clone(&accel_state);
                    let loaded = tokio::task::spawn_blocking(move || {
                        let _asset_guard = guard_ref;
                        load_warm_asr(key, files, engine_kind, &crisp_ref, &accel_ref)
                    })
                    .await;
                    if let Ok(Ok(engine)) = loaded {
                        *guard = Some(engine);
                    }
                } else if let Some(existing) = guard.as_mut() {
                    existing.last_used = Instant::now();
                }
            }
            if let (true, Some(cleanup_key)) = (cleanup_needs_load, cleanup_target) {
                // Only co-load the local polishing model during warmup when plenty of free VRAM
                // remains after ASR; otherwise let cleanup swap in on demand without WDDM spill.
                let can_coexist = cleanup_key
                    .lib_path
                    .parent()
                    .and_then(hardware::cuda_free_vram_bytes)
                    .is_none_or(|free| free >= WARMUP_COEXIST_VRAM_BYTES);
                if can_coexist {
                    let mut guard = warm_cleanup.lock_owned().await;
                    if guard
                        .as_ref()
                        .is_none_or(|existing| existing.key != cleanup_key)
                    {
                        *guard = None;
                        let guard_ref = Arc::clone(&asset_guard);
                        let crisp_ref = Arc::clone(&crisp_lib);
                        let accel_ref = Arc::clone(&accel_state);
                        let loaded = tokio::task::spawn_blocking(move || {
                            let _asset_guard = guard_ref;
                            load_warm_cleanup(cleanup_key, &crisp_ref, &accel_ref)
                        })
                        .await;
                        if let Ok(Ok(engine)) = loaded {
                            *guard = Some(engine);
                        }
                    } else if let Some(existing) = guard.as_mut() {
                        existing.last_used = Instant::now();
                    }
                }
            }
        });
    }

    pub(crate) async fn transcribe(
        &self,
        root: impl FnOnce() -> Result<PathBuf>,
        settings: &VoiceSettings,
        params: VoiceTranscribeParams,
    ) -> Result<VoiceTranscribeResult> {
        let started = Instant::now();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(params.audio_base64.trim())
            .map_err(|error| bad_request(format!("Invalid base64 audio payload: {error}")))?;
        validate_wav(&bytes)?;

        let language =
            normalize_language(params.language.as_deref().or(settings.language.as_deref()));
        let context_terms = if settings.developer_terms
            && postprocess::non_empty(&settings.endpoint_url).is_none()
        {
            postprocess::sanitize_context_terms(params.context_terms.as_deref())
        } else {
            Vec::new()
        };

        let raw_text = if let Some(endpoint) = postprocess::non_empty(&settings.endpoint_url) {
            transcribe_endpoint(
                &endpoint,
                settings.endpoint_model.as_deref(),
                language,
                bytes,
            )
            .await?
        } else {
            let asset_guard = Arc::new(
                Arc::clone(&self.assets)
                    .try_read_owned()
                    .map_err(|_| assets_busy())?,
            );
            let root = &root()?;
            let model = active_preset(settings);
            let dir = model.dir(root);
            let unavailable = || {
                AgentError::new(
                    ErrorCode::AgentUnavailable,
                    "Local voice model is not installed",
                )
            };
            let files = find_model(&dir, model.kind).ok_or_else(unavailable)?;

            match model.engine {
                EngineKind::CrispAsr => {
                    let lib_path = crispasr::find_library(&runtime_dir(root, EngineKind::CrispAsr))
                        .ok_or_else(unavailable)?;
                    let (_, pcm) = hardware::decode_wav_pcm16_f32(&bytes)?;
                    let model_path = match &files {
                        ModelFiles::Qwen3Asr17B { model } => model.clone(),
                        _ => return Err(unavailable()),
                    };
                    let key = WarmAsrKey::CrispAsr {
                        lib_path,
                        model_label: model.name,
                        model_path,
                        vad_model: find_vad_model(root, EngineKind::CrispAsr),
                        threads: default_threads(),
                    };
                    let vocabulary = postprocess::build_vocabulary(
                        settings,
                        &context_terms,
                        true,
                        24,
                        Some(postprocess::ASR_DEFAULT_HOTWORDS_LIMIT),
                    );
                    self.transcribe_in_process(
                        Arc::clone(&asset_guard),
                        key,
                        files,
                        EngineKind::CrispAsr,
                        bytes,
                        Some(pcm),
                        language,
                        vocabulary,
                    )
                    .await?
                }
                EngineKind::SherpaOnnx => {
                    let runtime = find_sherpa_runtime(root).ok_or_else(unavailable)?;
                    let punct_model = matches!(files, ModelFiles::SenseVoice { .. })
                        .then(|| find_punctuation_model(&dir))
                        .flatten();
                    if let Some(lib_path) = native::find_c_api_lib(&runtime) {
                        let key = WarmAsrKey::Sherpa {
                            lib_path,
                            model_id: model.id,
                            files: files.paths(),
                            punct_model,
                            vad_model: find_vad_model(root, EngineKind::SherpaOnnx),
                            language,
                            hotwords: model_hotwords(&files, settings, &context_terms),
                            threads: default_threads(),
                        };
                        match self
                            .transcribe_in_process(
                                Arc::clone(&asset_guard),
                                key,
                                files.clone(),
                                EngineKind::SherpaOnnx,
                                bytes.clone(),
                                None,
                                language,
                                Vec::new(),
                            )
                            .await
                        {
                            Ok(text) => text,
                            Err(error) if error.code == ErrorCode::BadRequest => return Err(error),
                            Err(_) => {
                                let text = transcribe_local_cli(
                                    root,
                                    &runtime,
                                    &files,
                                    settings,
                                    &context_terms,
                                    language,
                                    &bytes,
                                )
                                .await?;
                                if matches!(files, ModelFiles::SenseVoice { .. }) {
                                    punctuate(root, &runtime, &dir, strip_sensevoice_tags(&text))
                                        .await
                                } else {
                                    text
                                }
                            }
                        }
                    } else {
                        let text = transcribe_local_cli(
                            root,
                            &runtime,
                            &files,
                            settings,
                            &context_terms,
                            language,
                            &bytes,
                        )
                        .await?;
                        if matches!(files, ModelFiles::SenseVoice { .. }) {
                            punctuate(root, &runtime, &dir, strip_sensevoice_tags(&text)).await
                        } else {
                            text
                        }
                    }
                }
            }
        };

        let mut text = postprocess::join_spelled_letters(&strip_sensevoice_tags(&raw_text));
        if settings.remove_fillers {
            text = postprocess::remove_fillers(&text);
        }
        text = postprocess::normalize_tech_text(&text, settings.developer_terms);
        let terms = postprocess::Terms::parse(&settings.terms);
        let text = postprocess::apply_replacements(&text, &terms.replacements);
        Ok(VoiceTranscribeResult {
            text,
            duration_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// Asks the configured local polishing model or OpenAI-compatible chat endpoint to refine a
    /// transcript. Dynamic workspace/agent context terms are sent only to the built-in local model
    /// when developer terms are enabled, and heuristic safety checks reject runaway replies,
    /// language drift, dropped prohibitions, or altered technical tokens.
    pub(crate) async fn cleanup(
        &self,
        root: impl FnOnce() -> Result<PathBuf>,
        settings: &VoiceSettings,
        params: VoiceCleanupParams,
    ) -> Result<VoiceCleanupResult> {
        let mode = match params.mode.as_deref() {
            Some(raw) => postprocess::CleanupMode::parse(raw)?,
            None => postprocess::CleanupMode::resolve(settings),
        };
        if mode == postprocess::CleanupMode::Off || params.text.trim().is_empty() {
            return Ok(VoiceCleanupResult {
                text: params.text,
                changed: false,
                fallback_reason: None,
            });
        }
        let provider = postprocess::CleanupProvider::resolve(settings);
        let terms = postprocess::Terms::parse(&settings.terms);
        let context_terms =
            if provider == postprocess::CleanupProvider::Local && settings.developer_terms {
                postprocess::sanitize_context_terms(params.context_terms.as_deref())
            } else {
                Vec::new()
            };
        let prompt =
            postprocess::cleanup_prompt(settings, &terms, &context_terms, mode, &params.text);
        let framed_input = postprocess::wrap_cleanup_input(&params.text);

        let reply = match provider {
            postprocess::CleanupProvider::Endpoint => {
                let Some(url) = postprocess::non_empty(&settings.cleanup_url) else {
                    return Ok(VoiceCleanupResult {
                        text: params.text,
                        changed: false,
                        fallback_reason: None,
                    });
                };
                match tokio::time::timeout(
                    ENDPOINT_CLEANUP_TIMEOUT,
                    request_cleanup(&url, settings, &prompt, &framed_input),
                )
                .await
                {
                    Ok(res) => res?,
                    Err(_) => {
                        return Ok(VoiceCleanupResult {
                            text: params.text,
                            changed: false,
                            fallback_reason: Some("timeout".into()),
                        });
                    }
                }
            }
            postprocess::CleanupProvider::Local => {
                let asset_guard = Arc::new(
                    Arc::clone(&self.assets)
                        .try_read_owned()
                        .map_err(|_| assets_busy())?,
                );
                let root = root()?;
                let lib_path = crispasr::find_library(&runtime_dir(&root, EngineKind::CrispAsr))
                    .ok_or_else(|| {
                        AgentError::new(
                            ErrorCode::AgentUnavailable,
                            "Local voice polishing runtime is not installed",
                        )
                    })?;
                let model_path = find_cleanup_model(&root).ok_or_else(|| {
                    AgentError::new(
                        ErrorCode::AgentUnavailable,
                        "Local voice polishing model is not installed",
                    )
                })?;
                match tokio::time::timeout(
                    LOCAL_CLEANUP_TIMEOUT,
                    self.run_local_cleanup(
                        asset_guard,
                        WarmCleanupKey {
                            lib_path,
                            model_path,
                            threads: default_threads(),
                        },
                        prompt,
                        framed_input,
                        params.text.chars().count(),
                    ),
                )
                .await
                {
                    Ok(res) => res?,
                    Err(_) => {
                        return Ok(VoiceCleanupResult {
                            text: params.text,
                            changed: false,
                            fallback_reason: Some("timeout".into()),
                        });
                    }
                }
            }
        };

        match postprocess::validate_cleanup_output(&params.text, &reply, mode) {
            Ok(cleaned) => {
                let final_text = postprocess::apply_replacements(
                    &postprocess::normalize_tech_text(cleaned, settings.developer_terms),
                    &terms.replacements,
                );
                let changed = final_text.trim() != params.text.trim();
                Ok(VoiceCleanupResult {
                    text: final_text,
                    changed,
                    fallback_reason: None,
                })
            }
            Err(reason) => Ok(VoiceCleanupResult {
                text: params.text,
                changed: false,
                fallback_reason: Some(reason.into()),
            }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_in_process(
        &self,
        asset_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
        key: WarmAsrKey,
        files: ModelFiles,
        engine_kind: EngineKind,
        wav_bytes: Vec<u8>,
        pcm: Option<Vec<f32>>,
        language: Option<&'static str>,
        vocabulary: Vec<String>,
    ) -> Result<String> {
        // Free idle local polishing model before loading GPU ASR when VRAM is tight so neither
        // spills into slow Windows WDDM shared system memory. Never hold both locks at once.
        if let WarmAsrKey::CrispAsr { lib_path, .. } = &key {
            let needs_load = self
                .warm
                .lock()
                .await
                .as_ref()
                .is_none_or(|warm| warm.key != key);
            if needs_load {
                if let Some(dir) = lib_path.parent() {
                    if hardware::cuda_free_vram_bytes(dir)
                        .is_some_and(|free| free < ASR_GPU_HEADROOM_BYTES)
                    {
                        *self.warm_cleanup.lock().await = None;
                    }
                }
            }
        }
        let mut guard = Arc::clone(&self.warm).lock_owned().await;
        if guard.as_ref().is_none_or(|warm| warm.key != key) {
            *guard = None;
            let loaded_key = key.clone();
            let load_asset = Arc::clone(&asset_guard);
            let crisp_lib = Arc::clone(&self.crisp_lib);
            let accel_state = Arc::clone(&self.accel_state);
            let (out_guard, load_result) = tokio::task::spawn_blocking(move || {
                let _asset_guard = load_asset;
                match load_warm_asr(loaded_key, files, engine_kind, &crisp_lib, &accel_state) {
                    Ok(engine) => {
                        *guard = Some(engine);
                        (guard, Ok(()))
                    }
                    Err(error) => (guard, Err(error)),
                }
            })
            .await
            .map_err(internal)?;
            guard = out_guard;
            load_result?;
        }

        let accel_state = Arc::clone(&self.accel_state);
        let (_guard, result) = tokio::task::spawn_blocking(move || {
            let _asset_guard = asset_guard;
            let Some(warm) = guard.as_mut() else {
                return (guard, Err(internal("Warm voice engine missing")));
            };
            let res = match &mut warm.engine {
                WarmAsrEngine::Sherpa(engine) => engine.transcribe(&wav_bytes),
                WarmAsrEngine::CrispAsr(engine) => {
                    let samples = pcm.as_deref().unwrap_or(&[]);
                    let out = engine.transcribe(samples, language, &vocabulary);
                    if let Some(warning) = engine.fallback_warning() {
                        accel_state.lock().unwrap().asr_warning = Some(warning.to_owned());
                    }
                    out
                }
            };
            warm.last_used = Instant::now();
            (guard, res)
        })
        .await
        .map_err(internal)?;
        result
    }

    async fn run_local_cleanup(
        &self,
        asset_guard: Arc<tokio::sync::OwnedRwLockReadGuard<()>>,
        key: WarmCleanupKey,
        prompt: String,
        framed_input: String,
        original_chars: usize,
    ) -> Result<String> {
        // Free idle GPU ASR before loading the local polishing model when VRAM is tight so
        // Qwen3-4B stays inside real GPU VRAM rather than spilling into shared RAM.
        let needs_load = self
            .warm_cleanup
            .lock()
            .await
            .as_ref()
            .is_none_or(|warm| warm.key != key);
        if needs_load {
            if let Some(dir) = key.lib_path.parent() {
                if hardware::cuda_free_vram_bytes(dir)
                    .is_some_and(|free| free < CLEANUP_GPU_HEADROOM_BYTES)
                {
                    *self.warm.lock().await = None;
                }
            }
        }
        let mut guard = Arc::clone(&self.warm_cleanup).lock_owned().await;
        if guard.as_ref().is_none_or(|warm| warm.key != key) {
            *guard = None;
            let loaded_key = key.clone();
            let load_asset = Arc::clone(&asset_guard);
            let crisp_lib = Arc::clone(&self.crisp_lib);
            let accel_state = Arc::clone(&self.accel_state);
            let (out_guard, load_result) = tokio::task::spawn_blocking(move || {
                let _asset_guard = load_asset;
                match load_warm_cleanup(loaded_key, &crisp_lib, &accel_state) {
                    Ok(warm) => {
                        *guard = Some(warm);
                        (guard, Ok(()))
                    }
                    Err(error) => (guard, Err(error)),
                }
            })
            .await
            .map_err(internal)?;
            guard = out_guard;
            load_result?;
        }

        let max_tokens = (original_chars as i32 * 3 / 2 + 96).clamp(128, 768);
        let (_guard, result) = tokio::task::spawn_blocking(move || {
            let _asset_guard = asset_guard;
            let Some(warm) = guard.as_mut() else {
                return (guard, Err(internal("Warm voice cleanup engine missing")));
            };
            let res = warm.engine.polish(&prompt, &framed_input, max_tokens);
            warm.last_used = Instant::now();
            (guard, res)
        })
        .await
        .map_err(internal)?;
        result
    }
}

fn acquire_crisp_lib(
    slot: &Mutex<Option<Arc<crispasr::CrispLibrary>>>,
    lib_path: &Path,
) -> Result<Arc<crispasr::CrispLibrary>> {
    let mut guard = slot.lock().unwrap();
    if let Some(existing) = guard.as_ref() {
        if existing.path() == lib_path {
            return Ok(Arc::clone(existing));
        }
    }
    let loaded = crispasr::CrispLibrary::load(lib_path)?;
    *guard = Some(Arc::clone(&loaded));
    Ok(loaded)
}

fn load_warm_asr(
    key: WarmAsrKey,
    files: ModelFiles,
    engine_kind: EngineKind,
    crisp_lib: &Mutex<Option<Arc<crispasr::CrispLibrary>>>,
    accel_state: &Mutex<AccelReport>,
) -> Result<WarmAsr> {
    let engine = match &key {
        WarmAsrKey::Sherpa {
            lib_path,
            punct_model,
            vad_model,
            language,
            hotwords,
            threads,
            ..
        } => {
            let loaded = native::NativeEngine::load(
                lib_path,
                &files,
                punct_model.as_deref(),
                vad_model.as_deref(),
                *language,
                hotwords,
                *threads,
            )?;
            {
                let mut report = accel_state.lock().unwrap();
                report.asr_backend = Some(hardware::Accelerator::Cpu);
                report.asr_warning = loaded.vad_warning().map(str::to_owned);
            }
            WarmAsrEngine::Sherpa(loaded)
        }
        WarmAsrKey::CrispAsr {
            lib_path,
            model_label,
            model_path,
            vad_model,
            threads,
        } => {
            let lib = acquire_crisp_lib(crisp_lib, lib_path)?;
            let expected = expected_accelerator_for(engine_kind);
            let loaded = crispasr::CrispAsrEngine::load(
                lib,
                model_label,
                model_path,
                vad_model.as_deref(),
                expected,
                *threads,
            )?;
            {
                let mut report = accel_state.lock().unwrap();
                report.asr_backend = Some(loaded.active_backend());
                report.asr_warning = loaded.fallback_warning().map(str::to_owned);
            }
            WarmAsrEngine::CrispAsr(loaded)
        }
    };
    Ok(WarmAsr {
        key,
        engine,
        last_used: Instant::now(),
    })
}

fn load_warm_cleanup(
    key: WarmCleanupKey,
    crisp_lib: &Mutex<Option<Arc<crispasr::CrispLibrary>>>,
    accel_state: &Mutex<AccelReport>,
) -> Result<WarmCleanup> {
    let lib = acquire_crisp_lib(crisp_lib, &key.lib_path)?;
    let expected = expected_accelerator_for(EngineKind::CrispAsr);
    let engine = crispasr::CrispChatEngine::load(lib, &key.model_path, expected, key.threads)?;
    {
        let mut report = accel_state.lock().unwrap();
        report.cleanup_backend = Some(engine.active_backend());
        report.cleanup_warning = engine.fallback_warning().map(str::to_owned);
    }
    Ok(WarmCleanup {
        key,
        engine,
        last_used: Instant::now(),
    })
}

fn warm_cleanup_key(root: &Path, settings: &VoiceSettings) -> Option<WarmCleanupKey> {
    if postprocess::CleanupMode::resolve(settings) == postprocess::CleanupMode::Off
        || postprocess::CleanupProvider::resolve(settings) != postprocess::CleanupProvider::Local
    {
        return None;
    }
    let lib_path = crispasr::find_library(&runtime_dir(root, EngineKind::CrispAsr))?;
    let model_path = find_cleanup_model(root)?;
    Some(WarmCleanupKey {
        lib_path,
        model_path,
        threads: default_threads(),
    })
}

fn prune_unused_runtimes(root: &Path) -> Result<()> {
    let any_sherpa = MODELS
        .iter()
        .any(|m| m.engine == EngineKind::SherpaOnnx && m.dir(root).is_dir());
    let any_crisp = MODELS
        .iter()
        .any(|m| m.engine == EngineKind::CrispAsr && m.dir(root).is_dir())
        || find_cleanup_model(root).is_some();

    if !any_sherpa {
        remove_dir(&runtime_dir(root, EngineKind::SherpaOnnx)).map_err(internal)?;
        let _ = fs::remove_file(vad_dir(root).join("silero_vad.onnx"));
    }
    if !any_crisp {
        remove_dir(&runtime_dir(root, EngineKind::CrispAsr)).map_err(internal)?;
        let _ = fs::remove_file(vad_dir(root).join("ggml-silero-v6.2.0.bin"));
    }
    if !any_sherpa && !any_crisp {
        remove_dir(&vad_dir(root)).map_err(internal)?;
    }
    Ok(())
}

pub(crate) fn cleanup_stale_temp(root: &Path, min_age: Option<Duration>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.starts_with(".tmp") {
            continue;
        }
        if let Some(min_age) = min_age {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = meta.modified() else {
                continue;
            };
            if now.duration_since(modified).unwrap_or_default() < min_age {
                continue;
            }
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

impl ModelFiles {
    fn paths(&self) -> Vec<PathBuf> {
        match self {
            Self::SenseVoice { model, tokens } => vec![model.clone(), tokens.clone()],
            Self::Qwen3Asr {
                frontend,
                encoder,
                decoder,
                tokenizer,
            } => vec![
                frontend.clone(),
                encoder.clone(),
                decoder.clone(),
                tokenizer.clone(),
            ],
            Self::FunAsrNano {
                encoder_adaptor,
                llm,
                embedding,
                tokenizer,
            } => vec![
                encoder_adaptor.clone(),
                llm.clone(),
                embedding.clone(),
                tokenizer.clone(),
            ],
            Self::Qwen3Asr17B { model } => vec![model.clone()],
        }
    }
}

fn default_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4) as i32)
        .unwrap_or(2)
}

fn warm_asr_key(
    root: &Path,
    settings: &VoiceSettings,
    language: Option<&'static str>,
    context_terms: &[String],
) -> Option<(WarmAsrKey, ModelFiles, EngineKind)> {
    let model = active_preset(settings);
    let dir = model.dir(root);
    let files = find_model(&dir, model.kind)?;
    let key = match model.engine {
        EngineKind::SherpaOnnx => {
            let runtime = find_sherpa_runtime(root)?;
            let lib_path = native::find_c_api_lib(&runtime)?;
            let punct_model = matches!(files, ModelFiles::SenseVoice { .. })
                .then(|| find_punctuation_model(&dir))
                .flatten();
            WarmAsrKey::Sherpa {
                lib_path,
                model_id: model.id,
                files: files.paths(),
                punct_model,
                vad_model: find_vad_model(root, EngineKind::SherpaOnnx),
                language,
                hotwords: model_hotwords(&files, settings, context_terms),
                threads: default_threads(),
            }
        }
        EngineKind::CrispAsr => {
            let lib_path = crispasr::find_library(&runtime_dir(root, EngineKind::CrispAsr))?;
            let model_path = match &files {
                ModelFiles::Qwen3Asr17B { model } => model.clone(),
                _ => return None,
            };
            WarmAsrKey::CrispAsr {
                lib_path,
                model_label: model.name,
                model_path,
                vad_model: find_vad_model(root, EngineKind::CrispAsr),
                threads: default_threads(),
            }
        }
    };
    Some((key, files, model.engine))
}

pub(crate) fn validate_settings(previous: &VoiceSettings, voice: &VoiceSettings) -> Result<()> {
    if voice.model_id != previous.model_id {
        model_preset(voice.model_id.as_deref())?;
    }
    if let Some(language) = voice.language.as_deref() {
        if normalize_language(Some(language)).is_none() {
            return Err(bad_request(format!(
                "Unsupported voice language: {language}"
            )));
        }
    }
    if let Some(mode) = voice.cleanup_mode.as_deref() {
        if !mode.trim().is_empty() {
            postprocess::CleanupMode::parse(mode)?;
        }
    }
    if let Some(provider) = voice.cleanup_provider.as_deref() {
        if !provider.trim().is_empty() {
            postprocess::CleanupProvider::parse(provider)?;
        }
    }
    if voice.terms != previous.terms && voice.terms.len() > MAX_TERMS {
        return Err(bad_request(format!(
            "Voice terms are limited to {MAX_TERMS} lines"
        )));
    }
    validate_url("transcription", &voice.endpoint_url)?;
    validate_url("cleanup", &voice.cleanup_url)
}

fn validate_url(name: &str, value: &Option<String>) -> Result<()> {
    let Some(raw) = postprocess::non_empty(value) else {
        return Ok(());
    };
    let url = reqwest::Url::parse(&raw)
        .map_err(|error| bad_request(format!("Invalid voice {name} URL: {error}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(bad_request(format!(
            "Voice {name} URL must use http or https"
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad_request(format!(
            "Voice {name} URL must not contain embedded credentials"
        )));
    }
    Ok(())
}

/// Whether a settings change can affect the loaded recognition engine.
pub(crate) fn engine_changed(previous: &VoiceSettings, current: &VoiceSettings) -> bool {
    previous.model_id != current.model_id
        || previous.language != current.language
        || previous.terms != current.terms
        || previous.developer_terms != current.developer_terms
        || previous.endpoint_url != current.endpoint_url
}

fn normalize_language(language: Option<&str>) -> Option<&'static str> {
    match language.map(str::trim) {
        Some("zh") => Some("zh"),
        Some("en") => Some("en"),
        Some("ja") => Some("ja"),
        Some("ko") => Some("ko"),
        Some("yue") => Some("yue"),
        _ => None,
    }
}

fn validate_wav(bytes: &[u8]) -> Result<()> {
    if bytes.len() > MAX_AUDIO_BYTES {
        return Err(bad_request("Audio clip exceeds the 16 MB limit"));
    }
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad_request("Audio must be a 16 kHz mono PCM WAV recording"));
    }
    Ok(())
}

fn assets_busy() -> AgentError {
    AgentError::new(ErrorCode::Busy, "Local voice files are in use")
}

fn remove_dir(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn check_subdir(root: &Path, relative: &Path) -> Result<()> {
    match root.join(relative).canonicalize() {
        Ok(actual) if actual != root.canonicalize().map_err(internal)?.join(relative) => Err(
            internal("Verre voice subdirectory redirects outside its location"),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(internal(error)),
    }
}

async fn run_downloads<F>(
    root: &Path,
    downloads: &[(&Asset, PathBuf, Option<EngineKind>)],
    publish: &F,
) -> Result<u64>
where
    F: Fn(ServerEvent) + Send + Sync,
{
    let total_bytes: u64 = downloads.iter().map(|(asset, _, _)| asset.bytes).sum();
    if downloads.is_empty() {
        return Ok(0);
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("verre/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(internal)?;

    let mut base_offset = 0;
    for (asset, dest, runtime_engine) in downloads {
        download_and_place(
            &client,
            root,
            dest,
            asset,
            base_offset,
            total_bytes,
            publish,
        )
        .await?;
        if let Some(engine) = runtime_engine {
            if !has_runtime(root, *engine) {
                let _ = remove_dir(dest);
                return Err(internal(
                    "Downloaded voice runtime archive did not contain the expected native library",
                ));
            }
        }
        base_offset += asset.bytes;
    }
    Ok(total_bytes)
}

async fn download_and_place<F>(
    client: &reqwest::Client,
    root: &Path,
    dest: &Path,
    asset: &Asset,
    base_offset: u64,
    total_bytes: u64,
    publish: &F,
) -> Result<()>
where
    F: Fn(ServerEvent) + Send + Sync,
{
    publish(ServerEvent::VoiceProgress {
        stage: format!("downloading_{}", asset.name),
        downloaded_bytes: base_offset,
        total_bytes,
        done: false,
        error: None,
    });
    let response = client.get(asset.url).send().await.map_err(|error| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Download failed: {error}"),
        )
    })?;
    if !response.status().is_success() {
        return Err(AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Download returned HTTP {}", response.status()),
        ));
    }

    let mut tmp = tempfile::NamedTempFile::new_in(root).map_err(internal)?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut last_emit = 0u64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Download interrupted: {error}"),
            )
        })?;
        downloaded += chunk.len() as u64;
        if downloaded > asset.bytes {
            return Err(internal(format!("Unexpected size for {}", asset.name)));
        }
        tmp.as_file_mut().write_all(&chunk).map_err(internal)?;
        hasher.update(&chunk);
        if downloaded.saturating_sub(last_emit) >= 262_144 {
            last_emit = downloaded;
            publish(ServerEvent::VoiceProgress {
                stage: format!("downloading_{}", asset.name),
                downloaded_bytes: (base_offset + downloaded).min(total_bytes),
                total_bytes,
                done: false,
                error: None,
            });
        }
    }
    if downloaded != asset.bytes {
        return Err(internal(format!("Unexpected size for {}", asset.name)));
    }
    tmp.as_file().sync_all().map_err(internal)?;

    let digest = format!("{:x}", hasher.finalize());
    if !digest.eq_ignore_ascii_case(asset.sha256) {
        return Err(internal(format!(
            "SHA-256 verification failed for {} (expected {}, got {digest})",
            asset.name, asset.sha256
        )));
    }

    match asset.archive {
        ArchiveKind::RawFile(filename) => {
            fs::create_dir_all(dest).map_err(internal)?;
            let target = dest.join(filename);
            if target.exists() {
                let _ = fs::remove_file(&target);
            }
            tmp.persist(&target).map_err(|e| internal(e.error))?;
            return Ok(());
        }
        ArchiveKind::TarBz2 | ArchiveKind::TarGz | ArchiveKind::Zip => {}
    }

    publish(ServerEvent::VoiceProgress {
        stage: format!("extracting_{}", asset.name),
        downloaded_bytes: (base_offset + asset.bytes).min(total_bytes),
        total_bytes,
        done: false,
        error: None,
    });

    let archive_path = tmp.into_temp_path();
    let archive_kind = asset.archive;
    let trim_dev_files = asset.name == "runtime";
    let staging = tempfile::tempdir_in(root).map_err(internal)?;
    let staging = tokio::task::spawn_blocking(move || -> io::Result<tempfile::TempDir> {
        let extract_dir = staging.path().join("files");
        fs::create_dir(&extract_dir)?;
        match archive_kind {
            ArchiveKind::TarBz2 => {
                let file = File::open(&archive_path)?;
                let decoder = bzip2_rs::DecoderReader::new(io::BufReader::new(file));
                unpack_tar(decoder, &extract_dir, trim_dev_files)?;
            }
            ArchiveKind::TarGz => {
                let file = File::open(&archive_path)?;
                let decoder = flate2::read::GzDecoder::new(io::BufReader::new(file));
                unpack_tar(decoder, &extract_dir, trim_dev_files)?;
            }
            ArchiveKind::Zip => {
                let file = File::open(&archive_path)?;
                let mut archive = zip::ZipArchive::new(file)
                    .map_err(|e| io::Error::other(format!("Invalid zip archive: {e}")))?;
                for idx in 0..archive.len() {
                    let mut entry = archive
                        .by_index(idx)
                        .map_err(|e| io::Error::other(format!("Zip entry error: {e}")))?;
                    if entry.is_symlink() {
                        continue;
                    }
                    let Some(enclosed) = entry.enclosed_name() else {
                        continue;
                    };
                    if trim_dev_files && is_skippable_runtime_dev_file(&enclosed) {
                        continue;
                    }
                    let out_path = extract_dir.join(enclosed);
                    if entry.is_dir() {
                        fs::create_dir_all(&out_path)?;
                    } else {
                        if let Some(parent) = out_path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let mut outfile = File::create(&out_path)?;
                        io::copy(&mut entry, &mut outfile)?;
                    }
                }
            }
            ArchiveKind::RawFile(_) => unreachable!(),
        }
        Ok(staging)
    })
    .await
    .map_err(internal)?
    .map_err(internal)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(internal)?;
    }
    remove_dir(dest).map_err(internal)?;
    fs::rename(staging.path().join("files"), dest).map_err(internal)?;
    Ok(())
}

fn is_skippable_runtime_dev_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("lib") || ext.eq_ignore_ascii_case("h") {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("whisper.dll"))
}

fn normalize_relative_path(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut parts: Vec<OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg.to_os_string()),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.into_iter().collect())
}

fn unpack_tar<R: io::Read>(reader: R, extract_dir: &Path, trim_dev_files: bool) -> io::Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut pending_symlinks: Vec<(PathBuf, PathBuf)> = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let kind = entry.header().entry_type();
        if kind.is_hard_link() {
            continue;
        }
        let rel_path = match entry.path() {
            Ok(path) => path.into_owned(),
            Err(_) => continue,
        };
        let Some(clean_rel) = normalize_relative_path(&rel_path) else {
            continue;
        };
        if kind.is_symlink() {
            if let Ok(Some(target)) = entry.link_name() {
                pending_symlinks.push((clean_rel, target.into_owned()));
            }
            continue;
        }
        if trim_dev_files && kind.is_file() && is_skippable_runtime_dev_file(&clean_rel) {
            continue;
        }
        entry.unpack_in(extract_dir)?;
    }

    // Recreate intra-archive relative file symlinks (such as `libcrispasr.dylib -> libcrispasr.1.dylib`
    // and `libggml.so.1 -> libggml.so.1.0.0`) after regular files exist, rejecting any link that
    // escapes `extract_dir` or points to a directory.
    #[cfg(unix)]
    if !pending_symlinks.is_empty() {
        let link_map: std::collections::HashMap<PathBuf, PathBuf> =
            pending_symlinks.iter().cloned().collect();
        for (rel_link, raw_target) in &pending_symlinks {
            if raw_target.is_absolute() {
                continue;
            }
            if resolve_tar_file_symlink(extract_dir, rel_link, &link_map).is_none() {
                continue;
            }
            let dest_link = extract_dir.join(rel_link);
            if let Some(parent) = dest_link.parent() {
                fs::create_dir_all(parent)?;
            }
            if fs::symlink_metadata(&dest_link).is_ok() {
                let _ = fs::remove_file(&dest_link);
            }
            std::os::unix::fs::symlink(raw_target, &dest_link)?;
        }
    }
    #[cfg(not(unix))]
    let _ = pending_symlinks;

    Ok(())
}

#[cfg(any(unix, test))]
fn resolve_tar_file_symlink(
    extract_dir: &Path,
    start_rel: &Path,
    links: &std::collections::HashMap<PathBuf, PathBuf>,
) -> Option<PathBuf> {
    let mut current = start_rel.to_path_buf();
    for _ in 0..8 {
        let target = links.get(&current)?;
        if target.is_absolute() {
            return None;
        }
        let joined = match current.parent() {
            Some(parent) => parent.join(target),
            None => target.clone(),
        };
        let next = normalize_relative_path(&joined)?;
        if !links.contains_key(&next) {
            let abs = extract_dir.join(&next);
            return fs::symlink_metadata(&abs)
                .is_ok_and(|meta| meta.is_file())
                .then_some(next);
        }
        current = next;
    }
    None
}

async fn transcribe_endpoint(
    endpoint: &str,
    model: Option<&str>,
    language: Option<&str>,
    wav_bytes: Vec<u8>,
) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(TRANSCRIBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(internal)?;
    let part = reqwest::multipart::Part::bytes(wav_bytes)
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .map_err(internal)?;
    let mut form = reqwest::multipart::Form::new().part("file", part).text(
        "model",
        model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("whisper-1")
            .to_owned(),
    );
    if let Some(language) = language {
        form = form.text("language", language.to_owned());
    }
    let response = client
        .post(endpoint)
        .multipart(form)
        .send()
        .await
        .map_err(|error| {
            AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Voice endpoint request failed: {error}"),
            )
        })?;
    let status = response.status();
    let body = response.text().await.map_err(internal)?;
    if !status.is_success() {
        return Err(AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Voice endpoint returned HTTP {status}: {}", body.trim()),
        ));
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(text) = value["text"].as_str() {
            return Ok(text.to_owned());
        }
    }
    Ok(body)
}

async fn transcribe_local_cli(
    root: &Path,
    runtime: &Runtime,
    files: &ModelFiles,
    settings: &VoiceSettings,
    context_terms: &[String],
    language: Option<&str>,
    wav_bytes: &[u8],
) -> Result<String> {
    let mut wav = tempfile::Builder::new()
        .prefix("clip-")
        .suffix(".wav")
        .tempfile_in(root)
        .map_err(internal)?;
    wav.as_file_mut().write_all(wav_bytes).map_err(internal)?;
    wav.as_file().flush().map_err(internal)?;
    let wav_path = wav.path().to_path_buf();

    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 4))
        .unwrap_or(2);
    let mut spec = engine_spec(&runtime.binary, runtime);
    spec.args = transcription_args(files, settings, context_terms, language);
    spec.args.push(format!("--num-threads={threads}").into());
    spec.args.push(wav_path.as_os_str().to_os_string());
    let log = run_engine(spec).await?;
    Ok(parse_sherpa_output(&log))
}

fn transcription_args(
    files: &ModelFiles,
    settings: &VoiceSettings,
    context_terms: &[String],
    language: Option<&str>,
) -> Vec<OsString> {
    let (mut args, hotwords_flag) = match files {
        ModelFiles::SenseVoice { model, tokens } => (
            vec![
                arg_kv("--sense-voice-model=", model),
                arg_kv("--tokens=", tokens),
                "--sense-voice-use-itn=true".into(),
                format!("--sense-voice-language={}", language.unwrap_or("auto")).into(),
            ],
            None,
        ),
        ModelFiles::Qwen3Asr {
            frontend,
            encoder,
            decoder,
            tokenizer,
        } => (
            vec![
                arg_kv("--qwen3-asr-conv-frontend=", frontend),
                arg_kv("--qwen3-asr-encoder=", encoder),
                arg_kv("--qwen3-asr-decoder=", decoder),
                arg_kv("--qwen3-asr-tokenizer=", tokenizer),
                "--qwen3-asr-max-new-tokens=512".into(),
                "--qwen3-asr-max-total-len=1024".into(),
            ],
            Some("--qwen3-asr-hotwords"),
        ),
        ModelFiles::FunAsrNano {
            encoder_adaptor,
            llm,
            embedding,
            tokenizer,
        } => {
            let mut args = vec![
                arg_kv("--funasr-nano-encoder-adaptor=", encoder_adaptor),
                arg_kv("--funasr-nano-llm=", llm),
                arg_kv("--funasr-nano-embedding=", embedding),
                arg_kv("--funasr-nano-tokenizer=", tokenizer),
                "--funasr-nano-itn=true".into(),
                "--funasr-nano-max-new-tokens=512".into(),
            ];
            if let Some(language) = language {
                args.push(format!("--funasr-nano-language={language}").into());
            }
            (args, Some("--funasr-nano-hotwords"))
        }
        ModelFiles::Qwen3Asr17B { .. } => (Vec::new(), None),
    };
    if let Some(flag) = hotwords_flag {
        let words = model_hotwords(files, settings, context_terms);
        if !words.is_empty() {
            args.push(format!("{flag}={words}").into());
        }
    }
    args
}

fn model_hotwords(
    files: &ModelFiles,
    settings: &VoiceSettings,
    context_terms: &[String],
) -> String {
    if matches!(files, ModelFiles::SenseVoice { .. }) {
        return String::new();
    }
    let include_defaults = matches!(files, ModelFiles::Qwen3Asr { .. });
    postprocess::build_vocabulary(settings, context_terms, include_defaults, 48, None).join(",")
}

async fn request_cleanup(
    url: &str,
    settings: &VoiceSettings,
    prompt: &str,
    text: &str,
) -> Result<String> {
    let mut body = serde_json::json!({
        "messages": [
            { "role": "system", "content": prompt },
            { "role": "user", "content": text },
        ],
        "temperature": 0,
        "stream": false,
    });
    if let Some(model) = postprocess::non_empty(&settings.cleanup_model) {
        body["model"] = model.into();
    }
    let failed = |detail: String| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Cleanup model {detail}"),
        )
    };
    let response = reqwest::Client::builder()
        .timeout(CLEANUP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(internal)?
        .post(url)
        .json(&body)
        .send()
        .await
        .map_err(|error| failed(format!("request failed: {error}")))?;
    let status = response.status();
    let body = response.text().await.map_err(internal)?;
    if !status.is_success() {
        return Err(failed(format!("returned HTTP {status}: {}", body.trim())));
    }
    serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| {
            value["choices"][0]["message"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .ok_or_else(|| failed("returned no message".into()))
}

async fn punctuate(_root: &Path, runtime: &Runtime, dir: &Path, text: String) -> String {
    if text.is_empty() || text.contains(['。', '！', '？', '.', '!', '?', ',', '，']) {
        return text;
    }
    let Some(model) = find_punctuation_model(dir) else {
        return text;
    };
    let binary = runtime
        .binary
        .with_file_name(executable("sherpa-onnx-offline-punctuation"));
    if !binary.is_file() {
        return text;
    }
    #[cfg(windows)]
    let utf8_copy = if !text.is_ascii() || !model.as_os_str().is_ascii() {
        match windows::utf8_punctuation(_root, &binary) {
            Ok(copy) => Some(copy),
            Err(_) => return text,
        }
    } else {
        None
    };
    #[cfg(windows)]
    let binary = utf8_copy.as_ref().map_or(&binary, |(_, path)| path);
    #[cfg(not(windows))]
    let binary = &binary;
    let mut spec = engine_spec(binary, runtime);
    spec.args = vec![
        "--print-args=false".into(),
        arg_kv("--ct-transformer=", &model),
        "--".into(),
        text.as_str().into(),
    ];
    if let Ok(log) = run_engine(spec).await {
        if let Some(punctuated) = parse_punctuation_output(&log.snapshot()) {
            return punctuated;
        }
    }
    text
}

fn parse_punctuation_output(entries: &[RawEntry]) -> Option<String> {
    let mut lines = entries
        .iter()
        .filter(|entry| entry.direction == RawDirection::Received)
        .map(|entry| entry.text.trim())
        .filter(|line| !line.is_empty());
    let text = lines.next()?;
    (lines.next().is_none() && !text.contains('\u{fffd}')).then(|| text.to_owned())
}

fn engine_spec(binary: &Path, runtime: &Runtime) -> SpawnSpec {
    let mut spec = SpawnSpec::new(binary);
    spec.cwd = binary.parent().map(Path::to_path_buf);
    inject_library_env(&mut spec, &runtime.lib_dirs);
    spec
}

async fn run_engine(spec: SpawnSpec) -> Result<Arc<WireLog>> {
    let log = Arc::new(WireLog::new(256 * 1024));
    let (process, mut stdout) = Process::spawn(spec, Arc::clone(&log)).map_err(|error| {
        AgentError::new(
            ErrorCode::AgentUnavailable,
            format!("Could not start voice engine: {error}"),
        )
    })?;
    let drain = tokio::spawn(async move { while stdout.recv().await.is_some() {} });
    let waited = tokio::time::timeout(TRANSCRIBE_TIMEOUT, process.wait()).await;
    let status = match waited {
        Ok(result) => result.map_err(internal)?,
        Err(_) => {
            let _ = process.kill().await;
            let _ = drain.await;
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                "Voice transcription timed out",
            ));
        }
    };
    let _ = drain.await;
    let detail = process.exit_detail().await;
    if !status.success() {
        return Err(AgentError::new(
            ErrorCode::Internal,
            format!("Voice engine exited{detail}"),
        ));
    }
    Ok(log)
}

fn arg_kv(prefix: &str, path: &Path) -> OsString {
    let mut value = OsString::from(prefix);
    value.push(path.as_os_str());
    value
}

fn inject_library_env(spec: &mut SpawnSpec, dirs: &[PathBuf]) {
    if dirs.is_empty() {
        return;
    }
    #[cfg(target_os = "windows")]
    let key = "PATH";
    #[cfg(target_os = "macos")]
    let key = "DYLD_LIBRARY_PATH";
    #[cfg(all(unix, not(target_os = "macos")))]
    let key = "LD_LIBRARY_PATH";

    let mut entries = dirs.to_vec();
    if let Some(existing) = std::env::var_os(key) {
        entries.extend(std::env::split_paths(&existing));
    }
    if let Ok(joined) = std::env::join_paths(entries) {
        spec.env.insert(OsString::from(key), joined);
    }
}

fn parse_sherpa_output(log: &WireLog) -> String {
    let entries = log.snapshot();
    let lines = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry.direction,
                RawDirection::Received | RawDirection::Stderr
            )
        })
        .map(|entry| entry.text.as_str());
    parse_sherpa_lines(lines)
}

fn parse_sherpa_lines<'a>(lines: impl DoubleEndedIterator<Item = &'a str>) -> String {
    for line in lines.rev() {
        let line = line.trim();
        if let Some(start) = line.find('{') {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line[start..]) {
                if let Some(text) = value["text"].as_str() {
                    return text.to_owned();
                }
            }
        }
    }
    String::new()
}

fn strip_sensevoice_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<|") {
        out.push_str(&rest[..start]);
        if let Some(end) = rest[start + 2..].find("|>") {
            rest = &rest[start + 2 + end + 2..];
        } else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_owned()
}

fn executable(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

fn find_sherpa_runtime(root: &Path) -> Option<Runtime> {
    let files = files_in(&runtime_dir(root, EngineKind::SherpaOnnx));
    let binary = find_named(&files, &executable("sherpa-onnx-offline"))?;
    let mut lib_dirs = Vec::new();
    if let Some(parent) = binary.parent() {
        lib_dirs.push(parent.to_path_buf());
        if let Some(grandparent) = parent.parent() {
            let lib = grandparent.join("lib");
            if lib.is_dir() {
                lib_dirs.push(lib);
            }
        }
    }
    Some(Runtime { binary, lib_dirs })
}

fn find_model(dir: &Path, kind: ModelKind) -> Option<ModelFiles> {
    let mut files = files_in(dir);
    match kind {
        ModelKind::SenseVoice => {
            let punct = dir.join("punct");
            files.retain(|path| !path.starts_with(&punct));
            Some(ModelFiles::SenseVoice {
                model: find_named(&files, "model.int8.onnx")
                    .or_else(|| find_named(&files, "model.onnx"))?,
                tokens: find_named(&files, "tokens.txt")?,
            })
        }
        ModelKind::Qwen3Asr06B => Some(ModelFiles::Qwen3Asr {
            frontend: find_onnx(&files, "conv_frontend")?,
            encoder: find_onnx(&files, "encoder")?,
            decoder: find_onnx(&files, "decoder")?,
            tokenizer: find_tokenizer(&files)?,
        }),
        ModelKind::FunAsrNano => Some(ModelFiles::FunAsrNano {
            encoder_adaptor: find_onnx(&files, "encoder_adaptor")?,
            llm: find_onnx(&files, "llm")?,
            embedding: find_onnx(&files, "embedding")?,
            tokenizer: find_tokenizer(&files)?,
        }),
        ModelKind::Qwen3Asr17B => Some(ModelFiles::Qwen3Asr17B {
            model: find_named(&files, "qwen3-asr-1.7b-q8_0.gguf")?,
        }),
    }
}

fn find_punctuation_model(dir: &Path) -> Option<PathBuf> {
    let files = files_in(&dir.join("punct"));
    find_onnx(&files, "model").or_else(|| find_onnx(&files, "ct-transformer"))
}

pub(super) fn find_named(files: &[PathBuf], target: &str) -> Option<PathBuf> {
    files
        .iter()
        .find(|path| {
            path.file_name()
                .is_some_and(|name| name.eq_ignore_ascii_case(target))
        })
        .cloned()
}

fn find_onnx(files: &[PathBuf], prefix: &str) -> Option<PathBuf> {
    files
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            (name.starts_with(prefix) && name.ends_with(".onnx"))
                .then_some((!name.contains("int8"), path))
        })
        .min()
        .map(|(_, path)| path.clone())
}

fn find_tokenizer(files: &[PathBuf]) -> Option<PathBuf> {
    let path = find_named(files, "tokenizer.json").or_else(|| find_named(files, "vocab.json"))?;
    path.parent().map(Path::to_path_buf)
}

pub(super) fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(current).into_iter().flatten().flatten() {
            if let Ok(kind) = entry.file_type() {
                if kind.is_dir() {
                    stack.push(entry.path());
                } else if kind.is_file() || (kind.is_symlink() && entry.path().is_file()) {
                    files.push(entry.path());
                }
            }
        }
    }
    files.sort_unstable();
    files
}

fn dir_size(dir: &Path) -> u64 {
    crate::locations::dir_size(dir)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use postprocess::*;

    fn asset_file(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name.split('/').collect::<PathBuf>());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "test data").unwrap();
        path
    }

    #[test]
    fn voice_presets_select_and_validate_model_ids() {
        assert_eq!(model_preset(None).unwrap().id, "sense-voice");
        for (id, bytes) in [
            ("qwen3-asr-1.7b", 2_506_723_200),
            ("qwen3-asr", 878_702_423),
            ("funasr-nano", 841_730_611),
            ("sense-voice", 227_720_639),
        ] {
            let settings = VoiceSettings {
                model_id: Some(id.into()),
                ..Default::default()
            };
            assert!(validate_settings(&VoiceSettings::default(), &settings).is_ok());
            let preset = active_preset(&settings);
            assert_eq!(preset.id, id);
            assert_eq!(preset.download_bytes(), bytes);
            for asset in std::iter::once(&preset.asr).chain(preset.companion.as_ref()) {
                assert_eq!(asset.sha256.len(), 64);
                assert!(asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
            }
        }
        for asset in [&SILERO_VAD_ONNX, &SILERO_VAD_GGML, &CLEANUP_LOCAL_MODEL] {
            assert_eq!(asset.sha256.len(), 64);
            assert!(asset.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
        }
        let settings = VoiceSettings {
            model_id: Some("../model".into()),
            ..Default::default()
        };
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
    }

    #[test]
    fn discovers_model_assets_and_constructs_native_arguments() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let sense = model_preset(Some("sense-voice")).unwrap().dir(root);
        let punctuation = asset_file(&sense, "punct/archive/model.int8.onnx");
        let tokens = asset_file(&sense, "archive/tokens.txt");
        assert!(find_model(&sense, ModelKind::SenseVoice).is_none());
        let model = asset_file(&sense, "archive/model.int8.onnx");
        let mut settings = VoiceSettings {
            terms: vec![
                "Verre".into(),
                "first = verre".into(),
                "third = invalid,split".into(),
                "  Kiro  ".into(),
                String::new(),
            ],
            ..Default::default()
        };
        let sense_args = transcription_args(
            &find_model(&sense, ModelKind::SenseVoice).unwrap(),
            &settings,
            &[],
            None,
        );
        assert_eq!(
            sense_args,
            [
                arg_kv("--sense-voice-model=", &model),
                arg_kv("--tokens=", &tokens),
                "--sense-voice-use-itn=true".into(),
                "--sense-voice-language=auto".into(),
            ]
        );
        assert_eq!(find_punctuation_model(&sense), Some(punctuation));

        let qwen = model_preset(Some("qwen3-asr")).unwrap().dir(root);
        let frontend = asset_file(&qwen, "archive/conv_frontend.onnx");
        asset_file(&qwen, "archive/encoder.onnx");
        let encoder = asset_file(&qwen, "archive/encoder.int8.onnx");
        let decoder = asset_file(&qwen, "archive/decoder.q4.onnx");
        assert!(find_model(&qwen, ModelKind::Qwen3Asr06B).is_none());
        let tokenizer = asset_file(&qwen, "archive/tokenizer/tokenizer.json");
        let qwen_defaults = DEVELOPER_HOTWORDS
            .iter()
            .filter(|word| !["Kiro", "Verre"].contains(word))
            .copied()
            .collect::<Vec<_>>()
            .join(",");
        settings.developer_terms = false;
        assert_eq!(
            transcription_args(
                &find_model(&qwen, ModelKind::Qwen3Asr06B).unwrap(),
                &settings,
                &[],
                None
            )
            .last(),
            Some(&"--qwen3-asr-hotwords=Verre,Kiro".into())
        );
        settings.developer_terms = true;
        let qwen_args = transcription_args(
            &find_model(&qwen, ModelKind::Qwen3Asr06B).unwrap(),
            &settings,
            &[],
            Some("zh"),
        );
        assert_eq!(
            qwen_args,
            [
                arg_kv("--qwen3-asr-conv-frontend=", &frontend),
                arg_kv("--qwen3-asr-encoder=", &encoder),
                arg_kv("--qwen3-asr-decoder=", &decoder),
                arg_kv("--qwen3-asr-tokenizer=", tokenizer.parent().unwrap()),
                "--qwen3-asr-max-new-tokens=512".into(),
                "--qwen3-asr-max-total-len=1024".into(),
                format!("--qwen3-asr-hotwords=Verre,Kiro,{qwen_defaults}").into(),
            ]
        );

        let funasr = model_preset(Some("funasr-nano")).unwrap().dir(root);
        let adaptor = asset_file(&funasr, "archive/encoder_adaptor.int8.onnx");
        let llm = asset_file(&funasr, "archive/llm.int8.onnx");
        let embedding = asset_file(&funasr, "archive/embedding.onnx");
        let vocab = asset_file(&funasr, "archive/Qwen3/vocab.json");
        let files = find_model(&funasr, ModelKind::FunAsrNano).unwrap();
        assert_eq!(
            transcription_args(&files, &settings, &[], Some("en")),
            [
                arg_kv("--funasr-nano-encoder-adaptor=", &adaptor),
                arg_kv("--funasr-nano-llm=", &llm),
                arg_kv("--funasr-nano-embedding=", &embedding),
                arg_kv("--funasr-nano-tokenizer=", vocab.parent().unwrap()),
                "--funasr-nano-itn=true".into(),
                "--funasr-nano-max-new-tokens=512".into(),
                "--funasr-nano-language=en".into(),
                "--funasr-nano-hotwords=Verre,Kiro".into(),
            ]
        );
        assert_eq!(
            transcription_args(&files, &VoiceSettings::default(), &[], None).len(),
            6
        );

        let q17 = model_preset(Some("qwen3-asr-1.7b")).unwrap().dir(root);
        assert!(find_model(&q17, ModelKind::Qwen3Asr17B).is_none());
        asset_file(&q17, "qwen3-asr-1.7b-q8_0.gguf");
        assert!(find_model(&q17, ModelKind::Qwen3Asr17B).is_some());
    }

    #[test]
    fn preserves_legacy_trailing_backslashes_and_escaped_equals_in_terms() {
        assert_eq!(
            split_term_line(r"folder\=directory"),
            Some(("folder\\".into(), "directory".into()))
        );
        assert_eq!(
            split_term_line(r"a\=b\=c = x\=y"),
            Some(("a=b=c".into(), r"x\=y".into()))
        );
        assert_eq!(split_term_line(r"folder\"), None);
        assert_eq!(
            split_term_line(r"folder\="),
            Some(("folder\\".into(), String::new()))
        );
        let mut settings = VoiceSettings {
            replacements: BTreeMap::from([
                (r"folder\".into(), "directory".into()),
                (r"a=b".into(), "x=y".into()),
                (r"a\=b".into(), "c".into()),
                ("a==b".into(), "d".into()),
            ]),
            ..Default::default()
        };
        fold_legacy_terms(&mut settings);
        let parsed = Terms::parse(&settings.terms);
        assert_eq!(
            parsed.replacements,
            BTreeMap::from([
                (r"folder\".into(), "directory".into()),
                ("a=b".into(), "x=y".into()),
                (r"a\=b".into(), "c".into()),
                ("a==b".into(), "d".into()),
            ])
        );
    }

    #[test]
    fn terms_parse_words_and_replacements_and_fold_the_legacy_map() {
        let lines = vec![
            "Tailscale".to_owned(),
            "千兆 Scale = Tailscale".into(),
            " clog = Claude ".into(),
            "drop me =".into(),
            "= ignored".into(),
        ];
        let terms = Terms::parse(&lines);
        assert_eq!(terms.words, ["Tailscale", "Tailscale", "Claude", "ignored"]);
        assert_eq!(
            terms.replacements,
            BTreeMap::from([
                ("clog".into(), "Claude".into()),
                ("drop me".into(), String::new()),
                ("千兆 Scale".into(), "Tailscale".into()),
            ])
        );

        let mut voice: VoiceSettings = serde_json::from_value(serde_json::json!({
            "terms": ["Kiro", "C:\\\\foo = bar"],
            "replacements": { "维尔": "Verre", "a = b": "c = d" },
        }))
        .unwrap();
        assert!(voice.developer_terms);
        fold_legacy_terms(&mut voice);
        assert!(voice.replacements.is_empty());
        assert!(serde_json::to_value(&voice)
            .unwrap()
            .get("replacements")
            .is_none());
        let migrated = Terms::parse(&voice.terms);
        assert_eq!(
            migrated.replacements.get("维尔").map(String::as_str),
            Some("Verre")
        );
        assert_eq!(
            migrated.replacements.get("a = b").map(String::as_str),
            Some("c = d")
        );
        assert_eq!(
            migrated.replacements.get("C:\\\\foo").map(String::as_str),
            Some("bar")
        );
    }

    #[test]
    fn removes_only_standalone_fillers() {
        for (input, expected) in [
            ("嗯……我想想，先把这个改了吧。", "我想想，先把这个改了吧。"),
            ("好，嗯，就这样", "好，就这样"),
            ("好嗯，走吧", "好，走吧"),
            ("嗯嗯。", ""),
            ("呃 那个文件删掉", "那个文件删掉"),
            (
                "Um, I think, uh, we should ship it",
                "I think, we should ship it",
            ),
            ("so um we wait", "so we wait"),
            ("Hmm.", ""),
        ] {
            assert_eq!(remove_fillers(input), expected, "{input}");
        }
        for unchanged in [
            "那个文件",
            "额度用完了",
            "好啊",
            "umbrella",
            "uh-huh",
            "Rum",
            "唔该",
            "Make the gap 5 mm wide.",
            "Use mm, not inches.",
            "间距改成 8 mm，边距 10 mm。",
        ] {
            assert_eq!(remove_fillers(unchanged), unchanged);
        }
    }

    #[test]
    fn cleanup_prompt_lists_spellings_and_appends_instructions() {
        let mut settings = VoiceSettings {
            terms: vec!["Verre".into(), "clog = Claude".into()],
            developer_terms: false,
            cleanup_instructions: Some("  Use simplified Chinese.  ".into()),
            ..Default::default()
        };
        let terms = Terms::parse(&settings.terms);
        let prompt = cleanup_prompt(
            &settings,
            &terms,
            &["Tailclip".into()],
            CleanupMode::Clean,
            "check tailclip config",
        );
        assert!(prompt.contains("Current workspace/agent context terms: Tailclip"));
        assert!(!prompt.contains("hesitation"));
        settings.remove_fillers = true;
        assert!(
            cleanup_prompt(&settings, &terms, &[], CleanupMode::Clean, "check config").contains(
                "\nRemove hesitation sounds such as um, uh, 嗯 and 呃.\nSpell these terms"
            )
        );
        settings.remove_fillers = false;
        assert!(prompt.ends_with(
            "Spell these terms exactly like this: Tailclip, Verre, Claude\n\nUse simplified Chinese."
        ));

        let polish = cleanup_prompt(&settings, &terms, &[], CleanupMode::Polish, "check config");
        assert!(polish.contains("NEVER drop, soften, or invert negations"));

        let polish_zh = cleanup_prompt(
            &settings,
            &terms,
            &["Verre".into()],
            CleanupMode::Polish,
            "帮我检查一下 Verre 代码，不要发版",
        );
        assert!(polish_zh.contains("也严禁把中文翻译成英文"));
        assert!(polish_zh.contains("绝不翻译成中文"));
        assert!(polish_zh.contains("严禁改变人称视角"));
        assert!(polish_zh.contains("当前项目与代理上下文词汇：Verre"));

        assert_eq!(
            validate_cleanup_output(
                "嗯，用 P N P M 装依赖",
                "<think>ok</think>\n用 pnpm 装依赖",
                CleanupMode::Clean
            ),
            Ok("用 pnpm 装依赖")
        );
        assert!(validate_cleanup_output("fix the bug", "", CleanupMode::Clean).is_err());
        assert!(validate_cleanup_output(
            "帮我看看这个报错是什么意思",
            "这个报错的意思是：你的依赖版本冲突了，需要把 lock 文件删掉，然后重新安装一遍所有依赖，再运行测试确认问题已经解决。",
            CleanupMode::Clean
        )
        .is_err());
    }

    #[tokio::test]
    async fn cleanup_sends_the_transcript_to_the_local_model_and_reapplies_replacements() {
        use axum::{routing::post, Json, Router};
        let seen = Arc::new(Mutex::new(None::<serde_json::Value>));
        let captured = Arc::clone(&seen);
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<serde_json::Value>| {
                let captured = Arc::clone(&captured);
                async move {
                    *captured.lock().unwrap() = Some(body);
                    Json(serde_json::json!({
                        "choices": [{ "message": { "content": "用 clog 改一下 README" } }]
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });

        let dir = tempfile::tempdir().unwrap();
        let voice_root = dir.path().to_path_buf();
        let manager = VoiceManager::default();
        let mut settings = VoiceSettings {
            terms: vec!["clog = Claude".into()],
            ..Default::default()
        };
        let unchanged = manager
            .cleanup(
                || Ok(voice_root.clone()),
                &settings,
                VoiceCleanupParams {
                    text: "原文".into(),
                    context_terms: None,
                    mode: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(unchanged.text, "原文");
        assert!(!unchanged.changed);

        settings.cleanup_url = Some(format!("http://{address}/v1/chat/completions"));
        settings.cleanup_model = Some("qwen3:4b".into());
        let result = manager
            .cleanup(
                || Ok(voice_root.clone()),
                &settings,
                VoiceCleanupParams {
                    text: "嗯用 clog 改一下 read me".into(),
                    context_terms: Some(vec!["Confidential-Client-Project".into()]),
                    mode: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(result.text, "用 Claude 改一下 README");
        assert!(result.changed);
        let body = seen.lock().unwrap().take().unwrap();
        assert_eq!(body["model"], "qwen3:4b");
        assert_eq!(body["temperature"], 0);
        assert_eq!(
            body["messages"][1]["content"],
            "<transcript>\n嗯用 clog 改一下 read me\n</transcript>"
        );
        let sys_prompt = body["messages"][0]["content"].as_str().unwrap();
        assert!(
            !sys_prompt.contains("Confidential-Client-Project"),
            "External cleanup endpoint must NEVER receive implicit workspace context terms"
        );
        assert!(sys_prompt.contains("请严格按如下拼写这些术语：Claude"));

        settings.cleanup_url = Some(format!("http://{address}/missing"));
        let error = manager
            .cleanup(
                || Ok(voice_root.clone()),
                &settings,
                VoiceCleanupParams {
                    text: "原文".into(),
                    context_terms: None,
                    mode: None,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::AgentUnavailable);
        assert!(error.message.contains("HTTP 404"), "{}", error.message);
    }

    #[test]
    fn joins_spelled_out_capitals_only() {
        assert_eq!(join_spelled_letters("用P N P M装一下"), "用PNPM装一下");
        assert_eq!(
            join_spelled_letters("检查一下T L S的H T T P S证书"),
            "检查一下TLS的HTTPS证书"
        );
        assert_eq!(join_spelled_letters("A B testing"), "AB testing");
        for unchanged in [
            "Plan A",
            "I am here",
            "Run A, then B",
            "use X Ray",
            "pnpm",
            "I/O",
        ] {
            assert_eq!(join_spelled_letters(unchanged), unchanged);
        }
    }

    #[test]
    fn only_reads_the_punctuation_result_line() {
        let entry = |direction, text: &str| RawEntry {
            ts: 0,
            direction,
            text: text.into(),
        };
        let mut log: Vec<_> = [
            "OfflinePunctuationConfig(model=ct-transformer)",
            "Elapsed seconds: 0.567 s",
            "Input text: 你好 Verre",
            "Output text: ",
        ]
        .into_iter()
        .map(|line| entry(RawDirection::Stderr, line))
        .collect();
        assert_eq!(parse_punctuation_output(&log), None);
        log.push(entry(RawDirection::Received, "你好，Verre。"));
        assert_eq!(
            parse_punctuation_output(&log).as_deref(),
            Some("你好，Verre。")
        );
        log.push(entry(RawDirection::Received, "unexpected extra output"));
        assert_eq!(parse_punctuation_output(&log), None);
    }

    #[tokio::test]
    async fn reports_and_removes_models_independently_of_legacy_assets() {
        let root = tempfile::tempdir().unwrap();
        let voice = root.path().join("voice");
        let manager = VoiceManager::default();
        let settings = VoiceSettings::default();
        asset_file(&voice, "model/old/model.int8.onnx");
        asset_file(&voice, "model/old/tokens.txt");
        let binary = asset_file(
            &voice.join("runtime/bin"),
            &executable("sherpa-onnx-offline"),
        );
        let status = manager.status(&voice, &settings);
        assert_eq!(status.active_model_id, "sense-voice");
        assert!(!status.installed);
        assert!(!status.ready);
        assert_eq!(
            status.download_bytes,
            model_preset(Some("sense-voice")).unwrap().download_bytes() + SILERO_VAD_ONNX.bytes
        );
        assert_eq!(status.models.iter().filter(|model| model.active).count(), 1);

        let sense = model_preset(Some("sense-voice")).unwrap().dir(&voice);
        asset_file(&sense, "model.int8.onnx");
        asset_file(&sense, "tokens.txt");
        asset_file(&sense, "punct/model.onnx");
        let qwen = model_preset(Some("qwen3-asr")).unwrap().dir(&voice);
        for name in [
            "conv_frontend.onnx",
            "encoder.onnx",
            "decoder.onnx",
            "tokenizer/tokenizer.json",
        ] {
            asset_file(&qwen, name);
        }
        let status = manager.status(&voice, &settings);
        assert!(status.installed && status.ready);
        let qwen_info = status.models.iter().find(|m| m.id == "qwen3-asr").unwrap();
        assert!(qwen_info.installed && qwen_info.native_punctuation);
        assert!(qwen_info.installed_bytes > 0);
        let status = manager
            .uninstall(|| Ok(voice.clone()), &settings, Some("sense-voice"))
            .await
            .unwrap();
        assert!(!status.installed);
        let qwen_info = status.models.iter().find(|m| m.id == "qwen3-asr").unwrap();
        assert!(qwen_info.installed && binary.exists());
        manager
            .uninstall(|| Ok(voice.clone()), &settings, Some("qwen3-asr"))
            .await
            .unwrap();
        assert!(!binary.exists());
        assert!(voice.join("model").exists());
        manager
            .uninstall(|| Ok(voice.clone()), &settings, None)
            .await
            .unwrap();
        assert!(!voice.exists());
    }

    #[test]
    fn validates_wav_and_strips_sensevoice_tags() {
        assert!(validate_wav(b"not a wav").is_err());
        let mut wav = vec![0u8; 44];
        wav[0..4].copy_from_slice(b"RIFF");
        wav[8..12].copy_from_slice(b"WAVE");
        assert!(validate_wav(&wav).is_ok());
        assert_eq!(
            strip_sensevoice_tags("<|zh|><|NEUTRAL|><|Speech|>你好 Verre 世界"),
            "你好 Verre 世界"
        );
    }

    #[test]
    fn applies_deterministic_replacements_without_corrupting_words() {
        let rules = BTreeMap::from([
            ("claude code".into(), "Claude Code".into()),
            ("ai".into(), "AI".into()),
            ("维尔".into(), "Verre".into()),
        ]);
        assert_eq!(
            apply_replacements("在维尔里用 claude code 改 main 里的 ai 配置", &rules),
            "在Verre里用 Claude Code 改 main 里的 AI 配置"
        );
    }

    #[test]
    fn replacements_leave_text_that_is_already_written_right() {
        let rules = BTreeMap::from([
            ("claude".into(), "Claude Code".into()),
            ("维尔".into(), "维尔里".into()),
            ("hub".into(), "GitHub hub".into()),
            ("um".into(), String::new()),
        ]);
        for (heard, written) in [
            ("ask claude, not Claude", "ask Claude Code, not Claude Code"),
            (
                "claude code or Claude Code or claude",
                "Claude Code or Claude Code or Claude Code",
            ),
            ("用维尔打开维尔里", "用维尔里打开维尔里"),
            ("the hub on github hub", "the GitHub hub on GitHub hub"),
            ("ask um claude", "ask  Claude Code"),
        ] {
            let once = apply_replacements(heard, &rules);
            assert_eq!(once, written);
            assert_eq!(apply_replacements(&once, &rules), written);
        }
    }

    #[test]
    fn parses_sherpa_json_from_either_stdout_or_stderr() {
        let lines = [
            "Loading model...",
            r#"{"lang":"<|zh|>","text":"<|zh|>测试语音输入"}"#,
        ];
        let text = parse_sherpa_lines(lines.into_iter());
        assert_eq!(strip_sensevoice_tags(&text), "测试语音输入");
    }

    #[test]
    fn validates_voice_endpoint_url_and_cleanup_settings() {
        let mut settings = VoiceSettings::default();
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_ok());
        settings.endpoint_url = Some("http://127.0.0.1:8080/v1/audio/transcriptions".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_ok());
        settings.endpoint_url =
            Some("http://user:pass@127.0.0.1:8080/v1/audio/transcriptions".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.endpoint_url = Some("file:///etc/passwd".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.endpoint_url = None;
        settings.cleanup_url = Some("http://user:pass@127.0.0.1:11434/v1/chat/completions".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.cleanup_url = Some("http://127.0.0.1:11434/v1/chat/completions".into());
        settings.language = Some("zh".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_ok());
        settings.language = Some("klingon".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.language = None;
        settings.cleanup_mode = Some("polish".into());
        settings.cleanup_provider = Some("local".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_ok());
        settings.cleanup_mode = Some("rewrite_everything".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.cleanup_mode = None;
        settings.cleanup_provider = Some("cloud".into());
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        settings.cleanup_provider = None;
        settings.terms = vec![String::new(); MAX_TERMS + 1];
        assert!(validate_settings(&VoiceSettings::default(), &settings).is_err());
        assert!(validate_settings(&settings.clone(), &settings).is_ok());
    }

    #[test]
    fn cleans_stale_tmp_entries_inside_voice_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let tmp_dir = root.join(".tmpLeftover");
        fs::create_dir_all(&tmp_dir).unwrap();
        fs::write(tmp_dir.join("part"), b"123").unwrap();
        let tmp_file = root.join(".tmpFile");
        fs::write(&tmp_file, b"456").unwrap();
        let keep = root.join("models");
        fs::create_dir_all(&keep).unwrap();

        cleanup_stale_temp(root, Some(Duration::from_secs(1800)));
        assert!(tmp_dir.exists() && tmp_file.exists());

        cleanup_stale_temp(root, None);
        assert!(!tmp_dir.exists() && !tmp_file.exists());
        assert!(keep.exists());
    }

    #[test]
    fn resolves_chained_tar_file_symlinks_and_rejects_escapes_and_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        asset_file(root, "pkg/lib/libcrispasr.0.8.60.dylib");
        fs::create_dir_all(root.join("pkg/lib")).unwrap();
        let links = std::collections::HashMap::from([
            (
                PathBuf::from("pkg/lib/libcrispasr.1.dylib"),
                PathBuf::from("libcrispasr.0.8.60.dylib"),
            ),
            (
                PathBuf::from("pkg/lib/libcrispasr.dylib"),
                PathBuf::from("libcrispasr.1.dylib"),
            ),
            (PathBuf::from("pkg/src"), PathBuf::from("lib")),
            (
                PathBuf::from("pkg/lib/escape.dylib"),
                PathBuf::from("../../../../etc/passwd"),
            ),
            (PathBuf::from("pkg/lib/cycle_a"), PathBuf::from("cycle_b")),
            (PathBuf::from("pkg/lib/cycle_b"), PathBuf::from("cycle_a")),
        ]);
        assert_eq!(
            resolve_tar_file_symlink(root, Path::new("pkg/lib/libcrispasr.dylib"), &links),
            Some(PathBuf::from("pkg/lib/libcrispasr.0.8.60.dylib"))
        );
        assert_eq!(
            resolve_tar_file_symlink(root, Path::new("pkg/src"), &links),
            None,
            "Directory symlinks must be skipped"
        );
        assert_eq!(
            resolve_tar_file_symlink(root, Path::new("pkg/lib/escape.dylib"), &links),
            None,
            "Escaping symlinks must be rejected"
        );
        assert_eq!(
            resolve_tar_file_symlink(root, Path::new("pkg/lib/cycle_a"), &links),
            None,
            "Cyclic symlinks must be rejected"
        );
        assert!(is_skippable_runtime_dev_file(Path::new(
            "libcrispasr/src/Release/crispasr-core.lib"
        )));
        assert!(is_skippable_runtime_dev_file(Path::new(
            "libcrispasr/include/crispasr.h"
        )));
        assert!(is_skippable_runtime_dev_file(Path::new(
            "libcrispasr/bin/whisper.dll"
        )));
        assert!(!is_skippable_runtime_dev_file(Path::new(
            "libcrispasr/bin/crispasr.dll"
        )));
    }

    #[test]
    fn unpack_tar_filters_crispasr_dev_files_and_keeps_runtime_libs() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("libcrispasr.tar.gz");
        {
            let file = File::create(&archive).unwrap();
            let enc = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
            let mut builder = tar::Builder::new(enc);
            for (path, body) in [
                ("libcrispasr/bin/crispasr.dll", b"dll" as &[u8]),
                ("libcrispasr/bin/ggml.dll", b"ggml"),
                ("libcrispasr/bin/ggml-base.dll", b"base"),
                ("libcrispasr/bin/ggml-cpu.dll", b"cpu"),
                ("libcrispasr/bin/whisper.dll", b"unused"),
                ("libcrispasr/src/Release/crispasr-core.lib", b"staticlib"),
                ("libcrispasr/include/crispasr.h", b"header"),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, path, body).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        let dest = dir.path().join("out");
        fs::create_dir_all(&dest).unwrap();
        let file = File::open(&archive).unwrap();
        unpack_tar(flate2::read::GzDecoder::new(file), &dest, true).unwrap();
        assert!(dest.join("libcrispasr/bin/crispasr.dll").exists());
        assert!(dest.join("libcrispasr/bin/ggml.dll").exists());
        assert!(dest.join("libcrispasr/bin/ggml-base.dll").exists());
        assert!(dest.join("libcrispasr/bin/ggml-cpu.dll").exists());
        assert!(!dest.join("libcrispasr/bin/whisper.dll").exists());
        assert!(!dest
            .join("libcrispasr/src/Release/crispasr-core.lib")
            .exists());
        assert!(!dest.join("libcrispasr/include/crispasr.h").exists());
        #[cfg(target_os = "windows")]
        assert!(crispasr::find_library(&dest).is_some());
    }

    #[test]
    fn sensevoice_warmup_key_ignores_context_and_qwen_matches_warmup_context() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Fake sherpa runtime + C API lib
        asset_file(
            root,
            &format!("runtime/bin/{}", executable("sherpa-onnx-offline")),
        );
        #[cfg(target_os = "windows")]
        asset_file(root, "runtime/bin/sherpa-onnx-c-api.dll");
        #[cfg(target_os = "macos")]
        asset_file(root, "runtime/lib/libsherpa-onnx-c-api.dylib");
        #[cfg(all(unix, not(target_os = "macos")))]
        asset_file(root, "runtime/lib/libsherpa-onnx-c-api.so");

        let sense_dir = model_preset(Some("sense-voice")).unwrap().dir(root);
        asset_file(&sense_dir, "model.int8.onnx");
        asset_file(&sense_dir, "tokens.txt");
        asset_file(&sense_dir, "punct/model.onnx");
        let settings = VoiceSettings {
            model_id: Some("sense-voice".into()),
            ..Default::default()
        };
        let k_empty = warm_asr_key(root, &settings, None, &[]).unwrap().0;
        let k_ctx = warm_asr_key(root, &settings, None, &["Verre".into(), "Codex".into()])
            .unwrap()
            .0;
        assert_eq!(
            k_empty, k_ctx,
            "SenseVoice warm key must not reload when context terms change"
        );

        let qwen_dir = model_preset(Some("qwen3-asr")).unwrap().dir(root);
        asset_file(&qwen_dir, "conv_frontend.onnx");
        asset_file(&qwen_dir, "encoder.int8.onnx");
        asset_file(&qwen_dir, "decoder.int8.onnx");
        asset_file(&qwen_dir, "tokenizer/tokenizer.json");
        let qwen_settings = VoiceSettings {
            model_id: Some("qwen3-asr".into()),
            ..Default::default()
        };
        let ctx = vec!["Verre".into(), "Codex".into()];
        let k_warm = warm_asr_key(root, &qwen_settings, None, &ctx).unwrap().0;
        let k_transcribe = warm_asr_key(root, &qwen_settings, None, &ctx).unwrap().0;
        assert_eq!(k_warm, k_transcribe);
    }

    #[tokio::test]
    async fn partial_install_and_missing_vad_are_visible_and_cleanable() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manager = VoiceManager::default();

        // Simulate an existing SenseVoice install upgraded without silero_vad.onnx
        asset_file(
            root,
            &format!("runtime/bin/{}", executable("sherpa-onnx-offline")),
        );
        let sense_dir = model_preset(Some("sense-voice")).unwrap().dir(root);
        asset_file(&sense_dir, "model.int8.onnx");
        asset_file(&sense_dir, "tokens.txt");
        asset_file(&sense_dir, "punct/model.onnx");
        let settings = VoiceSettings::default();
        let st = manager.status(root, &settings);
        assert!(st.installed);
        assert!(!st.vad_installed);
        assert_eq!(st.download_bytes, SILERO_VAD_ONNX.bytes);

        // Simulate a partial Qwen3-ASR 1.7B download where the GGUF file exists with incomplete bytes
        let q17_dir = model_preset(Some("qwen3-asr-1.7b")).unwrap().dir(root);
        asset_file(&q17_dir, "qwen3-asr-1.7b-q8_0.gguf");
        let st2 = manager.status(root, &settings);
        let q17_info = st2
            .models
            .iter()
            .find(|m| m.id == "qwen3-asr-1.7b")
            .unwrap();
        assert!(!q17_info.installed);
        assert!(q17_info.installed_bytes > 0);
        // Uninstalling a partial model removes its leftover files cleanly
        manager
            .uninstall(|| Ok(root.to_path_buf()), &settings, Some("qwen3-asr-1.7b"))
            .await
            .unwrap();
        let st3 = manager.status(root, &settings);
        let q17_after = st3
            .models
            .iter()
            .find(|m| m.id == "qwen3-asr-1.7b")
            .unwrap();
        assert_eq!(q17_after.installed_bytes, 0);
    }

    #[tokio::test]
    #[ignore = "uses locally installed sherpa-onnx runtime and voice models under ~/.verre/voice"]
    async fn warm_native_voice_engine_benchmarks_qwen3_and_funasr() {
        let voice_root = std::env::home_dir().unwrap().join(".verre/voice");
        let manager = VoiceManager::default();
        for model_id in ["qwen3-asr", "funasr-nano"] {
            let wav_path = files_in(&voice_root.join("models").join(model_id))
                .into_iter()
                .find(|path| {
                    path.extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
                })
                .expect("sample wav");
            let wav_b64 =
                base64::engine::general_purpose::STANDARD.encode(fs::read(&wav_path).unwrap());
            let settings = VoiceSettings {
                model_id: Some(model_id.into()),
                ..Default::default()
            };
            let cold = manager
                .transcribe(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceTranscribeParams {
                        audio_base64: wav_b64.clone(),
                        language: None,
                        context_terms: None,
                    },
                )
                .await
                .unwrap();
            let warm = manager
                .transcribe(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceTranscribeParams {
                        audio_base64: wav_b64,
                        language: None,
                        context_terms: None,
                    },
                )
                .await
                .unwrap();
            assert!(
                !warm.text.trim().is_empty(),
                "{model_id} produced empty output"
            );
            eprintln!(
                "{model_id}: cold={}ms, warm={}ms, text={:?}",
                cold.duration_ms, warm.duration_ms, warm.text
            );
            assert!(
                warm.duration_ms < cold.duration_ms,
                "{model_id}: expected warm ({}) < cold ({})",
                warm.duration_ms,
                cold.duration_ms
            );
        }
        manager.unload().await;
    }

    #[tokio::test]
    #[ignore = "installs from blank VERRE_VOICE_TEST_ROOT and runs real GPU Qwen3-ASR 1.7B Q8_0 + Silero VAD + Qwen3-4B local polishing"]
    async fn real_gpu_asr_and_local_polish_roundtrip() {
        let voice_root = PathBuf::from(
            std::env::var("VERRE_VOICE_TEST_ROOT").expect("set VERRE_VOICE_TEST_ROOT"),
        );
        let wav_path =
            PathBuf::from(std::env::var("VERRE_VOICE_TEST_WAV").expect("set VERRE_VOICE_TEST_WAV"));
        let manager = VoiceManager::default();
        let settings = VoiceSettings {
            model_id: Some("qwen3-asr-1.7b".into()),
            developer_terms: true,
            remove_fillers: true,
            cleanup_mode: Some("clean".into()),
            cleanup_provider: Some("local".into()),
            ..Default::default()
        };

        // Optional: verify real downloaded Windows CPU tarball extraction & library discovery.
        if let Ok(win_cpu_tar) = std::env::var("VERRE_TEST_WIN_CPU_TAR") {
            let cpu_tmp = tempfile::tempdir().unwrap();
            let tar_file = File::open(Path::new(&win_cpu_tar)).unwrap();
            unpack_tar(flate2::read::GzDecoder::new(tar_file), cpu_tmp.path(), true).unwrap();
            let lib = crispasr::find_library(cpu_tmp.path())
                .expect("Windows CPU tarball must yield crispasr.dll");
            let loaded = crispasr::CrispLibrary::load(&lib)
                .expect("Windows CPU crispasr.dll must load cleanly");
            drop(loaded);
            let extracted_bytes = dir_size(cpu_tmp.path());
            eprintln!(
                "Verified real Windows CPU tarball extraction: {} ({} bytes total)",
                lib.display(),
                extracted_bytes
            );
            assert!(
                extracted_bytes < 50_000_000,
                "Dev .lib/.h/whisper.dll files should have been skipped (got {extracted_bytes} bytes)"
            );
        }

        let mut status = manager.status(&voice_root, &settings);
        if !status.installed {
            eprintln!(
                "Installing qwen3-asr-1.7b (Q8_0) from scratch into {} (estimated {} bytes)...",
                voice_root.display(),
                status.download_bytes
            );
            status = manager
                .install(
                    || Ok(voice_root.clone()),
                    &settings,
                    Some("qwen3-asr-1.7b"),
                    |_| (),
                )
                .await
                .expect("from-scratch install of qwen3-asr-1.7b must succeed");
        }
        assert!(status.installed, "qwen3-asr-1.7b should be installed");
        assert!(status.vad_installed, "Silero VAD should be installed");
        assert!(
            !status.accelerator_verified,
            "accelerator should be Detected (unverified) before first GPU load"
        );
        if !status.cleanup_installed {
            eprintln!(
                "Installing local cleanup Qwen3-4B (remaining {} bytes, reusing runtime)...",
                status.cleanup_download_bytes
            );
            assert!(
                status.cleanup_download_bytes < 2_600_000_000,
                "cleanup install should reuse already-installed CrispASR runtime"
            );
            status = manager
                .install(
                    || Ok(voice_root.clone()),
                    &settings,
                    Some(CLEANUP_MODEL_ID),
                    |_| (),
                )
                .await
                .expect("from-scratch install of local cleanup model must succeed");
        }
        assert!(
            status.cleanup_installed,
            "local cleanup should be installed"
        );
        eprintln!(
            "VoiceStatus after install: accel={} ({}) verified={} vad={} warning={:?}",
            status.accelerator,
            status.accelerator_label,
            status.accelerator_verified,
            status.vad_installed,
            status.accelerator_warning
        );

        // 1. Pure silence must be blocked by Silero VAD with zero hallucination.
        let mut silence_wav = Vec::new();
        let silence_samples = vec![0i16; 16_000 * 2];
        let data_bytes = (silence_samples.len() * 2) as u32;
        silence_wav.extend_from_slice(b"RIFF");
        silence_wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        silence_wav.extend_from_slice(b"WAVEfmt ");
        silence_wav.extend_from_slice(&16u32.to_le_bytes());
        silence_wav.extend_from_slice(&1u16.to_le_bytes());
        silence_wav.extend_from_slice(&1u16.to_le_bytes());
        silence_wav.extend_from_slice(&16_000u32.to_le_bytes());
        silence_wav.extend_from_slice(&32_000u32.to_le_bytes());
        silence_wav.extend_from_slice(&2u16.to_le_bytes());
        silence_wav.extend_from_slice(&16u16.to_le_bytes());
        silence_wav.extend_from_slice(b"data");
        silence_wav.extend_from_slice(&data_bytes.to_le_bytes());
        for sample in silence_samples {
            silence_wav.extend_from_slice(&sample.to_le_bytes());
        }
        let silent_out = manager
            .transcribe(
                || Ok(voice_root.clone()),
                &settings,
                VoiceTranscribeParams {
                    audio_base64: base64::engine::general_purpose::STANDARD.encode(&silence_wav),
                    language: None,
                    context_terms: Some(vec!["Verre".into(), "GitHub".into()]),
                },
            )
            .await
            .unwrap();
        assert!(
            silent_out.text.trim().is_empty(),
            "Silero VAD should drop pure silence, got {:?}",
            silent_out.text
        );
        eprintln!(
            "Silence VAD check: {}ms -> {:?}",
            silent_out.duration_ms, silent_out.text
        );

        // 2. Real spoken WAV through Qwen3-ASR 1.7B Q8_0 GPU, including leading-silence tests
        // (0ms, 500ms, 1500ms) to prove centisecond VAD cropping never clips the start of speech.
        let speech_wav = fs::read(&wav_path).unwrap();
        let (_, base_pcm) = hardware::decode_wav_pcm16_f32(&speech_wav).unwrap();
        let build_wav = |samples: &[f32]| -> Vec<u8> {
            let mut wav = Vec::with_capacity(44 + samples.len() * 2);
            let data_bytes = (samples.len() * 2) as u32;
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&16_000u32.to_le_bytes());
            wav.extend_from_slice(&32_000u32.to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for &s in samples {
                let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                wav.extend_from_slice(&v.to_le_bytes());
            }
            wav
        };
        for lead_ms in [0usize, 500, 1500] {
            let mut padded = vec![0.0f32; 16 * lead_ms];
            padded.extend_from_slice(&base_pcm);
            padded.extend(std::iter::repeat_n(0.0f32, 16_000)); // 1s trailing silence
            let b64 = base64::engine::general_purpose::STANDARD.encode(build_wav(&padded));
            let asr_res = manager
                .transcribe(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceTranscribeParams {
                        audio_base64: b64,
                        language: None,
                        context_terms: Some(vec!["Verre".into(), "GitHub".into(), "Rust".into()]),
                    },
                )
                .await
                .unwrap();
            let after_asr = manager.status(&voice_root, &settings);
            eprintln!(
                "Qwen3-ASR 1.7B Q8_0 GPU (lead={lead_ms}ms): {}ms | accel={} (verified={}) | warning={:?} | text={:?}",
                asr_res.duration_ms,
                after_asr.accelerator_label,
                after_asr.accelerator_verified,
                after_asr.accelerator_warning,
                asr_res.text
            );
            assert!(
                after_asr.accelerator_verified,
                "Expected verified GPU backend after loading Qwen3-ASR 1.7B"
            );
            assert!(
                asr_res.text.contains("请帮我") || asr_res.text.contains("检查"),
                "Leading speech was clipped with lead_ms={lead_ms}: {:?}",
                asr_res.text
            );
            assert!(
                asr_res.text.contains("不要修改") && asr_res.text.contains("不要发版"),
                "Prohibitions missing with lead_ms={lead_ms}: {:?}",
                asr_res.text
            );
        }

        // 3. Local Qwen3-4B polishing via CrispASR GPU in both `clean` and `polish` modes.
        let messy = "嗯就是那个，帮我检查一下 github 上 verre 仓库的 v0.7.0 版本的 rust 代码，三十秒不对改成二十五秒超时，然后先不要修改配置文件，也不要发版";
        for mode in ["clean", "polish"] {
            let started = Instant::now();
            let polished = manager
                .cleanup(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceCleanupParams {
                        text: messy.into(),
                        context_terms: Some(vec!["Verre".into(), "Codex".into()]),
                        mode: Some(mode.into()),
                    },
                )
                .await
                .unwrap();
            eprintln!(
                "Local Qwen3-4B ({mode}): {}ms | changed={} | fallback={:?} | out={:?}",
                started.elapsed().as_millis(),
                polished.changed,
                polished.fallback_reason,
                polished.text
            );
            assert!(
                polished.fallback_reason.is_none(),
                "mode {mode} unexpectedly triggered fallback: {:?}",
                polished.fallback_reason
            );
            assert!(
                polished.text.contains("不要") || polished.text.contains("别"),
                "mode {mode} dropped prohibition: {:?}",
                polished.text
            );
        }

        manager.unload().await;
    }

    #[tokio::test]
    #[ignore = "replays local voice-eval sample JSON+WAV pairs from VERRE_VOICE_AB_SAMPLES against VERRE_VOICE_TEST_ROOT"]
    async fn replay_local_voice_eval_samples() {
        let voice_root = PathBuf::from(
            std::env::var("VERRE_VOICE_TEST_ROOT").expect("set VERRE_VOICE_TEST_ROOT"),
        );
        let samples_dir = PathBuf::from(
            std::env::var("VERRE_VOICE_AB_SAMPLES").expect("set VERRE_VOICE_AB_SAMPLES"),
        );
        let mut entries: Vec<(u64, serde_json::Value)> = fs::read_dir(&samples_dir)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
            .filter_map(|e| {
                let val: serde_json::Value =
                    serde_json::from_str(&fs::read_to_string(e.path()).ok()?).ok()?;
                let num = val["number"].as_u64().unwrap_or(0);
                Some((num, val))
            })
            .collect();
        entries.sort_by_key(|(num, _)| *num);
        assert!(!entries.is_empty(), "no sample JSON files found");

        let manager = VoiceManager::default();
        let settings = VoiceSettings {
            model_id: Some("qwen3-asr-1.7b".into()),
            developer_terms: true,
            remove_fillers: false,
            cleanup_mode: Some("clean".into()),
            cleanup_provider: Some("local".into()),
            ..Default::default()
        };

        let mut fallbacks = 0usize;
        for (num, sample) in &entries {
            let category = sample["category"].as_str().unwrap_or("");
            let reference = sample["ref"].as_str().unwrap_or("");
            let old_raw = sample["raw"].as_str().unwrap_or("");
            let old_clean = sample["clean"].as_str().unwrap_or("");
            let old_polish = sample["polish"].as_str().unwrap_or("");
            let ctx: Vec<String> = sample["context"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let wav_file = sample["audio"][0]["file"].as_str().unwrap();
            let wav_bytes = fs::read(samples_dir.join(wav_file)).unwrap();
            let b64 = base64::engine::general_purpose::STANDARD.encode(&wav_bytes);

            let asr = manager
                .transcribe(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceTranscribeParams {
                        audio_base64: b64,
                        language: None,
                        context_terms: Some(ctx.clone()),
                    },
                )
                .await
                .unwrap();

            let t_clean = Instant::now();
            let clean = manager
                .cleanup(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceCleanupParams {
                        text: asr.text.clone(),
                        context_terms: Some(ctx.clone()),
                        mode: Some("clean".into()),
                    },
                )
                .await
                .unwrap();
            let clean_ms = t_clean.elapsed().as_millis();

            let t_polish = Instant::now();
            let polish = manager
                .cleanup(
                    || Ok(voice_root.clone()),
                    &settings,
                    VoiceCleanupParams {
                        text: asr.text.clone(),
                        context_terms: Some(ctx.clone()),
                        mode: Some("polish".into()),
                    },
                )
                .await
                .unwrap();
            let polish_ms = t_polish.elapsed().as_millis();

            if clean.fallback_reason.is_some() || polish.fallback_reason.is_some() {
                fallbacks += 1;
            }
            eprintln!("=== #{num:02} [{category}] ===");
            eprintln!("  REF       : {reference}");
            eprintln!("  OLD raw   : {old_raw}");
            eprintln!("  NEW raw   : {} ({} ms)", asr.text, asr.duration_ms);
            eprintln!("  OLD clean : {old_clean}");
            eprintln!(
                "  NEW clean : {} ({clean_ms} ms, fb={:?})",
                clean.text, clean.fallback_reason
            );
            eprintln!("  OLD polish: {old_polish}");
            eprintln!(
                "  NEW polish: {} ({polish_ms} ms, fb={:?})",
                polish.text, polish.fallback_reason
            );
        }
        manager.unload().await;
        eprintln!(
            "\nSummary: replayed {} samples, fallbacks={fallbacks}",
            entries.len()
        );
    }
}
