//! In-process .NET hosting via netcorehost.
//!
//! Loads the CLR directly into the Rust process, compiles and loads the
//! bridge DLL, and exposes JSON-in/JSON-out communication with CodeAnalysis.
//!
//! When the `semantic` Cargo feature is disabled, host construction returns
//! [`SemanticError::NotInitialized`].

#[cfg(feature = "semantic")]
use std::ffi::c_int;
use std::path::{Path, PathBuf};

#[cfg(feature = "semantic")]
use netcorehost::hostfxr::{HostfxrContext, InitializedForRuntimeConfig};
#[cfg(feature = "semantic")]
use netcorehost::pdcstr;
use tracing::debug;
#[cfg(feature = "semantic")]
use tracing::info;

use super::SemanticError;

#[cfg(feature = "semantic")]
type InitFn = unsafe extern "system" fn(*const u8, c_int, *mut *mut u8, *mut c_int) -> i64;
#[cfg(feature = "semantic")]
type ReleaseFn = unsafe extern "system" fn(i64);
#[cfg(feature = "semantic")]
type HandleRequestFn = unsafe extern "system" fn(i64, *const u8, c_int, *mut c_int) -> *mut u8;
#[cfg(feature = "semantic")]
type FreeBufferFn = unsafe extern "system" fn(*mut u8);

/// Defensive upper bound on a single bridge response, in bytes. A buggy or
/// misbehaving bridge could report a `response_len` larger than the buffer it
/// actually allocated; this cap prevents `from_raw_parts` from constructing an
/// out-of-bounds slice. No legitimate CodeAnalysis response approaches this
/// size. This is a resource/safety limit, not an AL language value.
#[cfg(feature = "semantic")]
const MAX_RESPONSE_BYTES: usize = 256 * 1024 * 1024;

/// Mirrors the managed-side request cap. Document text is limited to 16 MiB;
/// the extra headroom covers JSON escaping, paths, and analyzer names without
/// allowing an arbitrary multi-gigabyte allocation at the FFI boundary.
#[cfg(feature = "semantic")]
const MAX_REQUEST_BYTES: usize = 32 * 1024 * 1024;

/// The .NET runtime of this process. hostfxr refuses a second initialization
/// in one process, so the context is made once, kept in a static and not
/// closed. Every [`DotNetHost`] takes its entry points from it.
#[cfg(feature = "semantic")]
static RUNTIME: std::sync::Mutex<Option<HostfxrContext<InitializedForRuntimeConfig>>> =
    std::sync::Mutex::new(None);

/// The entry points of one bridge assembly. The assembly is not unloaded, so
/// they are valid until the process ends.
#[cfg(feature = "semantic")]
#[derive(Clone, Copy)]
struct BridgeFunctions {
    init: InitFn,
    release: ReleaseFn,
    handle_request: HandleRequestFn,
    free_buffer: FreeBufferFn,
}

#[cfg(feature = "semantic")]
impl BridgeFunctions {
    /// The entry points of `bridge_dll`. The first call starts the runtime
    /// with `runtime_config`, and later calls use the running one.
    fn load(bridge_dll: &Path, runtime_config: &Path) -> Result<Self, SemanticError> {
        // A panic while the lock was held leaves the slot empty or complete.
        let mut slot = RUNTIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let context = match &mut *slot {
            Some(context) => context,
            empty => {
                info!(bridge = %bridge_dll.display(), config = %runtime_config.display(), "Loading .NET runtime");
                empty.insert(start_runtime(runtime_config)?)
            }
        };

        // Every step below runs in the started runtime. A failure stays until
        // a new process, because the runtime keeps the assembly it loaded.
        let needs_new_process = |step: &str, e: &dyn std::fmt::Display| {
            SemanticError::NeedsNewProcess(format!("{step} {}: {e}", bridge_dll.display()))
        };
        let loader = context
            .get_delegate_loader_for_assembly(path_to_pdcstring(bridge_dll)?)
            .map_err(|e| needs_new_process("the .NET runtime could not load", &e))?;
        let type_name = pdcstr!("AlBridge.Bridge, AlBridge");
        macro_rules! entry_point {
            ($signature:ty, $name:literal) => {
                *loader
                    .get_function_with_unmanaged_callers_only::<$signature>(
                        type_name,
                        pdcstr!($name),
                    )
                    .map_err(|e| {
                        needs_new_process(concat!("the entry point ", $name, " is missing in"), &e)
                    })?
            };
        }
        Ok(Self {
            init: entry_point!(InitFn, "Init"),
            release: entry_point!(ReleaseFn, "Release"),
            handle_request: entry_point!(HandleRequestFn, "HandleRequest"),
            free_buffer: entry_point!(FreeBufferFn, "FreeBuffer"),
        })
    }
}

#[cfg(feature = "semantic")]
fn start_runtime(
    runtime_config: &Path,
) -> Result<HostfxrContext<InitializedForRuntimeConfig>, SemanticError> {
    let hostfxr = hostfxr_path().map_err(SemanticError::HostInit)?;
    netcorehost::hostfxr::Hostfxr::load_from_path(&hostfxr)
        .map_err(|e| SemanticError::HostInit(format!("Failed to load hostfxr: {e}")))?
        .initialize_for_runtime_config(path_to_pdcstring(runtime_config)?)
        .map_err(|e| SemanticError::HostInit(format!("Failed to initialize runtime: {e}")))
}

// The `libnethost` that build.rs links from the pinned host package.
#[cfg(feature = "semantic")]
unsafe extern "system" {
    fn get_hostfxr_path(
        buffer: *mut netcorehost::pdcstring::PdUChar,
        buffer_size: *mut usize,
        parameters: *const std::ffi::c_void,
    ) -> c_int;
}

/// The hostfxr library of the installed .NET runtime, found by `libnethost`
/// through DOTNET_ROOT, the global install location and PATH.
#[cfg(feature = "semantic")]
fn hostfxr_path() -> Result<PathBuf, String> {
    let mut size = 0usize;
    // With no buffer the call reports the size the path needs.
    // SAFETY: a null buffer with a size of zero is the documented size query.
    unsafe { get_hostfxr_path(std::ptr::null_mut(), &mut size, std::ptr::null()) };
    if size == 0 {
        return Err(
            "No .NET runtime found. Install the .NET 8 runtime or set DOTNET_ROOT.".to_string(),
        );
    }
    let mut buffer = vec![0; size];
    // SAFETY: the buffer holds `size` characters, as the size query asked.
    let status = unsafe { get_hostfxr_path(buffer.as_mut_ptr(), &mut size, std::ptr::null()) };
    if status != 0 {
        return Err(format!(
            "No .NET runtime found (get_hostfxr_path returned {status:#x}). Install the .NET 8 \
             runtime or set DOTNET_ROOT."
        ));
    }
    let path =
        netcorehost::pdcstring::PdCStr::from_slice_with_nul(&buffer[..size.min(buffer.len())])
            .map_err(|e| format!("get_hostfxr_path returned an invalid path: {e}"))?;
    Ok(PathBuf::from(path.to_os_string()))
}

/// One analysis state in the .NET runtime of this process.
///
/// The runtime is shared. The state (the CodeAnalysis assemblies, project
/// compilations and editor buffers) belongs to this value alone, and dropping
/// the value releases it. So a restart, a second workspace and another
/// toolchain each get a state of their own.
#[cfg(feature = "semantic")]
pub(crate) struct DotNetHost {
    functions: BridgeFunctions,
    handle: i64,
}

/// Disabled-feature implementation of the host.
#[cfg(not(feature = "semantic"))]
pub(crate) struct DotNetHost;

#[cfg(feature = "semantic")]
impl Drop for DotNetHost {
    fn drop(&mut self) {
        // SAFETY: the handle came from `init` of the same assembly and is
        // released once. `Release` takes no lock and does not throw.
        unsafe { (self.functions.release)(self.handle) };
    }
}

#[cfg(feature = "semantic")]
impl DotNetHost {
    pub fn new(
        bridge_dll: &Path,
        runtime_config: &Path,
        code_analysis_path: &Path,
    ) -> Result<Self, SemanticError> {
        let functions = BridgeFunctions::load(bridge_dll, runtime_config)?;

        let ca_path = code_analysis_path.to_str().ok_or_else(|| {
            SemanticError::HostInit(format!(
                "CodeAnalysis path is not valid UTF-8: {}",
                code_analysis_path.display()
            ))
        })?;
        let ca_bytes = ca_path.as_bytes();
        let ca_len = c_int::try_from(ca_bytes.len()).map_err(|_| {
            SemanticError::HostInit(format!(
                "CodeAnalysis path is too long ({} bytes, max {})",
                ca_bytes.len(),
                c_int::MAX
            ))
        })?;
        let mut error_ptr: *mut u8 = std::ptr::null_mut();
        let mut error_len: c_int = 0;
        // SAFETY: ca_bytes is live for the duration of the call and ca_len is
        // its length. error_ptr and error_len are valid out pointers.
        let handle =
            unsafe { (functions.init)(ca_bytes.as_ptr(), ca_len, &mut error_ptr, &mut error_len) };

        if handle == 0 {
            let detail = if !error_ptr.is_null() && (1..=1024 * 1024).contains(&error_len) {
                // SAFETY: Init reports the exact allocation length and the
                // buffer stays valid until FreeBuffer is called below.
                let bytes =
                    unsafe { std::slice::from_raw_parts(error_ptr, error_len as usize).to_vec() };
                String::from_utf8_lossy(&bytes).into_owned()
            } else {
                "bridge did not return initialization details".to_string()
            };
            if !error_ptr.is_null() {
                // SAFETY: error_ptr was allocated by Init of this assembly.
                unsafe { (functions.free_buffer)(error_ptr) };
            }
            return Err(SemanticError::HostInit(format!(
                "Bridge Init failed: {detail} (CodeAnalysis path: {})",
                code_analysis_path.display(),
            )));
        }

        info!(handle, code_analysis = %code_analysis_path.display(), "Bridge initialized");
        Ok(Self { functions, handle })
    }

    /// Call a bridge method with JSON params, returning the JSON result.
    ///
    /// Takes `&mut self` because the CLR response buffer is shared and not
    /// safe for concurrent access. The caller (SemanticBridge) serializes
    /// calls via a `std::sync::Mutex<DotNetHost>`.
    pub fn call(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, SemanticError> {
        let request = if params.is_null() {
            serde_json::json!({ "method": method })
        } else {
            serde_json::json!({ "method": method, "params": params })
        };

        let request_bytes = serde_json::to_vec(&request)
            .map_err(|e| SemanticError::SerializationError(e.to_string()))?;

        if request_bytes.len() > MAX_REQUEST_BYTES {
            return Err(SemanticError::SerializationError(format!(
                "Request payload is too large ({} bytes, max {MAX_REQUEST_BYTES})",
                request_bytes.len()
            )));
        }
        let request_len = c_int::try_from(request_bytes.len()).map_err(|_| {
            SemanticError::SerializationError(format!(
                "Request payload is too large ({} bytes, max {})",
                request_bytes.len(),
                c_int::MAX
            ))
        })?;

        let mut response_len: c_int = 0;
        // SAFETY: request_bytes is live for the duration of the call (owned by
        // the local Vec). request_len matches request_bytes.len(). response_len
        // is a unique mutable reference to a stack value. handle_request is a
        // C ABI function pointer obtained from the CLR via get_function_pointer.
        let response_ptr = unsafe {
            (self.functions.handle_request)(
                self.handle,
                request_bytes.as_ptr(),
                request_len,
                &mut response_len,
            )
        };

        if response_ptr.is_null() {
            return Err(SemanticError::HostInit(
                "HandleRequest returned null".into(),
            ));
        }

        if response_len < 0 {
            // SAFETY: response_ptr is non-null (checked above). free_buffer was
            // obtained from the same CLR load as handle_request and frees the
            // same allocator's buffer.
            unsafe { (self.functions.free_buffer)(response_ptr) };
            return Err(SemanticError::HostInit(format!(
                "HandleRequest returned negative response length: {response_len}"
            )));
        }

        // Defensive upper bound on the reported response length. The buffer was
        // allocated by the bridge, but a buggy bridge could report a length far
        // larger than what it actually allocated; passing that to
        // `from_raw_parts` below would create an out-of-bounds slice and an OOB
        // read in `to_vec`. Cap at a generous limit (no legitimate bridge
        // response approaches it) and free + error out otherwise. Mirrors the
        // request-side `c_int::try_from` bound above.
        if response_len as usize > MAX_RESPONSE_BYTES {
            // SAFETY: response_ptr is non-null (checked above); free_buffer
            // frees the buffer this CLR allocated.
            unsafe { (self.functions.free_buffer)(response_ptr) };
            return Err(SemanticError::HostInit(format!(
                "HandleRequest returned implausible response length: {response_len} bytes (max {MAX_RESPONSE_BYTES})"
            )));
        }

        // Copy the response bytes before freeing. ClrBuf ensures the buffer is
        // freed even if to_vec panics (e.g. on OOM), avoiding a leak.
        struct ClrBuf {
            ptr: *mut u8,
            free: FreeBufferFn,
        }
        impl Drop for ClrBuf {
            fn drop(&mut self) {
                if !self.ptr.is_null() {
                    // SAFETY: self.ptr was returned by handle_request from the
                    // same CLR module that exported self.free; valid until freed.
                    unsafe { (self.free)(self.ptr) };
                    self.ptr = std::ptr::null_mut();
                }
            }
        }
        let _buf = ClrBuf {
            ptr: response_ptr,
            free: self.functions.free_buffer,
        };
        // SAFETY: response_ptr is non-null (checked above), response_len is
        // non-negative (checked), and the buffer is valid for response_len bytes
        // until ClrBuf::drop runs at the end of this scope.
        let response_bytes = unsafe {
            let slice = std::slice::from_raw_parts(response_ptr, response_len as usize);
            slice.to_vec()
        };

        let response: serde_json::Value = serde_json::from_slice(&response_bytes).map_err(|e| {
            SemanticError::SerializationError(format!("Failed to parse bridge response: {e}"))
        })?;

        let response_object = response.as_object().ok_or_else(|| {
            SemanticError::SerializationError("Bridge response root is not an object".to_string())
        })?;
        let result = response_object.get("result");
        let error = response_object.get("error");
        if result.is_some() == error.is_some() {
            return Err(SemanticError::SerializationError(
                "Bridge response must contain exactly one of 'result' or 'error'".to_string(),
            ));
        }

        if let Some(error) = error {
            let code = error
                .get("code")
                .and_then(|v| v.as_i64())
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(-1);
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown bridge error")
                .to_string();
            return Err(SemanticError::RpcError { code, message });
        }

        Ok(result.cloned().unwrap_or(serde_json::Value::Null))
    }
}

#[cfg(not(feature = "semantic"))]
impl DotNetHost {
    pub fn new(
        _bridge_dll: &Path,
        _runtime_config: &Path,
        _code_analysis_path: &Path,
    ) -> Result<Self, SemanticError> {
        Err(SemanticError::NotInitialized)
    }

    pub fn call(
        &mut self,
        _method: &str,
        _params: serde_json::Value,
    ) -> Result<serde_json::Value, SemanticError> {
        Err(SemanticError::NotInitialized)
    }
}

fn check_bridge_pair(dll: PathBuf, config: PathBuf) -> Option<(PathBuf, PathBuf)> {
    if dll.is_file() && config.is_file() {
        Some((dll, config))
    } else {
        None
    }
}

/// The `OUT_DIR` build.rs compiles the bridge into, for a debug build and
/// `None` for a release build.
///
/// The path is fixed at compile time, so in a release binary it would name a
/// directory on the machine that built the release. The Windows release was
/// built under `D:\a\...`. On a Windows machine with a `D:` data volume the
/// default permissions let any signed in user create that folder, and an
/// al-lsp with no bridge of its own would load the `AlBridge.dll` another user
/// put there.
const fn build_output_dir(debug_build: bool) -> Option<&'static str> {
    if debug_build {
        option_env!("OUT_DIR")
    } else {
        None
    }
}

/// [`build_output_dir`] for this build. A constant, so a release binary does
/// not contain the path at all.
const BUILD_OUTPUT_DIR: Option<&str> = build_output_dir(cfg!(debug_assertions));

/// Locate the bridge DLL and runtime config.
///
/// Search order:
/// 1. `AL_BRIDGE_DIR` environment variable (explicit operator override)
/// 2. Next to the current executable (deployed)
/// 3. `OUT_DIR` from build.rs, in a debug build only (a build from a checkout)
///
/// With no bridge in any of these places the error says semantic analysis is
/// off.
pub fn find_bridge_dll() -> Result<(PathBuf, PathBuf), SemanticError> {
    let exe = std::env::current_exe().ok();
    find_bridge_in(
        std::env::var_os("AL_BRIDGE_DIR"),
        exe.as_deref().and_then(Path::parent),
        BUILD_OUTPUT_DIR,
    )
}

fn find_bridge_in(
    explicit_dir: Option<std::ffi::OsString>,
    exe_dir: Option<&Path>,
    build_output_dir: Option<&str>,
) -> Result<(PathBuf, PathBuf), SemanticError> {
    if let Some(dir) = explicit_dir {
        let bridge_dir = PathBuf::from(&dir);
        let dll = bridge_dir.join("AlBridge.dll");
        let config = bridge_dir.join("AlBridge.runtimeconfig.json");
        if let Some(pair) = check_bridge_pair(dll, config) {
            debug!(path = %pair.0.display(), "Found bridge DLL from AL_BRIDGE_DIR");
            return Ok(pair);
        }
        return Err(SemanticError::HostInit(format!(
            "AL_BRIDGE_DIR '{}' does not contain AlBridge.dll and AlBridge.runtimeconfig.json",
            bridge_dir.display()
        )));
    }

    if let Some(exe_dir) = exe_dir {
        let dll = exe_dir.join("bridge").join("AlBridge.dll");
        let config = exe_dir.join("bridge").join("AlBridge.runtimeconfig.json");
        if let Some(pair) = check_bridge_pair(dll, config) {
            debug!(path = %pair.0.display(), "Found bridge DLL next to executable");
            return Ok(pair);
        }
        // Also check flat layout
        let dll = exe_dir.join("AlBridge.dll");
        let config = exe_dir.join("AlBridge.runtimeconfig.json");
        if let Some(pair) = check_bridge_pair(dll, config) {
            debug!(path = %pair.0.display(), "Found bridge DLL next to executable (flat)");
            return Ok(pair);
        }
    }

    if let Some(out_dir) = build_output_dir {
        let bridge_dir = PathBuf::from(out_dir).join("bridge");
        let dll = bridge_dir.join("AlBridge.dll");
        let config = bridge_dir.join("AlBridge.runtimeconfig.json");
        if let Some(pair) = check_bridge_pair(dll, config) {
            debug!(path = %pair.0.display(), "Found bridge DLL from OUT_DIR");
            return Ok(pair);
        }
    }

    let beside = match exe_dir {
        Some(dir) => format!("in {}", dir.join("bridge").display()),
        None => "beside the executable".to_string(),
    };
    Err(SemanticError::HostInit(format!(
        "Could not find AlBridge.dll and AlBridge.runtimeconfig.json {beside} or in \
         AL_BRIDGE_DIR, so semantic analysis is off. Install the bridge/ folder from the \
         release archive beside the executable, or set AL_BRIDGE_DIR to a folder that \
         holds both files."
    )))
}

#[cfg(feature = "semantic")]
fn path_to_pdcstring(path: &Path) -> Result<netcorehost::pdcstring::PdCString, SemanticError> {
    netcorehost::pdcstring::PdCString::from_os_str(path.as_os_str())
        .map_err(|e| SemanticError::HostInit(format!("Invalid path for .NET: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn test_find_bridge_returns_error_when_not_found() {
        let prev = std::env::var_os("AL_BRIDGE_DIR");
        std::env::remove_var("AL_BRIDGE_DIR");
        let result = find_bridge_dll();
        if let Some(value) = prev {
            std::env::set_var("AL_BRIDGE_DIR", value);
        }
        match result {
            Ok((dll, config)) => {
                assert!(dll.is_file());
                assert!(config.is_file());
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("AlBridge")
                        || msg.contains("bridge")
                        || msg.contains("dotnet")
                        || msg.contains("Not initialized"),
                    "unexpected bridge error: {msg}"
                );
            }
        }
    }

    #[test]
    #[cfg(not(feature = "semantic"))]
    fn test_stub_new_returns_not_initialized_without_semantic_feature() {
        use std::path::Path;
        let dummy = Path::new("/nonexistent");
        let result = DotNetHost::new(dummy, dummy, dummy);
        assert!(
            result.is_err(),
            "stub DotNetHost::new must always return Err"
        );
    }

    #[cfg(feature = "semantic")]
    #[test]
    #[serial]
    fn test_init_failure_surfaces_managed_exception_detail() {
        let (bridge_dll, runtime_config) = find_bridge_dll().expect("test bridge should be built");
        let dir = tempfile::tempdir().unwrap();
        let invalid = dir.path().join("Microsoft.Dynamics.Nav.CodeAnalysis.dll");
        std::fs::write(&invalid, b"not a managed assembly").unwrap();

        let error = match DotNetHost::new(&bridge_dll, &runtime_config, &invalid) {
            Ok(_) => panic!("invalid CodeAnalysis assembly must not initialize"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Bridge Init failed"), "{error}");
        assert!(
            error.contains("BadImageFormat")
                || error.contains("image")
                || error.contains("assembly"),
            "managed exception detail should be preserved: {error}"
        );

        // The failed start leaves the runtime usable: the next one reaches
        // Init again and fails on its own file.
        let missing = dir.path().join("missing.dll");
        let error = match DotNetHost::new(&bridge_dll, &runtime_config, &missing) {
            Ok(_) => panic!("a missing CodeAnalysis assembly must not initialize"),
            Err(error) => error.to_string(),
        };
        assert!(
            error.contains("FileNotFound") && error.contains("missing.dll"),
            "{error}"
        );
    }

    /// The runtime keeps running, so a bridge assembly it can not load is
    /// reported as a case for a new process, and does not stop another one.
    #[cfg(feature = "semantic")]
    #[test]
    #[serial]
    fn a_bridge_assembly_that_does_not_load_asks_for_a_new_process() {
        let (bridge_dll, runtime_config) = find_bridge_dll().expect("test bridge should be built");
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("AlBridge.dll");
        std::fs::write(&broken, b"not a managed assembly").unwrap();

        let error = match DotNetHost::new(&broken, &runtime_config, &broken) {
            Ok(_) => panic!("a broken bridge assembly must not load"),
            Err(error) => error,
        };
        assert!(
            matches!(error, SemanticError::NeedsNewProcess(_)),
            "{error}"
        );
        assert!(
            error.to_string().contains("Restart the language server"),
            "{error}"
        );

        let error = match DotNetHost::new(&bridge_dll, &runtime_config, &broken) {
            Ok(_) => panic!("invalid CodeAnalysis assembly must not initialize"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Bridge Init failed"), "{error}");
    }

    #[test]
    fn test_check_bridge_pair_both_present() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        let config = dir.path().join("AlBridge.runtimeconfig.json");
        std::fs::write(&dll, b"fake dll").unwrap();
        std::fs::write(&config, b"{}").unwrap();

        let result = check_bridge_pair(dll.clone(), config.clone());
        assert_eq!(result, Some((dll, config)));
    }

    #[test]
    fn test_check_bridge_pair_config_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        let config = dir.path().join("AlBridge.runtimeconfig.json"); // not created
        std::fs::write(&dll, b"fake dll").unwrap();

        assert_eq!(check_bridge_pair(dll, config), None);
    }

    #[test]
    fn test_check_bridge_pair_dll_missing_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll"); // not created
        let config = dir.path().join("AlBridge.runtimeconfig.json");
        std::fs::write(&config, b"{}").unwrap();

        assert_eq!(check_bridge_pair(dll, config), None);
    }

    #[test]
    fn test_check_bridge_pair_neither_present_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        let config = dir.path().join("AlBridge.runtimeconfig.json");

        assert_eq!(check_bridge_pair(dll, config), None);
    }

    /// A directory at the DLL path is not a regular file -> None. `is_file()`
    /// must reject directories; `exists()` alone would wrongly accept them.
    #[test]
    fn test_check_bridge_pair_directory_is_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        let config = dir.path().join("AlBridge.runtimeconfig.json");
        std::fs::create_dir(&dll).unwrap(); // a dir, not a file
        std::fs::write(&config, b"{}").unwrap();

        assert_eq!(check_bridge_pair(dll, config), None);
    }

    /// Serialized because it mutates a process-global env var that other tests also read.
    ///
    /// The explicit environment override has highest precedence.
    #[test]
    #[serial]
    fn test_find_bridge_dll_uses_al_bridge_dir() {
        let prev = std::env::var("AL_BRIDGE_DIR").ok();

        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        let config = dir.path().join("AlBridge.runtimeconfig.json");
        std::fs::write(&dll, b"fake dll").unwrap();
        std::fs::write(&config, b"{}").unwrap();

        std::env::set_var("AL_BRIDGE_DIR", dir.path());
        let result = find_bridge_dll();

        // restore env before asserting
        match prev {
            Some(v) => std::env::set_var("AL_BRIDGE_DIR", v),
            None => std::env::remove_var("AL_BRIDGE_DIR"),
        }

        let (got_dll, got_config) = result.expect("a valid bridge pair should resolve");
        assert_eq!(got_dll, dll);
        assert_eq!(got_config, config);
    }

    /// `AL_BRIDGE_DIR` set to a directory that is missing the config file must
    /// not resolve to the half-populated directory.
    #[test]
    #[serial]
    fn test_find_bridge_dll_al_bridge_dir_incomplete_does_not_resolve() {
        let prev = std::env::var("AL_BRIDGE_DIR").ok();

        let dir = tempfile::tempdir().unwrap();
        let dll = dir.path().join("AlBridge.dll");
        std::fs::write(&dll, b"fake dll").unwrap();
        // deliberately do NOT create the runtimeconfig.json

        std::env::set_var("AL_BRIDGE_DIR", dir.path());
        let result = find_bridge_dll();

        match prev {
            Some(v) => std::env::set_var("AL_BRIDGE_DIR", v),
            None => std::env::remove_var("AL_BRIDGE_DIR"),
        }

        assert!(
            result.is_err(),
            "an invalid explicit override must fail closed"
        );
    }

    /// A release build finds its bridge beside the executable or in
    /// `AL_BRIDGE_DIR` and nowhere else. The directory build.rs wrote is a
    /// path on the machine that built the release, so a release al-lsp with
    /// neither runs without semantics.
    #[test]
    fn test_release_build_does_not_fall_back_to_build_output_dir() {
        assert_eq!(build_output_dir(false), None);

        let exe_dir = tempfile::tempdir().unwrap();
        let result = find_bridge_in(None, Some(exe_dir.path()), build_output_dir(false));
        let error = match result {
            Ok((dll, _)) => panic!(
                "a release build with no bridge beside it or in AL_BRIDGE_DIR loaded {}",
                dll.display()
            ),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("AL_BRIDGE_DIR"), "{error}");
        assert!(error.contains("semantic analysis is off"), "{error}");
    }
}
