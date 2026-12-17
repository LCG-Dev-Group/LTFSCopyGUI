//! Per-process, local-only named-pipe metadata broker. No tape device is opened here.
use ltfs_shell_api::{Entry, HOSTS, MAGIC, MAX_MESSAGE, Provider};
use std::{
    collections::BTreeMap,
    ffi::c_void,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    sync::{OnceLock, RwLock},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{
            ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL,
            HMODULE, LocalFree, WAIT_OBJECT_0,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        Storage::FileSystem::{
            FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FILE_READ_ATTRIBUTES,
            FILE_READ_DATA, FILE_WRITE_DATA, PIPE_ACCESS_DUPLEX, ReadFile, SYNCHRONIZE, WriteFile,
        },
        System::{
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
                GetModuleHandleExW,
            },
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
                PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, WaitNamedPipeW,
            },
            Threading::{CreateEventW, GetCurrentProcess, OpenProcessToken, WaitForSingleObject},
        },
    },
    core::{HSTRING, PCWSTR, PWSTR},
};

struct Mount {
    label: String,
    callback: Provider,
    context: usize,
}
static MOUNTS: RwLock<BTreeMap<String, Mount>> = RwLock::new(BTreeMap::new());
static STARTED: OnceLock<Result<(), String>> = OnceLock::new();
const TIMEOUT: Duration = Duration::from_millis(150);
static LAST_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// Copy a broker error without retaining any caller buffer.
/// # Safety
/// output/capacity and written must point to valid writable memory.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_ipc_last_error(
    output: *mut u8,
    capacity: u32,
    written: *mut u32,
) -> i32 {
    if output.is_null() || written.is_null() {
        return -1;
    }
    let Ok(message) = LAST_ERROR.lock() else {
        return -1;
    };
    if message.len() > capacity as usize {
        return -1;
    }
    // SAFETY: the caller owns the checked output buffer.
    unsafe {
        std::ptr::copy_nonoverlapping(message.as_ptr(), output, message.len());
        written.write(message.len() as u32);
    }
    0
}

fn pipe_name(host: &str) -> Result<String, String> {
    let pid = host.parse::<u32>().map_err(|e| e.to_string())?;
    Ok(format!(r"\\.\pipe\LTFSShellFolder-{pid}"))
}

// One outstanding operation per endpoint. Keep its event and handle alive until
// completion, including when an Explorer request exceeds its shared deadline.
struct Pipe {
    file: OwnedHandle,
    event: OwnedHandle,
    deadline: Instant,
}

impl Pipe {
    fn new(file: OwnedHandle, deadline: Instant) -> Result<Self, String> {
        // SAFETY: each endpoint exclusively owns this unnamed manual-reset event.
        let event = unsafe { CreateEventW(None, true, false, None) }.map_err(|e| e.to_string())?;
        let event = unsafe { OwnedHandle::from_raw_handle(event.0) };
        Ok(Self {
            file,
            event,
            deadline,
        })
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.file.as_raw_handle())
    }

    fn overlapped(&self) -> OVERLAPPED {
        OVERLAPPED {
            hEvent: HANDLE(self.event.as_raw_handle()),
            ..Default::default()
        }
    }

    fn accept(&mut self) -> windows::core::Result<()> {
        let mut op = self.overlapped();
        let mut ignored = 0;
        // SAFETY: idle accept has no request deadline. Wait before reusing the event.
        match unsafe { ConnectNamedPipe(self.handle(), Some(&mut op)) } {
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                unsafe { GetOverlappedResult(self.handle(), &op, &mut ignored, true) }
            }
            result => result,
        }
    }

    fn transfer(
        &mut self,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> windows::core::Result<()>,
    ) -> Result<usize, String> {
        if Instant::now() >= self.deadline {
            return Err("IPC timeout".into());
        }
        let handle = self.handle();
        let mut op = self.overlapped();
        let mut count = 0;
        // GetOverlappedResult supplies the byte count for both completion paths.
        if let Err(error) = start(handle, &mut op) {
            if error.code() != ERROR_IO_PENDING.to_hresult() {
                return Err(error.to_string());
            }

            // SAFETY: never return with the kernel still referencing the stack or buffer.
            let ready = unsafe { WaitForSingleObject(op.hEvent, remaining_ms(self.deadline)) };
            if ready != WAIT_OBJECT_0 {
                unsafe {
                    let _ = CancelIoEx(handle, Some(&op));
                    let _ = GetOverlappedResult(handle, &op, &mut count, true);
                }
                return Err("IPC timeout".into());
            }
        }

        // SAFETY: the operation completed synchronously or signaled its own event.
        unsafe { GetOverlappedResult(handle, &op, &mut count, false) }.map_err(|e| e.to_string())?;
        if count == 0 {
            return Err("Pipe closed".into());
        }
        Ok(count as usize)
    }

    fn write(&mut self, mut bytes: &[u8]) -> Result<(), String> {
        while !bytes.is_empty() {
            // SAFETY: transfer completes before the borrowed frame advances.
            let n = self.transfer(|h, op| unsafe { WriteFile(h, Some(bytes), None, Some(op)) })?;
            bytes = &bytes[n..];
        }
        Ok(())
    }

    fn read(&mut self, mut bytes: &mut [u8]) -> Result<(), String> {
        while !bytes.is_empty() {
            // SAFETY: the destination is exclusive until the read completes.
            let n = self.transfer(|h, op| unsafe { ReadFile(h, Some(bytes), None, Some(op)) })?;
            bytes = &mut bytes[n..];
        }
        Ok(())
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        if bytes.len() > MAX_MESSAGE {
            return Err("IPC message too large".into());
        }
        // LTS2 carries three UTC timestamps in each entry. Reject older layouts.
        let mut header = [0u8; 8];
        header[..4].copy_from_slice(MAGIC);
        header[4..].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        self.write(&header)?;
        self.write(bytes)
    }

    fn receive(&mut self) -> Result<Vec<u8>, String> {
        let mut header = [0u8; 8];
        self.read(&mut header)?;
        if &header[..4] != MAGIC {
            return Err("Incompatible IPC protocol".into());
        }

        // Reject oversized frames before allocating the payload.
        let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        if length > MAX_MESSAGE {
            return Err("IPC message too large".into());
        }
        let mut bytes = vec![0; length];
        self.read(&mut bytes)?;
        Ok(bytes)
    }
}

fn remaining_ms(deadline: Instant) -> u32 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_nanos()
        .div_ceil(1_000_000) as u32
}

// Publish the same small root page used by legacy pipe clients. The PID value is
// replaced atomically while the mount table is locked, including on partial unmount.
fn mount_page(mounts: &BTreeMap<String, Mount>) -> Result<Vec<u8>, String> {
    let entries: Vec<_> = mounts
        .iter()
        .map(|(drive, mount)| Entry {
            name: mount.label.clone(),
            path: drive.clone(),
            directory: true,
            ..Default::default()
        })
        .collect();
    ltfs_shell_api::encode_page(&ltfs_shell_api::PageData {
        entries,
        next: None,
    })
}

fn publish_mounts(mounts: &BTreeMap<String, Mount>) -> Result<(), String> {
    let key = windows_registry::CURRENT_USER
        .create(HOSTS)
        .map_err(|e| e.to_string())?;
    let pid = std::process::id().to_string();
    if mounts.is_empty() {
        return key.remove_value(pid).map_err(|e| e.to_string());
    }
    // Registry discovery bypasses the pipe header. Tag its archived payload too.
    let mut bytes = mount_page(mounts)?;
    bytes.extend_from_slice(MAGIC);
    key.set_value(pid, &bytes.as_slice().into())
        .map_err(|e| e.to_string())
}

fn dispatch(input: &[u8]) -> Result<Vec<u8>, String> {
    let request = ltfs_shell_api::decode_request(input)?;
    let mounts = MOUNTS.read().map_err(|e| e.to_string())?;
    if request.drive.is_empty() && request.operation == "list" {
        return mount_page(&mounts);
    }

    // The provider validates operations and busy state atomically. Keep the read
    // guard through the call so removal is a lifetime barrier for its context.
    let mount = mounts.get(&request.drive).ok_or("Drive is not mounted")?;
    let mut output = Vec::<u8>::with_capacity(MAX_MESSAGE);
    let mut length = 0;
    // SAFETY: the publisher promises a live callback until remove acquires its write guard.
    let status = unsafe {
        (mount.callback)(
            mount.context as *mut c_void,
            input.as_ptr(),
            input.len() as u32,
            output.as_mut_ptr(),
            MAX_MESSAGE as u32,
            &mut length,
        )
    };
    if status != 0 || length as usize > MAX_MESSAGE {
        return Err(format!("Provider failed: {status}"));
    }
    // SAFETY: a successful provider initialized exactly length bytes in this allocation.
    unsafe {
        output.set_len(length as usize);
    }
    Ok(output)
}

// The elevated Writer and desktop Explorer must agree on client access without
// granting clients the right to create additional pipe instances.
const CLIENT_ACCESS: u32 =
    FILE_READ_DATA.0 | FILE_WRITE_DATA.0 | FILE_READ_ATTRIBUTES.0 | SYNCHRONIZE.0;

fn pipe_security() -> windows::core::Result<PSECURITY_DESCRIPTOR> {
    let mut token = HANDLE::default();
    // SAFETY: the owned token and aligned buffer remain live through SID conversion.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let mut user = [0usize; 32];
    let mut length = 0;
    let mut sid = PWSTR::null();

    // TOKEN_USER includes a pointer into the buffer, followed by the account SID.
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenUser,
            Some(user.as_mut_ptr().cast()),
            size_of_val(&user) as u32,
            &mut length,
        )?;
        ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid)?;
    }
    let account = unsafe { sid.to_string() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sid.0.cast())));
    }

    // Allow the same user at desktop integrity; exclude low integrity writers.
    let sddl = HSTRING::from(format!(
        "D:P(A;;0x{CLIENT_ACCESS:08x};;;{})S:(ML;;NW;;;ME)",
        account?
    ));
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &sddl,
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?
    };
    Ok(descriptor)
}

fn serve(ready: &std::sync::mpsc::SyncSender<Result<(), String>>) -> Result<(), String> {
    let name: Vec<u16> = pipe_name(&std::process::id().to_string())?
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let descriptor = pipe_security().map_err(|e| e.to_string())?;
    let security = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        ..Default::default()
    };

    // SAFETY: CreateNamedPipeW consumes the descriptor during the call. Preserve
    // its error before releasing the allocation returned by the SDDL converter.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
            1,
            65536,
            65536,
            0,
            Some(&security),
        )
    };
    let failure = handle.is_invalid().then(windows::core::Error::from_thread);
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    if let Some(error) = failure {
        return Err(error.to_string());
    }

    // SAFETY: the server owns this handle for its entire lifetime. Reuse the instance
    // so the next Explorer request can wait for it without a missing-pipe window.
    let mut pipe = Pipe::new(
        unsafe { OwnedHandle::from_raw_handle(handle.0) },
        Instant::now(),
    )?;
    let _ = ready.send(Ok(()));
    loop {
        match pipe.accept() {
            Ok(()) => {
                pipe.deadline = Instant::now() + TIMEOUT;
                if let Ok(input) = pipe.receive() {
                    let response = dispatch(&input).unwrap_or_default();
                    if pipe.send(&response).is_ok() {
                        let _ = pipe.read(&mut [0]);
                    }
                }
            }
            // A client may close before the server reaches ConnectNamedPipe.
            Err(e) if e.code() == ERROR_NO_DATA.to_hresult() => {}
            Err(e) => return Err(e.to_string()),
        }
        // SAFETY: the acknowledgement or a terminal error ended this conversation.
        let _ = unsafe { DisconnectNamedPipe(pipe.handle()) };
    }
}

// FFI input is length-delimited UTF-8; callers own the pointers until return.
unsafe fn text<'a>(ptr: *const u8, length: u32) -> Result<&'a str, String> {
    if ptr.is_null() || length as usize > MAX_MESSAGE {
        return Err("Invalid buffer".into());
    }
    // SAFETY: the C caller guarantees a readable range of length bytes.
    std::str::from_utf8(unsafe { std::slice::from_raw_parts(ptr, length as usize) })
        .map_err(|e| e.to_string())
}

/// Register a callback for a mounted tape. Returns zero on success.
/// # Safety
/// All slices must be valid; callback/context must remain live until ltsh_remove returns.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_publish(
    drive: *const u8,
    drive_len: u32,
    label: *const u8,
    label_len: u32,
    callback: Provider,
    context: *mut c_void,
) -> i32 {
    let result = (|| {
        // SAFETY: checked, borrowed FFI slices are immediately converted to owned strings.
        let drive = unsafe { text(drive, drive_len)? }.to_owned();
        let label = unsafe { text(label, label_len)? }.to_owned();
        STARTED
            .get_or_init(|| {
                let mut module = HMODULE::default();
                // SAFETY: a live function address identifies this DLL; pin prevents worker unload.
                unsafe {
                    GetModuleHandleExW(
                        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                        PCWSTR(ltsh_publish as *const () as *const u16),
                        &mut module,
                    )
                }.map_err(|e| e.to_string())?;
                let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                thread::Builder::new()
                    .name("ltfs-shell-ipc".into())
                    .spawn(move || {
                        if let Err(error) = serve(&sender) {
                            if let Ok(mut last) = LAST_ERROR.lock() {
                                *last = error.clone();
                            }
                            let _ = sender.send(Err(error));
                        }
                    })
                    .map_err(|e| e.to_string())?;
                receiver
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|e| e.to_string())??;
                Ok(())
            })
            .as_ref()
            .map_err(Clone::clone)?;

        // Replacement is forbidden: each native context belongs to one explicit mount.
        let mut mounts = MOUNTS.write().map_err(|e| e.to_string())?;
        if mounts.contains_key(&drive) {
            return Err("Drive already mounted".to_string());
        }
        mounts.insert(
            drive.clone(),
            Mount {
                label,
                callback,
                context: context as usize,
            },
        );

        // Never retain the caller’s context if publication failed.
        if let Err(error) = publish_mounts(&mounts) {
            mounts.remove(&drive);
            return Err(error);
        }
        Ok::<_, String>(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            if let Ok(mut message) = LAST_ERROR.lock() {
                *message = error;
            }
            -1
        }
    }
}

/// Remove a mount; return only after its last callback finishes.
/// # Safety
/// drive points to drive_len readable bytes of UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_remove(drive: *const u8, drive_len: u32) -> i32 {
    // SAFETY: the caller supplies a valid borrowed UTF-8 slice.
    let Ok(drive) = (unsafe { text(drive, drive_len) }) else {
        return -1;
    };
    let Ok(mut mounts) = MOUNTS.write() else {
        return -1;
    };
    if mounts.remove(drive).is_some() && publish_mounts(&mounts).is_err() {
        return -1;
    }
    0
}

/// Query a provider using only a local pipe; no DLL callback crosses processes.
/// # Safety
/// Input ranges must be readable, output/capacity and written must be writable and disjoint.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_query(
    host: *const u8,
    host_len: u32,
    input: *const u8,
    input_len: u32,
    output: *mut u8,
    capacity: u32,
    written: *mut u32,
) -> i32 {
    if output.is_null() || written.is_null() {
        return -1;
    }
    let result = (|| {
        // SAFETY: checked, bounded borrowed input buffers supplied by the caller.
        let name = pipe_name(unsafe { text(host, host_len)? })?;
        if input.is_null() || input_len as usize > MAX_MESSAGE {
            return Err("Invalid request".into());
        }
        let input = unsafe { std::slice::from_raw_parts(input, input_len as usize) };
        let deadline = Instant::now() + TIMEOUT;
        let operation = ltfs_shell_api::decode_request(input)?.operation;
        let response = loop {
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .access_mode(CLIENT_ACCESS)
                .custom_flags(FILE_FLAG_OVERLAPPED.0 | 0x0010_0000 | 0x0001_0000)
                .open(&name);
            let file = match file {
                Ok(file) => file,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY.0 as i32) => {
                    // Wait only on contention; zero would select the server's default timeout.
                    let wait = remaining_ms(deadline);
                    let wide = windows::core::HSTRING::from(name.as_str());
                    if wait == 0 || !unsafe { WaitNamedPipeW(&wide, wait) }.as_bool() {
                        return Err("IPC connection timeout".into());
                    }
                    continue;
                }
                Err(e) => return Err(e.to_string()),
            };

            // Only metadata lists may be retried once a frame has been submitted.
            let mut pipe = Pipe::new(file.into(), deadline)?;
            pipe.send(input)?;
            match pipe.receive() {
                Ok(response) => {
                    pipe.write(&[1])?;
                    break response;
                }
                Err(_) if operation == "list" && Instant::now() < deadline => continue,
                Err(e) => return Err(e),
            }
        };
        // A valid archived PageData is never empty. A zero-length frame is the
        // provider's rejection, not a successful transfer or a retry request.
        if response.is_empty() {
            return Err("Writer rejected the request".into());
        }
        if response.len() > capacity as usize {
            return Err("Output too small".into());
        }

        // SAFETY: capacity was checked above; source and destination do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(response.as_ptr(), output, response.len());
            written.write(response.len() as u32);
        }
        Ok::<_, String>(())
    })();
    match result {
        Ok(()) => 0,
        Err(error) => {
            if let Ok(mut message) = LAST_ERROR.lock() {
                *message = error;
            }
            -1
        }
    }
}
