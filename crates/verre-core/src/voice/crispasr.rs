use std::{
    ffi::{c_char, c_int, CStr, CString},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
};

use libloading::Library;
use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::ErrorCode;

use super::hardware::{
    cuda_free_vram_bytes, load_library, normalize_speech_pcm, probe_ggml_accelerator, symbol,
    Accelerator, PcmStats,
};

/// Minimum free CUDA VRAM required before offloading a model to GPU; below this threshold Windows
/// WDDM silently spills CUDA allocations into PCIe system RAM, slowing inference 15-150x.
const ASR_MIN_GPU_VRAM_BYTES: u64 = 3_000 * 1024 * 1024;
const CLEANUP_MIN_GPU_VRAM_BYTES: u64 = 2_800 * 1024 * 1024;

enum CrispSession {}
enum CrispSessionResult {}
enum CrispChatSession {}

#[repr(C)]
#[derive(Copy, Clone)]
struct OpenParamsV1 {
    abi_version: c_int,
    n_threads: c_int,
    use_gpu: c_int,
    verbosity: c_int,
    flash_attn: c_int,
    n_gpu_layers: c_int,
    reserved: [c_int; 6],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct ChatError {
    code: i32,
    message: [c_char; 256],
}

#[repr(C)]
#[derive(Copy, Clone)]
struct ChatMessage {
    role: *const c_char,
    content: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct ChatOpenParams {
    n_threads: i32,
    n_threads_batch: i32,
    n_ctx: i32,
    n_batch: i32,
    n_ubatch: i32,
    n_gpu_layers: i32,
    use_mmap: bool,
    use_mlock: bool,
    embeddings: bool,
    chat_template: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct ChatGenerateParams {
    max_tokens: i32,
    temperature: f32,
    top_k: i32,
    top_p: f32,
    min_p: f32,
    repeat_penalty: f32,
    repeat_last_n: i32,
    seed: u32,
    stop: *const *const c_char,
    n_stop: usize,
    prefill_only: bool,
}

type SetGpuBackendFn = unsafe extern "C" fn(*const c_char);
type SessionOpenWithParamsFn =
    unsafe extern "C" fn(*const c_char, *const c_char, *const OpenParamsV1) -> *mut CrispSession;
type SessionSetHotwordsFn = unsafe extern "C" fn(*mut CrispSession, *const c_char, f32) -> c_int;
type SessionSetMaxNewTokensFn = unsafe extern "C" fn(*mut CrispSession, c_int) -> c_int;
type SessionTranscribeLangFn = unsafe extern "C" fn(
    *mut CrispSession,
    *const f32,
    c_int,
    *const c_char,
) -> *mut CrispSessionResult;
type ResultNSegmentsFn = unsafe extern "C" fn(*mut CrispSessionResult) -> c_int;
type ResultSegmentTextFn = unsafe extern "C" fn(*mut CrispSessionResult, c_int) -> *const c_char;
type ResultFreeFn = unsafe extern "C" fn(*mut CrispSessionResult);
type SessionCloseFn = unsafe extern "C" fn(*mut CrispSession);

type VadSegmentsFn = unsafe extern "C" fn(
    *const c_char,
    *const f32,
    c_int,
    c_int,
    f32,
    c_int,
    c_int,
    c_int,
    bool,
    *mut *mut f32,
) -> c_int;
type VadFreeFn = unsafe extern "C" fn(*mut f32);

type ChatOpenParamsDefaultFn = unsafe extern "C" fn(*mut ChatOpenParams);
type ChatGenerateParamsDefaultFn = unsafe extern "C" fn(*mut ChatGenerateParams);
type ChatOpenFn = unsafe extern "C" fn(
    *const c_char,
    *const ChatOpenParams,
    *mut ChatError,
) -> *mut CrispChatSession;
type ChatCloseFn = unsafe extern "C" fn(*mut CrispChatSession);
type ChatResetFn = unsafe extern "C" fn(*mut CrispChatSession, *mut ChatError) -> i32;
type ChatGenerateFn = unsafe extern "C" fn(
    *mut CrispChatSession,
    *const ChatMessage,
    usize,
    *const ChatGenerateParams,
    *mut ChatError,
) -> *mut c_char;
type ChatStringFreeFn = unsafe extern "C" fn(*mut c_char);

pub(super) struct CrispLibrary {
    path: PathBuf,
    lib: Library,
}

unsafe impl Send for CrispLibrary {}
unsafe impl Sync for CrispLibrary {}

impl CrispLibrary {
    pub(super) fn load(path: &Path) -> Result<Arc<Self>> {
        let lib = load_library(path)?;
        Ok(Arc::new(Self {
            path: path.to_path_buf(),
            lib,
        }))
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn dir(&self) -> Option<&Path> {
        self.path.parent()
    }
}

pub(super) fn find_library(runtime_dir: &Path) -> Option<PathBuf> {
    let files = super::files_in(runtime_dir);
    #[cfg(target_os = "windows")]
    {
        super::find_named(&files, "crispasr.dll")
    }
    #[cfg(target_os = "macos")]
    {
        super::find_named(&files, "libcrispasr.dylib").or_else(|| {
            files.into_iter().find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libcrispasr.") && n.ends_with(".dylib"))
            })
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        super::find_named(&files, "libcrispasr.so").or_else(|| {
            files.into_iter().find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("libcrispasr.so."))
            })
        })
    }
}

pub(super) struct CrispAsrEngine {
    session: *mut CrispSession,
    model_label: &'static str,
    vad_model_path: Option<CString>,
    set_hotwords: Option<SessionSetHotwordsFn>,
    transcribe_lang: SessionTranscribeLangFn,
    result_n_segments: ResultNSegmentsFn,
    result_segment_text: ResultSegmentTextFn,
    result_free: ResultFreeFn,
    session_close: SessionCloseFn,
    vad_segments: Option<VadSegmentsFn>,
    vad_free: Option<VadFreeFn>,
    threads: i32,
    active_backend: Accelerator,
    fallback_warning: Option<String>,
    vad_warning: Option<String>,
    // Keep library alive until after session_close runs.
    _lib: Arc<CrispLibrary>,
}

unsafe impl Send for CrispAsrEngine {}

impl Drop for CrispAsrEngine {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe { (self.session_close)(self.session) };
            self.session = null_mut();
        }
    }
}

impl CrispAsrEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn load(
        lib: Arc<CrispLibrary>,
        model_label: &'static str,
        model_path: &Path,
        vad_model_path: Option<&Path>,
        expected_accel: Accelerator,
        threads: i32,
    ) -> Result<Self> {
        let open_with_params =
            symbol::<SessionOpenWithParamsFn>(&lib.lib, b"crispasr_session_open_with_params\0")?;
        let set_hotwords =
            symbol::<SessionSetHotwordsFn>(&lib.lib, b"crispasr_session_set_hotwords\0").ok();
        let set_max_new_tokens =
            symbol::<SessionSetMaxNewTokensFn>(&lib.lib, b"crispasr_session_set_max_new_tokens\0")
                .ok();
        let transcribe_lang =
            symbol::<SessionTranscribeLangFn>(&lib.lib, b"crispasr_session_transcribe_lang\0")?;
        let result_n_segments =
            symbol::<ResultNSegmentsFn>(&lib.lib, b"crispasr_session_result_n_segments\0")?;
        let result_segment_text =
            symbol::<ResultSegmentTextFn>(&lib.lib, b"crispasr_session_result_segment_text\0")?;
        let result_free = symbol::<ResultFreeFn>(&lib.lib, b"crispasr_session_result_free\0")?;
        let session_close = symbol::<SessionCloseFn>(&lib.lib, b"crispasr_session_close\0")?;
        let set_gpu_backend =
            symbol::<SetGpuBackendFn>(&lib.lib, b"crispasr_set_gpu_backend\0").ok();

        let vad_segments = symbol::<VadSegmentsFn>(&lib.lib, b"crispasr_vad_segments\0").ok();
        let vad_free = symbol::<VadFreeFn>(&lib.lib, b"crispasr_vad_free\0").ok();

        let mut active_backend = expected_accel;
        let mut fallback_warning = None;
        if expected_accel == Accelerator::Cuda {
            if let Some(free) = lib.dir().and_then(cuda_free_vram_bytes) {
                if free < ASR_MIN_GPU_VRAM_BYTES {
                    active_backend = Accelerator::Cpu;
                    fallback_warning = Some(format!(
                        "Low free GPU memory ({:.1} GB available) for {model_label}; running on CPU to avoid system-memory slowdown.",
                        free as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }
            }
        }

        if let Some(set_pref) = set_gpu_backend {
            let pref = match active_backend {
                Accelerator::Cuda => "cuda",
                Accelerator::Metal => "metal",
                Accelerator::Vulkan => "vulkan",
                Accelerator::Cpu => "",
            };
            if let Ok(pref_c) = CString::new(pref) {
                unsafe { set_pref(pref_c.as_ptr()) };
            }
        }

        let model_c = path_cstr(model_path)?;
        let backend_c = CString::new("qwen3").expect("valid backend name");

        let mut params = OpenParamsV1 {
            abi_version: 2,
            n_threads: threads.max(1),
            use_gpu: i32::from(active_backend.is_gpu()),
            verbosity: 0,
            flash_attn: 1,
            n_gpu_layers: if active_backend.is_gpu() { -1 } else { 0 },
            reserved: [0; 6],
        };

        let mut session =
            unsafe { open_with_params(model_c.as_ptr(), backend_c.as_ptr(), &params) };
        if session.is_null() && active_backend.is_gpu() {
            params.use_gpu = 0;
            params.n_gpu_layers = 0;
            session = unsafe { open_with_params(model_c.as_ptr(), backend_c.as_ptr(), &params) };
            active_backend = Accelerator::Cpu;
            fallback_warning = Some(format!(
                "GPU acceleration ({}) failed to initialize {model_label}; running on CPU.",
                expected_accel.label()
            ));
        }
        if session.is_null() {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Failed to load {model_label} model"),
            ));
        }

        if fallback_warning.is_none() {
            if let Some(probed) = lib.dir().and_then(probe_ggml_accelerator) {
                if active_backend.is_gpu() && !probed.is_gpu() {
                    active_backend = Accelerator::Cpu;
                    fallback_warning = Some(format!(
                        "GPU acceleration ({}) was not available for {model_label}; running on CPU.",
                        expected_accel.label()
                    ));
                } else if active_backend.is_gpu() {
                    active_backend = probed;
                }
            }
        }

        if let Some(set_max) = set_max_new_tokens {
            unsafe { set_max(session, 512) };
        }

        let vad_model_path = vad_model_path.and_then(|p| path_cstr(p).ok());
        let vad_warning = if vad_model_path.is_some()
            && (vad_segments.is_none() || vad_free.is_none())
        {
            Some("Voice activity detection symbols were unavailable in this runtime; transcribing full clips.".into())
        } else {
            None
        };

        Ok(Self {
            session,
            model_label,
            vad_model_path,
            set_hotwords,
            transcribe_lang,
            result_n_segments,
            result_segment_text,
            result_free,
            session_close,
            vad_segments,
            vad_free,
            threads: threads.max(1),
            active_backend,
            fallback_warning,
            vad_warning,
            _lib: lib,
        })
    }

    pub(super) fn active_backend(&self) -> Accelerator {
        self.active_backend
    }

    pub(super) fn fallback_warning(&self) -> Option<&str> {
        self.fallback_warning
            .as_deref()
            .or(self.vad_warning.as_deref())
    }

    pub(super) fn transcribe(
        &mut self,
        pcm: &[f32],
        language: Option<&str>,
        vocabulary: &[String],
    ) -> Result<String> {
        if pcm.is_empty() {
            return Ok(String::new());
        }
        let (normalized, stats) = normalize_speech_pcm(pcm);
        let speech = match self.filter_with_vad(&normalized, stats) {
            Some(slice) => slice,
            None => return Ok(String::new()),
        };
        if speech.is_empty() {
            return Ok(String::new());
        }

        if let Some(set_hotwords) = self.set_hotwords {
            let joined = vocabulary.join(", ");
            if let Ok(hotwords_c) = CString::new(joined) {
                unsafe { set_hotwords(self.session, hotwords_c.as_ptr(), 0.0) };
            }
        }

        let n_samples = i32::try_from(speech.len())
            .map_err(|_| AgentError::new(ErrorCode::BadRequest, "Audio clip is too large"))?;
        let lang_str = match language {
            Some("zh") => "zh",
            Some("en") => "en",
            Some("ja") => "ja",
            Some("ko") => "ko",
            Some("yue") => "yue",
            _ => "auto",
        };
        let lang_c = CString::new(lang_str).expect("valid language");

        let result = unsafe {
            (self.transcribe_lang)(self.session, speech.as_ptr(), n_samples, lang_c.as_ptr())
        };
        if result.is_null() {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("{} transcription failed", self.model_label),
            ));
        }

        let count = unsafe { (self.result_n_segments)(result) };
        let mut out = String::new();
        for index in 0..count {
            let ptr = unsafe { (self.result_segment_text)(result, index) };
            if ptr.is_null() {
                continue;
            }
            let part = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !out.is_empty() && !out.ends_with(' ') && trimmed.is_ascii() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
        unsafe { (self.result_free)(result) };
        Ok(out.trim().to_owned())
    }

    fn filter_with_vad<'a>(&mut self, pcm: &'a [f32], stats: PcmStats) -> Option<&'a [f32]> {
        let (Some(vad_path), Some(vad_segments), Some(vad_free)) =
            (&self.vad_model_path, self.vad_segments, self.vad_free)
        else {
            return Some(pcm);
        };
        // Avoid rejecting ultra-short utterances; short words under 400ms pass through directly.
        if pcm.len() < 6_400 {
            return Some(pcm);
        }
        let Ok(n_samples) = i32::try_from(pcm.len()) else {
            return Some(pcm);
        };
        let mut spans: *mut f32 = null_mut();
        let count = unsafe {
            vad_segments(
                vad_path.as_ptr(),
                pcm.as_ptr(),
                n_samples,
                16_000,
                0.20,
                100,
                400,
                self.threads.min(2),
                false,
                &mut spans,
            )
        };
        if count < 0 {
            // Surface the failure rather than hiding it, while still transcribing the clip.
            self.vad_warning = Some(format!(
                "Silero VAD failed (code {count}); transcribing audio without silence filtering."
            ));
            return Some(pcm);
        }
        if count == 0 {
            if !spans.is_null() {
                unsafe { vad_free(spans) };
            }
            // Never discard a clip that clearly carries speech-level energy if noisy acoustics
            // caused VAD to miss it; pure silence and faint hiss stay dropped.
            return stats.has_clear_speech_energy().then_some(pcm);
        }
        if !spans.is_null() {
            let raw = unsafe { std::slice::from_raw_parts(spans, (count as usize) * 2) };
            // CrispASR `crispasr_vad_segments` returns `[start_cs, end_cs]` pairs in centiseconds.
            let bounds = vad_crop_bounds(raw, pcm.len(), 16_000, 300);
            unsafe { vad_free(spans) };
            match bounds {
                Some((start, end)) => Some(&pcm[start..end]),
                None => Some(pcm),
            }
        } else {
            Some(pcm)
        }
    }
}

/// Converts CrispASR centisecond `[start_cs, end_cs]` pairs into padded sample bounds.
pub(super) fn vad_crop_bounds(
    spans_cs: &[f32],
    total_samples: usize,
    sample_rate: usize,
    pad_ms: usize,
) -> Option<(usize, usize)> {
    if spans_cs.len() < 2
        || !spans_cs.len().is_multiple_of(2)
        || total_samples == 0
        || sample_rate == 0
    {
        return None;
    }
    let mut min_cs = f64::INFINITY;
    let mut max_cs = f64::NEG_INFINITY;
    for pair in spans_cs.as_chunks::<2>().0 {
        let s = f64::from(pair[0]);
        let e = f64::from(pair[1]);
        if !s.is_finite() || !e.is_finite() {
            continue;
        }
        let s = s.max(0.0);
        let e = e.max(s);
        if s < min_cs {
            min_cs = s;
        }
        if e > max_cs {
            max_cs = e;
        }
    }
    if !min_cs.is_finite() || !max_cs.is_finite() {
        return None;
    }
    let pad_samples = (sample_rate * pad_ms) / 1_000;
    let start_raw = ((min_cs / 100.0) * sample_rate as f64).floor().max(0.0) as usize;
    let end_raw = ((max_cs / 100.0) * sample_rate as f64).ceil().max(0.0) as usize;
    let start = start_raw.saturating_sub(pad_samples).min(total_samples);
    let end = end_raw.saturating_add(pad_samples).min(total_samples);
    (end > start).then_some((start, end))
}

pub(super) struct CrispChatEngine {
    session: *mut CrispChatSession,
    generate_params_default: ChatGenerateParamsDefaultFn,
    reset: ChatResetFn,
    generate: ChatGenerateFn,
    string_free: ChatStringFreeFn,
    close: ChatCloseFn,
    active_backend: Accelerator,
    fallback_warning: Option<String>,
    _lib: Arc<CrispLibrary>,
}

unsafe impl Send for CrispChatEngine {}

impl Drop for CrispChatEngine {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe { (self.close)(self.session) };
            self.session = null_mut();
        }
    }
}

impl CrispChatEngine {
    pub(super) fn load(
        lib: Arc<CrispLibrary>,
        model_path: &Path,
        expected_accel: Accelerator,
        threads: i32,
    ) -> Result<Self> {
        let open_params_default =
            symbol::<ChatOpenParamsDefaultFn>(&lib.lib, b"crispasr_chat_open_params_default\0")?;
        let generate_params_default = symbol::<ChatGenerateParamsDefaultFn>(
            &lib.lib,
            b"crispasr_chat_generate_params_default\0",
        )?;
        let open = symbol::<ChatOpenFn>(&lib.lib, b"crispasr_chat_open\0")?;
        let close = symbol::<ChatCloseFn>(&lib.lib, b"crispasr_chat_close\0")?;
        let reset = symbol::<ChatResetFn>(&lib.lib, b"crispasr_chat_reset\0")?;
        let generate = symbol::<ChatGenerateFn>(&lib.lib, b"crispasr_chat_generate\0")?;
        let string_free = symbol::<ChatStringFreeFn>(&lib.lib, b"crispasr_chat_string_free\0")?;

        let mut active_backend = expected_accel;
        let mut fallback_warning = None;
        if expected_accel == Accelerator::Cuda {
            if let Some(free) = lib.dir().and_then(cuda_free_vram_bytes) {
                if free < CLEANUP_MIN_GPU_VRAM_BYTES {
                    active_backend = Accelerator::Cpu;
                    fallback_warning = Some(format!(
                        "Low free GPU memory ({:.1} GB available) for local polishing; running on CPU to avoid system-memory slowdown.",
                        free as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }
            }
        }

        let model_c = path_cstr(model_path)?;
        let mut params: ChatOpenParams = unsafe { std::mem::zeroed() };
        unsafe { open_params_default(&mut params) };
        params.n_threads = threads.max(1);
        params.n_threads_batch = threads.max(1);
        // Keep KV cache compact (~216 MiB vs ~576 MiB at 4096) so ASR and local polishing fit
        // comfortably in typical desktop VRAM without spilling into shared system RAM.
        params.n_ctx = 1536;
        params.n_batch = 256;
        params.n_ubatch = 256;
        params.n_gpu_layers = if active_backend.is_gpu() { -1 } else { 0 };
        params.use_mmap = true;
        params.use_mlock = false;

        let mut err = ChatError {
            code: 0,
            message: [0; 256],
        };
        let mut session = unsafe { open(model_c.as_ptr(), &params, &mut err) };
        if session.is_null() && active_backend.is_gpu() {
            let gpu_detail = chat_error_message(&err);
            err = ChatError {
                code: 0,
                message: [0; 256],
            };
            params.n_gpu_layers = 0;
            session = unsafe { open(model_c.as_ptr(), &params, &mut err) };
            active_backend = Accelerator::Cpu;
            fallback_warning = Some(format!(
                "GPU acceleration ({}) failed for local polishing model ({gpu_detail}); running on CPU.",
                expected_accel.label()
            ));
        }
        if session.is_null() {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!(
                    "Failed to load local voice polishing model: {}",
                    chat_error_message(&err)
                ),
            ));
        }

        if fallback_warning.is_none() {
            if let Some(probed) = lib.dir().and_then(probe_ggml_accelerator) {
                if active_backend.is_gpu() && !probed.is_gpu() {
                    active_backend = Accelerator::Cpu;
                    fallback_warning = Some(format!(
                        "GPU acceleration ({}) was not available for local voice polishing; running on CPU.",
                        expected_accel.label()
                    ));
                } else if active_backend.is_gpu() {
                    active_backend = probed;
                }
            }
        }

        Ok(Self {
            session,
            generate_params_default,
            reset,
            generate,
            string_free,
            close,
            active_backend,
            fallback_warning,
            _lib: lib,
        })
    }

    pub(super) fn active_backend(&self) -> Accelerator {
        self.active_backend
    }

    pub(super) fn fallback_warning(&self) -> Option<&str> {
        self.fallback_warning.as_deref()
    }

    pub(super) fn polish(
        &mut self,
        system_prompt: &str,
        user_text: &str,
        max_tokens: i32,
    ) -> Result<String> {
        let mut err = ChatError {
            code: 0,
            message: [0; 256],
        };
        unsafe { (self.reset)(self.session, &mut err) };

        let sys_role = CString::new("system").expect("role");
        let user_role = CString::new("user").expect("role");
        let sys_c = CString::new(system_prompt).map_err(|error| {
            AgentError::new(ErrorCode::BadRequest, format!("Invalid prompt: {error}"))
        })?;
        let user_c = CString::new(user_text).map_err(|error| {
            AgentError::new(
                ErrorCode::BadRequest,
                format!("Invalid transcript: {error}"),
            )
        })?;

        let messages = [
            ChatMessage {
                role: sys_role.as_ptr(),
                content: sys_c.as_ptr(),
            },
            ChatMessage {
                role: user_role.as_ptr(),
                content: user_c.as_ptr(),
            },
        ];

        let mut gen: ChatGenerateParams = unsafe { std::mem::zeroed() };
        unsafe { (self.generate_params_default)(&mut gen) };
        gen.max_tokens = max_tokens.clamp(64, 2048);
        gen.temperature = 0.0;
        gen.top_k = 1;
        gen.top_p = 1.0;
        gen.min_p = 0.0;
        gen.repeat_penalty = 1.05;
        gen.stop = null();
        gen.n_stop = 0;

        err = ChatError {
            code: 0,
            message: [0; 256],
        };
        let out_ptr = unsafe {
            (self.generate)(
                self.session,
                messages.as_ptr(),
                messages.len(),
                &gen,
                &mut err,
            )
        };
        if out_ptr.is_null() {
            return Err(AgentError::new(
                ErrorCode::AgentUnavailable,
                format!("Local voice polishing failed: {}", chat_error_message(&err)),
            ));
        }
        let reply = unsafe { CStr::from_ptr(out_ptr) }
            .to_string_lossy()
            .into_owned();
        unsafe { (self.string_free)(out_ptr) };
        Ok(reply)
    }
}

fn chat_error_message(err: &ChatError) -> String {
    let raw = unsafe { CStr::from_ptr(err.message.as_ptr()) }.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        format!("error code {}", err.code)
    } else {
        trimmed.to_owned()
    }
}

fn path_cstr(path: &Path) -> Result<CString> {
    let raw = path.to_str().ok_or_else(|| {
        AgentError::new(
            ErrorCode::Internal,
            format!("Non-UTF-8 path in voice model: {}", path.display()),
        )
    })?;
    CString::new(raw).map_err(|error| {
        AgentError::new(
            ErrorCode::BadRequest,
            format!("Voice path contains NUL byte: {error}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vad_crop_bounds_converts_centiseconds_and_preserves_leading_padding() {
        let total = 16_000 * 10; // 10 seconds
                                 // Speech starts at 0ms, 32ms (3.2 cs), 64ms (6.4 cs), 128ms (12.8 cs) — with 300ms pad all keep index 0!
        for start_cs in [0.0f32, 3.2, 6.4, 12.8, 29.0] {
            let (start, end) = vad_crop_bounds(&[start_cs, 500.0], total, 16_000, 300).unwrap();
            assert_eq!(start, 0, "start_cs={start_cs} must not clip leading speech");
            assert_eq!(end, 84_800); // 5.0s + 0.3s = 5.3s
        }
        // Speech after 1.5s (150 cs) leading silence crops to 1.2s (19_200 samples), never 24_000s!
        let (start, end) = vad_crop_bounds(&[150.0, 420.0], total, 16_000, 300).unwrap();
        assert_eq!(start, 19_200);
        assert_eq!(end, 72_000);
        // Trailing silence past clip length clamps cleanly.
        let (start, end) = vad_crop_bounds(&[850.0, 995.0], total, 16_000, 300).unwrap();
        assert_eq!(start, 131_200);
        assert_eq!(end, total);
        // Multi-segment spans cover first speech start through last speech end.
        let (start, end) =
            vad_crop_bounds(&[120.0, 280.0, 410.0, 620.0], total, 16_000, 300).unwrap();
        assert_eq!(start, 14_400); // 0.9s
        assert_eq!(end, 104_000); // 6.5s
                                  // Short utterance inside 2s clip.
        let (start, end) = vad_crop_bounds(&[50.0, 80.0], 32_000, 16_000, 300).unwrap();
        assert_eq!(start, 3_200); // 0.2s
        assert_eq!(end, 17_600); // 1.1s
                                 // Malformed inputs safely return None.
        assert!(vad_crop_bounds(&[], total, 16_000, 300).is_none());
        assert!(vad_crop_bounds(&[10.0], total, 16_000, 300).is_none());
        assert!(vad_crop_bounds(&[f32::NAN, 10.0], total, 16_000, 300).is_none());
    }
}
