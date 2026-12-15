use std::{
    ffi::{c_char, c_int, CStr, CString},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::Arc,
};

use libloading::Library;
use verre_agent_api::{AgentError, Result};
use verre_proto::rpc::ErrorCode;

use super::hardware::{load_library, symbol, Accelerator};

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
type SessionSetCodecPathFn = unsafe extern "C" fn(*mut CrispSession, *const c_char) -> c_int;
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
}

pub(super) fn find_library(runtime_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let target = "crispasr.dll";
    #[cfg(target_os = "macos")]
    let target = "libcrispasr.dylib";
    #[cfg(all(unix, not(target_os = "macos")))]
    let target = "libcrispasr.so";

    super::find_named(&super::files_in(runtime_dir), target)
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
        backend_name: &'static str,
        model_label: &'static str,
        model_path: &Path,
        tokenizer_path: Option<&Path>,
        vad_model_path: Option<&Path>,
        expected_accel: Accelerator,
        threads: i32,
    ) -> Result<Self> {
        let open_with_params =
            symbol::<SessionOpenWithParamsFn>(&lib.lib, b"crispasr_session_open_with_params\0")?;
        let set_codec_path = if tokenizer_path.is_some() {
            Some(symbol::<SessionSetCodecPathFn>(
                &lib.lib,
                b"crispasr_session_set_codec_path\0",
            )?)
        } else {
            None
        };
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

        if let Some(set_pref) = set_gpu_backend {
            let pref = match expected_accel {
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
        let backend_c = CString::new(backend_name).expect("valid backend name");

        let mut params = OpenParamsV1 {
            abi_version: 2,
            n_threads: threads.max(1),
            use_gpu: i32::from(expected_accel.is_gpu()),
            verbosity: 0,
            flash_attn: 1,
            n_gpu_layers: if expected_accel.is_gpu() { -1 } else { 0 },
            reserved: [0; 6],
        };

        let mut active_backend = expected_accel;
        let mut fallback_warning = None;
        let mut session =
            unsafe { open_with_params(model_c.as_ptr(), backend_c.as_ptr(), &params) };
        if session.is_null() && expected_accel.is_gpu() {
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

        if let (Some(tok_path), Some(set_codec)) = (tokenizer_path, set_codec_path) {
            let tok_c = path_cstr(tok_path)?;
            if unsafe { set_codec(session, tok_c.as_ptr()) } != 0 {
                unsafe { session_close(session) };
                return Err(AgentError::new(
                    ErrorCode::AgentUnavailable,
                    format!("Failed to load {model_label} audio tokenizer"),
                ));
            }
        }
        if let Some(set_max) = set_max_new_tokens {
            unsafe { set_max(session, 512) };
        }

        let vad_model_path = vad_model_path.and_then(|p| path_cstr(p).ok());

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
            _lib: lib,
        })
    }

    pub(super) fn active_backend(&self) -> Accelerator {
        self.active_backend
    }

    pub(super) fn fallback_warning(&self) -> Option<&str> {
        self.fallback_warning.as_deref()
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
        let speech = match self.filter_with_vad(pcm) {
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

    fn filter_with_vad<'a>(&self, pcm: &'a [f32]) -> Option<&'a [f32]> {
        let (Some(vad_path), Some(vad_segments), Some(vad_free)) =
            (&self.vad_model_path, self.vad_segments, self.vad_free)
        else {
            return Some(pcm);
        };
        // Avoid rejecting ultra-short utterances; MiMo handles normal short words cleanly.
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
                0.35,
                120,
                400,
                self.threads.min(2),
                false,
                &mut spans,
            )
        };
        if count < 0 {
            // Negative means error loading VAD — do not drop audio.
            return Some(pcm);
        }
        if count == 0 {
            if !spans.is_null() {
                unsafe { vad_free(spans) };
            }
            return None;
        }
        let result = if !spans.is_null() {
            let raw = unsafe { std::slice::from_raw_parts(spans, (count as usize) * 2) };
            let first_sec = raw[0].max(0.0);
            let last_sec = raw[(count as usize) * 2 - 1].max(first_sec);
            // Generous 300 ms pre/post padding to keep soft leading/trailing syllables intact.
            let pad_samples = 4_800usize;
            let start = ((first_sec * 16_000.0) as usize).saturating_sub(pad_samples);
            let end = (((last_sec * 16_000.0) as usize).saturating_add(pad_samples)).min(pcm.len());
            unsafe { vad_free(spans) };
            if end > start {
                Some(&pcm[start..end])
            } else {
                Some(pcm)
            }
        } else {
            Some(pcm)
        };
        result
    }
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

        let model_c = path_cstr(model_path)?;
        let mut params: ChatOpenParams = unsafe { std::mem::zeroed() };
        unsafe { open_params_default(&mut params) };
        params.n_threads = threads.max(1);
        params.n_threads_batch = threads.max(1);
        params.n_ctx = 4096;
        params.n_gpu_layers = if expected_accel.is_gpu() { -1 } else { 0 };
        params.use_mmap = true;
        params.use_mlock = false;

        let mut err = ChatError {
            code: 0,
            message: [0; 256],
        };
        let mut active_backend = expected_accel;
        let mut fallback_warning = None;
        let mut session = unsafe { open(model_c.as_ptr(), &params, &mut err) };
        if session.is_null() && expected_accel.is_gpu() {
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
