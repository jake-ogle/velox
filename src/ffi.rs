//! Zero-dependency dynamic C-ABI bindings to `metal-lm` (`libmetal_lm.dylib`).
//!
//! Loads `libmetal_lm.dylib` at runtime via `dlopen`/`dlsym`, matching
//! `/Users/jacobogle/Development/metal-lm/include/metal_lm/c_api.h` byte-for-byte.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;

const RTLD_LAZY: c_int = 0x1;
#[cfg(target_os = "macos")]
const RTLD_LOCAL: c_int = 0x4;
#[cfg(not(target_os = "macos"))]
const RTLD_LOCAL: c_int = 0x0;

unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *const c_char;
}

#[repr(C)]
pub struct MetalLMDeviceInfo {
    pub device_name: [c_char; 128],
    pub recommended_max_working_set_bytes: u64,
    pub max_threadgroup_memory_bytes: u64,
    pub max_buffer_length: u64,
    pub page_size: u64,
    pub process_footprint_bytes: u64,
    pub has_unified_memory: u32,
    pub supports_bfloat16: u32,
    pub supports_apple9: u32,
}

#[repr(C)]
pub struct MetalLMEngineInfo {
    pub device_name: [c_char; 128],
    pub model_type: [c_char; 64],
    pub architecture: [c_char; 64],
    pub dtype: [c_char; 32],
    pub chat_template: [c_char; 32],
    pub vocab_size: u32,
    pub hidden_size: u32,
    pub intermediate_size: u32,
    pub num_hidden_layers: u32,
    pub num_attention_heads: u32,
    pub num_key_value_heads: u32,
    pub head_dim: u32,
    pub max_position_embeddings: u32,
    pub quant_bits: u32,
    pub quant_group_size: u32,
    pub weight_bytes: u64,
    pub load_ms: f64,
    pub is_causal: u32,
}

#[repr(C)]
pub struct MetalLMGenOptions {
    pub max_tokens: u32,
    pub temperature: f32,
    pub top_k: u32,
    pub top_p: f32,
    pub repeat_penalty: f32,
    pub repeat_last_n: u32,
    pub seed: u64,
    pub skip_special_tokens: i32,
    pub stop_sequences: *const *const c_char,
    pub num_stop_sequences: usize,
    pub min_p: f32,
}

#[repr(C)]
pub struct MetalLMGenStats {
    pub prompt_tokens: u32,
    pub cached_prefix_tokens: u32,
    pub prefill_tokens: u32,
    pub generated_tokens: u32,
    pub prefill_ms: f64,
    pub prefill_gpu_ms: f64,
    pub decode_ms: f64,
    pub decode_gpu_ms: f64,
    pub ttft_ms: f64,
    pub stop_reason: [c_char; 32],
}

#[repr(C)]
pub struct MetalLMTelemetry {
    pub turn_index: u32,
    pub token_index: u32,
    pub kv_used_tokens: u32,
    pub kv_max_ctx: u32,
    pub prompt_tokens: u32,
    pub cached_prefix_tokens: u32,
    pub prefill_tokens: u32,
    pub ttft_ms: f64,
    pub prefill_ms: f64,
    pub prefill_tok_per_s: f64,
    pub last_token_wall_ms: f64,
    pub last_token_gpu_ms: f64,
    pub inst_tok_per_s: f64,
    pub avg_tok_per_s: f64,
    pub peak_tok_per_s: f64,
    pub gpu_min_ms: f64,
    pub gpu_p50_ms: f64,
    pub gpu_p90_ms: f64,
    pub inst_eff_gbps: f64,
    pub weight_bytes: u64,
    pub kv_bytes: u64,
    pub metal_allocated_bytes: u64,
    pub metal_max_working_set_bytes: u64,
    pub process_footprint_bytes: u64,
    pub total_tokens_generated: u64,
    pub total_cached_prefix_tokens: u64,
    pub total_prompt_tokens: u64,
}

type TokenCb = extern "C" fn(*const c_char, usize, u32, *mut c_void) -> c_int;
type TelemetryCb = extern "C" fn(*const MetalLMTelemetry, *mut c_void);

type FnLastError = unsafe extern "C" fn() -> *const c_char;
type FnGetDeviceInfo = unsafe extern "C" fn(*mut MetalLMDeviceInfo) -> c_int;
type FnEngineLoad = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnEngineFree = unsafe extern "C" fn(*mut c_void);
type FnEngineGetInfo = unsafe extern "C" fn(*const c_void, *mut MetalLMEngineInfo) -> c_int;
type FnSessionCreate = unsafe extern "C" fn(*mut c_void, u32) -> *mut c_void;
type FnSessionFree = unsafe extern "C" fn(*mut c_void);
type FnSessionReset = unsafe extern "C" fn(*mut c_void);
type FnSessionCancel = unsafe extern "C" fn(*mut c_void);
type FnSessionCachedTokens = unsafe extern "C" fn(*const c_void) -> u32;
type FnSessionKvBytes = unsafe extern "C" fn(*const c_void) -> u64;
type FnGenOptionsDefault = unsafe extern "C" fn(*mut MetalLMGenOptions);
type FnSessionGenerateEx = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *const MetalLMGenOptions,
    Option<TokenCb>,
    Option<TelemetryCb>,
    *mut c_void,
    *mut MetalLMGenStats,
) -> c_int;
type FnSessionGetTelemetry = unsafe extern "C" fn(*const c_void, *mut MetalLMTelemetry) -> c_int;

pub struct MetalLmLib {
    handle: *mut c_void,
    pub lib_path: PathBuf,
    last_error: FnLastError,
    get_device_info: FnGetDeviceInfo,
    engine_load: FnEngineLoad,
    engine_free: FnEngineFree,
    engine_get_info: FnEngineGetInfo,
    session_create: FnSessionCreate,
    session_free: FnSessionFree,
    session_reset: FnSessionReset,
    session_cancel: FnSessionCancel,
    session_cached_tokens: FnSessionCachedTokens,
    session_kv_bytes: FnSessionKvBytes,
    gen_options_default: FnGenOptionsDefault,
    session_generate_ex: FnSessionGenerateEx,
    session_get_telemetry: FnSessionGetTelemetry,
}

unsafe impl Send for MetalLmLib {}
unsafe impl Sync for MetalLmLib {}

impl Drop for MetalLmLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                dlclose(self.handle);
            }
        }
    }
}

/// Safe Rust view of `MetalLMDeviceInfo`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DeviceInfo {
    pub device_name: String,
    pub working_set_bytes: u64,
    pub process_footprint_bytes: u64,
    pub has_unified_memory: bool,
    pub supports_bfloat16: bool,
    pub supports_apple9: bool,
}

/// Safe Rust view of `MetalLMEngineInfo`.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct EngineInfo {
    pub device_name: String,
    pub model_type: String,
    pub architecture: String,
    pub dtype: String,
    pub chat_template: String,
    pub max_position_embeddings: u32,
    pub quant_bits: u32,
    pub quant_group_size: u32,
    pub weight_bytes: u64,
    pub load_ms: f64,
    pub is_causal: bool,
}

impl EngineInfo {
    pub fn quant_label(&self) -> String {
        if self.quant_bits > 0 && self.quant_group_size > 0 {
            format!("Q{}_G{}", self.quant_bits, self.quant_group_size)
        } else if self.quant_bits > 0 {
            format!("Q{}", self.quant_bits)
        } else if !self.dtype.is_empty() {
            self.dtype.clone()
        } else {
            "unknown".to_string()
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GenStats {
    pub prompt_tokens: u32,
    pub cached_prefix_tokens: u32,
    pub prefill_tokens: u32,
    pub generated_tokens: u32,
    pub prefill_ms: f64,
    pub decode_ms: f64,
    pub ttft_ms: f64,
    pub stop_reason: String,
}

impl GenStats {
    pub fn decode_tok_per_s(&self) -> f64 {
        if self.decode_ms > 0.0 && self.generated_tokens > 0 {
            (self.generated_tokens as f64) * 1000.0 / self.decode_ms
        } else {
            0.0
        }
    }

    pub fn cache_hit_pct(&self) -> f64 {
        if self.prompt_tokens > 0 {
            (self.cached_prefix_tokens as f64) * 100.0 / (self.prompt_tokens as f64)
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct TelemetrySnapshot {
    pub kv_used_tokens: u32,
    pub kv_max_ctx: u32,
    pub total_tokens_generated: u64,
    pub total_cached_prefix_tokens: u64,
    pub total_prompt_tokens: u64,
    pub metal_allocated_bytes: u64,
    pub process_footprint_bytes: u64,
    pub weight_bytes: u64,
    pub kv_bytes: u64,
}

impl TelemetrySnapshot {
    pub fn kv_pct(&self) -> f64 {
        if self.kv_max_ctx > 0 {
            (self.kv_used_tokens as f64) * 100.0 / (self.kv_max_ctx as f64)
        } else {
            0.0
        }
    }

    pub fn cache_hit_pct(&self) -> f64 {
        if self.total_prompt_tokens > 0 {
            (self.total_cached_prefix_tokens as f64) * 100.0 / (self.total_prompt_tokens as f64)
        } else {
            0.0
        }
    }
}

impl MetalLmLib {
    pub fn candidate_paths() -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(p) = std::env::var("METAL_LM_LIB_PATH")
            && !p.trim().is_empty()
        {
            out.push(PathBuf::from(p));
        }
        // Sibling checkout convention: ../metal-lm/build/{release,debug}/libmetal_lm.dylib
        if let Ok(cwd) = std::env::current_dir()
            && let Some(parent) = cwd.parent()
        {
            out.push(parent.join("metal-lm/build/release/libmetal_lm.dylib"));
            out.push(parent.join("metal-lm/build/debug/libmetal_lm.dylib"));
        }
        if let Ok(home) = std::env::var("HOME")
            && !home.trim().is_empty()
        {
            let h = PathBuf::from(&home);
            out.push(h.join("Development/metal-lm/build/release/libmetal_lm.dylib"));
            out.push(h.join("Development/metal-lm/build/debug/libmetal_lm.dylib"));
            // Search uv tool install site-packages if present.
            let uv_lib = h.join(".local/share/uv/tools/metal-lm/lib");
            if let Ok(entries) = std::fs::read_dir(&uv_lib) {
                for e in entries.flatten() {
                    let cand = e.path().join("site-packages/metal_lm/libmetal_lm.dylib");
                    if cand.exists() {
                        out.push(cand);
                    }
                }
            }
        }
        out.push(PathBuf::from("libmetal_lm.dylib"));
        out
    }

    pub fn load_default() -> Result<Arc<Self>, String> {
        let mut tried = Vec::new();
        for path in Self::candidate_paths() {
            if path.is_absolute() && !path.exists() {
                tried.push(format!("{} (not found)", path.display()));
                continue;
            }
            match Self::load_from(&path) {
                Ok(lib) => return Ok(Arc::new(lib)),
                Err(e) => tried.push(format!("{} ({e})", path.display())),
            }
        }
        Err(format!(
            "Could not load libmetal_lm.dylib. Tried:\n  - {}\nSet METAL_LM_LIB_PATH to override.",
            tried.join("\n  - ")
        ))
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let c_path = CString::new(path.to_string_lossy().as_bytes())
            .map_err(|_| "invalid dylib path".to_string())?;
        let handle = unsafe { dlopen(c_path.as_ptr(), RTLD_LAZY | RTLD_LOCAL) };
        if handle.is_null() {
            return Err(last_dlerror());
        }

        macro_rules! sym {
            ($name:literal, $ty:ty) => {{
                let ptr = unsafe { dlsym(handle, $name.as_ptr()) };
                if ptr.is_null() {
                    let err = last_dlerror();
                    unsafe { dlclose(handle) };
                    return Err(format!("missing symbol {}: {err}", $name.to_string_lossy()));
                }
                unsafe { std::mem::transmute::<*mut c_void, $ty>(ptr) }
            }};
        }

        Ok(Self {
            handle,
            lib_path: path.to_path_buf(),
            last_error: sym!(c"metal_lm_last_error", FnLastError),
            get_device_info: sym!(c"metal_lm_get_device_info", FnGetDeviceInfo),
            engine_load: sym!(c"metal_lm_engine_load", FnEngineLoad),
            engine_free: sym!(c"metal_lm_engine_free", FnEngineFree),
            engine_get_info: sym!(c"metal_lm_engine_get_info", FnEngineGetInfo),
            session_create: sym!(c"metal_lm_session_create", FnSessionCreate),
            session_free: sym!(c"metal_lm_session_free", FnSessionFree),
            session_reset: sym!(c"metal_lm_session_reset", FnSessionReset),
            session_cancel: sym!(c"metal_lm_session_cancel", FnSessionCancel),
            session_cached_tokens: sym!(c"metal_lm_session_cached_tokens", FnSessionCachedTokens),
            session_kv_bytes: sym!(c"metal_lm_session_kv_bytes", FnSessionKvBytes),
            gen_options_default: sym!(c"metal_lm_gen_options_default", FnGenOptionsDefault),
            session_generate_ex: sym!(c"metal_lm_session_generate_ex", FnSessionGenerateEx),
            session_get_telemetry: sym!(c"metal_lm_session_get_telemetry", FnSessionGetTelemetry),
        })
    }

    fn last_error_string(&self) -> String {
        let p = unsafe { (self.last_error)() };
        if p.is_null() {
            "unknown metal-lm error".to_string()
        } else {
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
    }

    pub fn device_info(&self) -> Result<DeviceInfo, String> {
        let mut raw = unsafe { std::mem::zeroed::<MetalLMDeviceInfo>() };
        let rc = unsafe { (self.get_device_info)(&mut raw) };
        if rc != 0 {
            return Err(self.last_error_string());
        }
        Ok(DeviceInfo {
            device_name: c_array_to_string(&raw.device_name),
            working_set_bytes: raw.recommended_max_working_set_bytes,
            process_footprint_bytes: raw.process_footprint_bytes,
            has_unified_memory: raw.has_unified_memory != 0,
            supports_bfloat16: raw.supports_bfloat16 != 0,
            supports_apple9: raw.supports_apple9 != 0,
        })
    }
}

pub struct Engine {
    lib: Arc<MetalLmLib>,
    ptr: *mut c_void,
    pub info: EngineInfo,
}

unsafe impl Send for Engine {}
unsafe impl Sync for Engine {}

impl Engine {
    pub fn load(lib: Arc<MetalLmLib>, model_dir: &Path) -> Result<Self, String> {
        let c_dir = CString::new(model_dir.to_string_lossy().as_bytes())
            .map_err(|_| "invalid model path".to_string())?;
        let ptr = unsafe { (lib.engine_load)(c_dir.as_ptr()) };
        if ptr.is_null() {
            return Err(lib.last_error_string());
        }
        let mut raw = unsafe { std::mem::zeroed::<MetalLMEngineInfo>() };
        let rc = unsafe { (lib.engine_get_info)(ptr, &mut raw) };
        if rc != 0 {
            let err = lib.last_error_string();
            unsafe { (lib.engine_free)(ptr) };
            return Err(err);
        }
        let info = EngineInfo {
            device_name: c_array_to_string(&raw.device_name),
            model_type: c_array_to_string(&raw.model_type),
            architecture: c_array_to_string(&raw.architecture),
            dtype: c_array_to_string(&raw.dtype),
            chat_template: c_array_to_string(&raw.chat_template),
            max_position_embeddings: raw.max_position_embeddings,
            quant_bits: raw.quant_bits,
            quant_group_size: raw.quant_group_size,
            weight_bytes: raw.weight_bytes,
            load_ms: raw.load_ms,
            is_causal: raw.is_causal != 0,
        };
        Ok(Self { lib, ptr, info })
    }

    pub fn create_session(self: &Arc<Self>, max_ctx: u32) -> Result<Session, String> {
        if max_ctx == 0 {
            return Err("max_ctx must be greater than 0".to_string());
        }
        let ptr = unsafe { (self.lib.session_create)(self.ptr, max_ctx) };
        if ptr.is_null() {
            return Err(self.lib.last_error_string());
        }
        Ok(Session {
            lib: Arc::clone(&self.lib),
            ptr,
            _engine: Arc::clone(self),
        })
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.engine_free)(self.ptr) };
        }
    }
}

/// Cloneable thread-safe cancellation handle calling `metal_lm_session_cancel`.
#[derive(Clone, Copy)]
pub struct CancelHandle {
    cancel_fn: FnSessionCancel,
    ptr: *mut c_void,
}

unsafe impl Send for CancelHandle {}
unsafe impl Sync for CancelHandle {}

impl CancelHandle {
    pub fn as_raw_parts(self) -> (usize, unsafe extern "C" fn(*mut c_void)) {
        (self.ptr as usize, self.cancel_fn)
    }
}

pub struct Session {
    lib: Arc<MetalLmLib>,
    ptr: *mut c_void,
    // Declared last so `metal_lm_session_free` runs before `metal_lm_engine_free`.
    _engine: Arc<Engine>,
}

unsafe impl Send for Session {}

impl Session {
    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            cancel_fn: self.lib.session_cancel,
            ptr: self.ptr,
        }
    }

    pub fn reset(&self) {
        unsafe { (self.lib.session_reset)(self.ptr) };
    }

    #[allow(dead_code)]
    pub fn cached_tokens(&self) -> u32 {
        unsafe { (self.lib.session_cached_tokens)(self.ptr) }
    }

    #[allow(dead_code)]
    pub fn kv_bytes(&self) -> u64 {
        unsafe { (self.lib.session_kv_bytes)(self.ptr) }
    }

    pub fn telemetry(&self) -> TelemetrySnapshot {
        let mut raw = unsafe { std::mem::zeroed::<MetalLMTelemetry>() };
        let rc = unsafe { (self.lib.session_get_telemetry)(self.ptr, &mut raw) };
        if rc != 0 {
            return TelemetrySnapshot::default();
        }
        TelemetrySnapshot {
            kv_used_tokens: raw.kv_used_tokens,
            kv_max_ctx: raw.kv_max_ctx,
            total_tokens_generated: raw.total_tokens_generated,
            total_cached_prefix_tokens: raw.total_cached_prefix_tokens,
            total_prompt_tokens: raw.total_prompt_tokens,
            metal_allocated_bytes: raw.metal_allocated_bytes,
            process_footprint_bytes: raw.process_footprint_bytes,
            weight_bytes: raw.weight_bytes,
            kv_bytes: raw.kv_bytes,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn generate<F>(
        &self,
        prompt: &str,
        max_tokens: u32,
        temperature: f32,
        top_k: u32,
        top_p: f32,
        repeat_penalty: f32,
        seed: u64,
        stop_sequences: &[String],
        mut on_token: F,
    ) -> Result<GenStats, String>
    where
        F: FnMut(&str) -> bool,
    {
        let c_prompt = CString::new(prompt).map_err(|_| "prompt contains NUL byte".to_string())?;
        let mut c_stops = Vec::with_capacity(stop_sequences.len());
        for s in stop_sequences {
            let cs = CString::new(s.as_str())
                .map_err(|_| "stop sequence contains NUL byte".to_string())?;
            c_stops.push(cs);
        }
        let stop_ptrs: Vec<*const c_char> = c_stops.iter().map(|s| s.as_ptr()).collect();

        let safe_temp = if temperature.is_finite() {
            temperature.max(0.0)
        } else {
            return Err("temperature must be finite".to_string());
        };
        let safe_top_p = if top_p.is_finite() {
            top_p.clamp(0.0, 1.0)
        } else {
            return Err("top_p must be finite".to_string());
        };
        let safe_repeat_penalty = if repeat_penalty.is_finite() && repeat_penalty > 0.0 {
            repeat_penalty
        } else {
            return Err("repeat_penalty must be finite and > 0".to_string());
        };

        let mut opts = unsafe { std::mem::zeroed::<MetalLMGenOptions>() };
        unsafe { (self.lib.gen_options_default)(&mut opts) };
        opts.max_tokens = max_tokens;
        opts.temperature = safe_temp;
        opts.top_k = top_k;
        opts.top_p = safe_top_p;
        opts.repeat_penalty = safe_repeat_penalty;
        opts.seed = seed;
        opts.skip_special_tokens = 1;
        opts.stop_sequences = if stop_ptrs.is_empty() {
            ptr::null()
        } else {
            stop_ptrs.as_ptr()
        };
        opts.num_stop_sequences = stop_ptrs.len();

        struct CbCtx<'a, F> {
            on_token: &'a mut F,
            panicked: bool,
        }

        extern "C" fn trampoline<F: FnMut(&str) -> bool>(
            text: *const c_char,
            text_len: usize,
            _token_id: u32,
            user_data: *mut c_void,
        ) -> c_int {
            if user_data.is_null() {
                return 0;
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let ctx = unsafe { &mut *(user_data as *mut CbCtx<'_, F>) };
                if text.is_null() || text_len == 0 {
                    return 1;
                }
                let bytes = unsafe { std::slice::from_raw_parts(text as *const u8, text_len) };
                let s = String::from_utf8_lossy(bytes);
                if (ctx.on_token)(&s) { 1 } else { 0 }
            }));
            match result {
                Ok(rc) => rc,
                Err(_) => {
                    let ctx = unsafe { &mut *(user_data as *mut CbCtx<'_, F>) };
                    ctx.panicked = true;
                    0
                }
            }
        }

        let mut ctx = CbCtx {
            on_token: &mut on_token,
            panicked: false,
        };
        let mut raw_stats = unsafe { std::mem::zeroed::<MetalLMGenStats>() };

        let rc = unsafe {
            (self.lib.session_generate_ex)(
                self.ptr,
                c_prompt.as_ptr(),
                &opts,
                Some(trampoline::<F>),
                None,
                &mut ctx as *mut _ as *mut c_void,
                &mut raw_stats,
            )
        };
        if ctx.panicked {
            return Err("token callback panicked during generation".to_string());
        }
        if rc != 0 {
            return Err(self.lib.last_error_string());
        }

        Ok(GenStats {
            prompt_tokens: raw_stats.prompt_tokens,
            cached_prefix_tokens: raw_stats.cached_prefix_tokens,
            prefill_tokens: raw_stats.prefill_tokens,
            generated_tokens: raw_stats.generated_tokens,
            prefill_ms: raw_stats.prefill_ms,
            decode_ms: raw_stats.decode_ms,
            ttft_ms: raw_stats.ttft_ms,
            stop_reason: c_array_to_string(&raw_stats.stop_reason),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { (self.lib.session_free)(self.ptr) };
        }
    }
}

/// Returns the default `metal-lm` model store directory (`~/.metal-lm/models`).
pub fn models_dir() -> PathBuf {
    if let Ok(p) = std::env::var("METAL_LM_MODELS_DIR")
        && !p.trim().is_empty()
    {
        return PathBuf::from(p);
    }
    if let Ok(h) = std::env::var("METAL_LM_HOME")
        && !h.trim().is_empty()
    {
        return PathBuf::from(h).join("models");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".metal-lm/models");
    }
    PathBuf::from(".metal-lm/models")
}

/// Lists valid model directories inside the `metal-lm` model store.
pub fn list_local_models() -> Vec<(String, PathBuf, u64)> {
    let dir = models_dir();
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && path.join("config.json").exists() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let bytes = dir_size_shallow(&path);
            out.push((name, path, bytes));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Resolves a model name or explicit path to a model directory.
pub fn resolve_model_path(spec: Option<&str>) -> Result<(String, PathBuf), String> {
    if let Some(raw) = spec {
        let p = PathBuf::from(raw);
        if p.is_dir() && p.join("config.json").exists() {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw.to_string());
            return Ok((name, p));
        }
        let in_store = models_dir().join(raw);
        if in_store.is_dir() && in_store.join("config.json").exists() {
            return Ok((raw.to_string(), in_store));
        }
        return Err(format!(
            "Model '{raw}' not found as a path or inside {}",
            models_dir().display()
        ));
    }

    let local = list_local_models();
    if let Some((name, path, _)) = local.into_iter().next() {
        return Ok((name, path));
    }
    Err(format!(
        "No local models found in {}. Pull one with `metal-lm pull` or pass --model <path>.",
        models_dir().display()
    ))
}

fn dir_size_shallow(path: &Path) -> u64 {
    std::fs::read_dir(path)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

fn c_array_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn last_dlerror() -> String {
    let p = unsafe { dlerror() };
    if p.is_null() {
        "dlerror returned null".to_string()
    } else {
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::{align_of, size_of};

    #[test]
    fn ffi_struct_abi_matches_c_api_header() {
        assert_eq!(size_of::<MetalLMDeviceInfo>(), 184);
        assert_eq!(align_of::<MetalLMDeviceInfo>(), 8);
        assert_eq!(size_of::<MetalLMEngineInfo>(), 384);
        assert_eq!(align_of::<MetalLMEngineInfo>(), 8);
        assert_eq!(size_of::<MetalLMGenOptions>(), 64);
        assert_eq!(align_of::<MetalLMGenOptions>(), 8);
        assert_eq!(size_of::<MetalLMGenStats>(), 88);
        assert_eq!(align_of::<MetalLMGenStats>(), 8);
        assert_eq!(size_of::<MetalLMTelemetry>(), 192);
        assert_eq!(align_of::<MetalLMTelemetry>(), 8);
    }

    #[test]
    fn c_array_to_string_handles_full_empty_and_invalid_utf8() {
        assert_eq!(c_array_to_string(&[0 as c_char; 4]), "");
        let full = [b'a' as c_char, b'b' as c_char, b'c' as c_char];
        assert_eq!(c_array_to_string(&full), "abc");
        let with_nul = [b'o' as c_char, b'k' as c_char, 0, b'x' as c_char];
        assert_eq!(c_array_to_string(&with_nul), "ok");
        let bad_utf8 = [0xFFu8 as c_char, b'!' as c_char, 0];
        assert_eq!(c_array_to_string(&bad_utf8), "\u{FFFD}!");
    }

    #[test]
    fn load_from_rejects_interior_nul_and_missing_lib() {
        assert!(MetalLmLib::load_from(Path::new("bad\0path.dylib")).is_err());
        assert!(MetalLmLib::load_from(Path::new("/nonexistent/libmetal_lm.dylib")).is_err());
    }

    #[test]
    fn quant_label_and_stats_handle_zero_edge_cases() {
        let mut info = EngineInfo {
            device_name: String::new(),
            model_type: String::new(),
            architecture: String::new(),
            dtype: String::new(),
            chat_template: String::new(),
            max_position_embeddings: 0,
            quant_bits: 4,
            quant_group_size: 64,
            weight_bytes: 0,
            load_ms: 0.0,
            is_causal: true,
        };
        assert_eq!(info.quant_label(), "Q4_G64");
        info.quant_group_size = 0;
        assert_eq!(info.quant_label(), "Q4");
        info.quant_bits = 0;
        assert_eq!(info.quant_label(), "unknown");
        info.dtype = "bf16".to_string();
        assert_eq!(info.quant_label(), "bf16");

        let stats = GenStats {
            prompt_tokens: 0,
            cached_prefix_tokens: 0,
            prefill_tokens: 0,
            generated_tokens: 0,
            prefill_ms: 0.0,
            decode_ms: 0.0,
            ttft_ms: 0.0,
            stop_reason: String::new(),
        };
        assert_eq!(stats.decode_tok_per_s(), 0.0);
        assert_eq!(stats.cache_hit_pct(), 0.0);

        let snap = TelemetrySnapshot::default();
        assert_eq!(snap.kv_pct(), 0.0);
        assert_eq!(snap.cache_hit_pct(), 0.0);
    }
}
