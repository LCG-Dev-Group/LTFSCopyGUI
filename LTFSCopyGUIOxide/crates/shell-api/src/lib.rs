//! Shared metadata protocol and explicit loading of the separate IPC DLL.
use std::{ffi::c_void, path::Path, sync::OnceLock};
use windows::Win32::Foundation::{E_INVALIDARG, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};
use windows::core::PCWSTR;

/// Shell class and per-user discovery key shared by host and Explorer.
pub const CLSID: &str = "{8D428170-9FB0-43B5-8730-4BF9ABF55BE8}";
pub const HOSTS: &str = "Software\\LTFSCopyGUI\\ShellFolder\\Hosts";
// Entry layout shared by the broker, registry snapshots and cached PIDLs.
pub const MAGIC: &[u8; 4] = b"LTS2";
pub const MAX_MESSAGE: usize = 16 * 1024 * 1024;

/// Temporary empty directory handles for explicit Shell transfers.
pub fn transfer_root() -> std::path::PathBuf {
    std::env::temp_dir().join("LTFSCopyGUI.Shell")
}

/// An index-only child; no field contains a filesystem parsing path.
#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub directory: bool,
    pub size: Option<u64>,
    // UTC FILETIME ticks in Modified, Created, Accessed order. Zero means absent.
    pub times: [u64; 3],
}

/// Explorer addresses a mounted provider without exposing a tape device path.
#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Location {
    pub host: String,
    pub drive: String,
    pub path: String,
}

/// Only list and explicit GUI transfer commands cross the boundary.
#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Request {
    pub drive: String,
    pub path: String,
    pub operation: String,
    pub cursor: Option<[i64; 5]>,
    pub include_files: bool,
}

/// FFI callback buffers are borrowed for the duration of the call only.
pub type Provider =
    unsafe extern "system" fn(*mut c_void, *const u8, u32, *mut u8, u32, *mut u32) -> i32;
type Publish =
    unsafe extern "system" fn(*const u8, u32, *const u8, u32, Provider, *mut c_void) -> i32;
type Remove = unsafe extern "system" fn(*const u8, u32) -> i32;
type Query =
    unsafe extern "system" fn(*const u8, u32, *const u8, u32, *mut u8, u32, *mut u32) -> i32;

/// The module stays loaded while its function pointers are in use.
pub struct Ipc {
    _library: libloading::Library,
    publish: Publish,
    remove: Remove,
    query: Query,
}
static IPC: OnceLock<Result<Ipc, String>> = OnceLock::new();

impl Ipc {
    /// Load only the IPC DLL beside the calling native module.
    pub fn load() -> Result<&'static Self, String> {
        IPC.get_or_init(|| unsafe { Self::open() })
            .as_ref()
            .map_err(Clone::clone)
    }

    // SAFETY: the module address is valid and the DLL ABI names are versioned here.
    unsafe fn open() -> Result<Self, String> {
        let mut module = HMODULE::default();
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(Self::load as *const () as *const u16),
                &mut module,
            )
        }.map_err(|e| e.to_string())?;
        let mut path = vec![0u16; 32768];
        let count = unsafe { GetModuleFileNameW(Some(module), &mut path) } as usize;
        if count == 0 || count == path.len() {
            return Err("Cannot locate IPC module".into());
        }
        let path = std::path::PathBuf::from(String::from_utf16_lossy(&path[..count]));
        let path = path
            .parent()
            .ok_or("Missing module directory")?
            .join("ltfs_shell_ipc.dll");

        // SAFETY: load from an absolute sibling path, never the process search path.
        let library = unsafe { libloading::Library::new(path) }.map_err(|e| e.to_string())?;
        let publish =
            *unsafe { library.get::<Publish>(b"ltsh_publish\0") }.map_err(|e| e.to_string())?;
        let remove =
            *unsafe { library.get::<Remove>(b"ltsh_remove\0") }.map_err(|e| e.to_string())?;
        let query = *unsafe { library.get::<Query>(b"ltsh_query\0") }.map_err(|e| e.to_string())?;
        Ok(Self {
            _library: library,
            publish,
            remove,
            query,
        })
    }

    /// Publish a provider whose callback remains valid until remove returns.
    /// # Safety
    /// Callback and context must outlive the registration and support concurrent calls.
    pub unsafe fn publish(
        &self,
        drive: &str,
        label: &str,
        callback: Provider,
        context: *mut c_void,
    ) -> i32 {
        unsafe {
            (self.publish)(
                drive.as_ptr(),
                drive.len() as u32,
                label.as_ptr(),
                label.len() as u32,
                callback,
                context,
            )
        }
    }

    /// Remove a provider and wait for any outstanding callback to complete.
    pub fn remove(&self, drive: &str) -> i32 {
        // SAFETY: both slices remain valid for this synchronous FFI call.
        unsafe { (self.remove)(drive.as_ptr(), drive.len() as u32) }
    }

    /// Read diagnostics from the loaded broker, without searching for another library.
    pub fn last_error(&self) -> String {
        type ErrorFn = unsafe extern "system" fn(*mut u8, u32, *mut u32) -> i32;
        let mut bytes = [0u8; 8192];
        let mut written = 0;
        // SAFETY: this fixed ABI symbol belongs to the already-loaded IPC DLL.
        let result = unsafe { self._library.get::<ErrorFn>(b"ltsh_ipc_last_error\0") };
        if let Ok(call) = result {
            let status = unsafe { call(bytes.as_mut_ptr(), bytes.len() as u32, &mut written) };
            if status == 0 && written as usize <= bytes.len() {
                return String::from_utf8_lossy(&bytes[..written as usize]).into_owned();
            }
        }
        "IPC failure".into()
    }

    /// Query bounded metadata or submit an explicit interactive transfer command.
    pub fn request(&self, host: &str, request: &Request) -> Result<Page, String> {
        let input = encode_request(request)?;
        let mut output = Vec::<u8>::with_capacity(MAX_MESSAGE);
        let mut written = 0;
        // SAFETY: all pointers refer to valid buffers for the synchronous call.
        let status = unsafe {
            (self.query)(
                host.as_ptr(),
                host.len() as u32,
                input.as_ptr(),
                input.len() as u32,
                output.as_mut_ptr(),
                MAX_MESSAGE as u32,
                &mut written,
            )
        };
        if status != 0 || written as usize > MAX_MESSAGE {
            return Err(format!(
                "IPC request failed: {status}: {}",
                self.last_error()
            ));
        }
        // SAFETY: successful query initialized exactly written bytes in the allocated output.
        unsafe {
            output.set_len(written as usize);
        }
        Page::new(output)
    }
}

/// Discover live hosts; stale registry entries never cause tape reads.
pub fn host_alive(host: &str) -> bool {
    let Ok(pid) = host.parse::<u32>() else {
        return false;
    };
    // SAFETY: the handle only checks whether the publishing process is still running.
    match unsafe {
        windows::Win32::System::Threading::OpenProcess(
            windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        )
    } {
        Ok(handle) => {
            // An exit waiter can keep the process object alive after termination.
            let mut exit_code = 0;
            let running = unsafe {
                windows::Win32::System::Threading::GetExitCodeProcess(handle, &mut exit_code)
            }.is_ok()
                && exit_code == 259; // STILL_ACTIVE
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
            running
        }
        Err(error) => error.code() != E_INVALIDARG,
    }
}

// Only current Writers publish compatible root snapshots. Never probe a legacy
// host through the pipe while Explorer is enumerating its navigation tree.
pub fn hosts() -> Vec<(String, Page)> {
    let Ok(key) = windows_registry::CURRENT_USER.open(HOSTS) else {
        return Vec::new();
    };
    let Ok(values) = key.values() else {
        return Vec::new();
    };

    // Ignore exited Writers even if no Explorer view was watching when they closed.
    let mut hosts = Vec::new();
    for (host, value) in values {
        if let Some(bytes) = value.strip_suffix(MAGIC)
            && host_alive(&host)
            && let Ok(page) = Page::new(bytes.to_vec())
        {
            hosts.push((host, page));
        }
    }
    hosts
}

pub fn forget_host(host: &str) {
    if let Ok(key) = windows_registry::CURRENT_USER.create(HOSTS) {
        let _ = key.remove_value(host);
    }
}

/// Validate an installation directory before writing COM registration.
pub fn installation(path: &Path) -> bool {
    path.is_absolute()
        && path.join("ltfscopy_oxide.dll").is_file()
        && path.join("ltfs_shell_ipc.dll").is_file()
}

/// Validated archived page. The private bytes are never changed after validation.
pub struct Page {
    bytes: Vec<u8>,
}
impl Page {
    fn new(bytes: Vec<u8>) -> Result<Self, String> {
        rkyv::access::<ArchivedPageData, rkyv::rancor::Error>(&bytes).map_err(|e| e.to_string())?;
        Ok(Self { bytes })
    }
    pub fn data(&self) -> &ArchivedPageData {
        // SAFETY: new validated this exact immutable buffer with the same archived type.
        unsafe { rkyv::access_unchecked::<ArchivedPageData>(&self.bytes) }
    }
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct PageData {
    pub entries: Vec<Entry>,
    pub next: Option<[i64; 5]>,
}

pub fn encode_page(page: &PageData) -> Result<Vec<u8>, String> {
    rkyv::to_bytes::<rkyv::rancor::Error>(page)
        .map(|b| b.to_vec())
        .map_err(|e| e.to_string())
}
pub fn encode_request(request: &Request) -> Result<Vec<u8>, String> {
    rkyv::to_bytes::<rkyv::rancor::Error>(request)
        .map(|b| b.to_vec())
        .map_err(|e| e.to_string())
}
pub fn decode_request(bytes: &[u8]) -> Result<Request, String> {
    rkyv::from_bytes::<Request, rkyv::rancor::Error>(bytes).map_err(|e| e.to_string())
}
