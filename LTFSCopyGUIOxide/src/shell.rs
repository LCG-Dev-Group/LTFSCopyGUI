//! Per-user COM registration and managed-provider bridge for the LTFS Shell namespace.
use ltfs_shell_api::Ipc;
use std::{ffi::c_void, path::Path};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    SHCNE_ASSOCCHANGED, SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify, SHParseDisplayName,
};
use windows::core::PCWSTR;
use windows_registry::CURRENT_USER;

const CLASS: &str = "Software\\Classes\\CLSID\\{8D428170-9FB0-43B5-8730-4BF9ABF55BE8}";
const NAMESPACE: &str =
    "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\MyComputer\\NameSpace\\{8D428170-9FB0-43B5-8730-4BF9ABF55BE8}";
const EXTRACT_CLASS: &str = r"Software\Classes\CLSID\{75842941-76BB-4FE7-B780-A7D14A7FF5C0}";
const EXTRACT_HANDLER: &str = r"Software\Classes\Directory\shellex\DragDropHandlers\LTFSCopyGUI";
const TRANSFER_HANDLER: &str = r"Software\Classes\Directory\shellex\CopyHookHandlers\LTFSCopyGUI";
const OWNER: &str = "LTFSCopyGUI.ShellFolder.v1";

static LAST_ERROR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
fn status(result: Result<(), String>) -> i32 {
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

/// Copy the last native Shell failure as UTF-8, without a trailing NUL.
/// # Safety
/// output/capacity and written are writable, disjoint ranges.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_last_error(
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
    let bytes = message.as_bytes();
    if bytes.len() > capacity as usize {
        return -1;
    }
    // SAFETY: the capacity was checked and the caller owns the output range.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        written.write(bytes.len() as u32);
    }
    0
}

fn owned(path: &str) -> Result<(), String> {
    if let Ok(key) = CURRENT_USER.open(path)
        && key.get_string("Owner").as_deref() != Ok(OWNER)
    {
        return Err("Registration belongs to another installer".into());
    }
    Ok(())
}
fn register(directory: &str) -> Result<(), String> {
    let directory = Path::new(directory);
    if !ltfs_shell_api::installation(directory) {
        return Err("Both Oxide and IPC DLLs must be installed together".into());
    }
    owned(CLASS)?;
    owned(NAMESPACE)?;
    owned(EXTRACT_CLASS)?;
    owned(EXTRACT_HANDLER)?;
    owned(TRANSFER_HANDLER)?;
    let class = CURRENT_USER.create(CLASS).map_err(|e| e.to_string())?;
    class.set_string("Owner", OWNER).map_err(|e| e.to_string())?;
    class
        .set_string("", "LTFSCopyGUI")
        .map_err(|e| e.to_string())?;
    class
        .set_u32("System.IsPinnedToNameSpaceTree", 1)
        .map_err(|e| e.to_string())?;

    // No file-association/thumbnail/property handlers are registered for virtual children.
    let server = class.create("InprocServer32").map_err(|e| e.to_string())?;
    server
        .set_string(
            "",
            directory
                .join("ltfscopy_oxide.dll")
                .to_string_lossy()
                .as_ref(),
        )
        .map_err(|e| e.to_string())?;
    server
        .set_string("ThreadingModel", "Apartment")
        .map_err(|e| e.to_string())?;
    class
        .create("ShellFolder")
        .and_then(|key| key.set_u32("Attributes", 0xA000_0000))
        .map_err(|e| e.to_string())?;
    // Both handlers belong to our per-user Shell extension.
    let extract = CURRENT_USER
        .create(EXTRACT_CLASS)
        .map_err(|e| e.to_string())?;
    extract
        .set_string("Owner", OWNER)
        .map_err(|e| e.to_string())?;
    let handler = extract.create("InprocServer32").map_err(|e| e.to_string())?;
    handler
        .set_string(
            "",
            directory
                .join("ltfscopy_oxide.dll")
                .to_string_lossy()
                .as_ref(),
        )
        .map_err(|e| e.to_string())?;
    handler
        .set_string("ThreadingModel", "Apartment")
        .map_err(|e| e.to_string())?;

    for key in [EXTRACT_HANDLER, TRANSFER_HANDLER] {
        let handler = CURRENT_USER.create(key).map_err(|e| e.to_string())?;
        handler
            .set_string("Owner", OWNER)
            .map_err(|e| e.to_string())?;
        handler
            .set_string("", "{75842941-76BB-4FE7-B780-A7D14A7FF5C0}")
            .map_err(|e| e.to_string())?;
    }
    let namespace = CURRENT_USER.create(NAMESPACE).map_err(|e| e.to_string())?;
    namespace
        .set_string("Owner", OWNER)
        .map_err(|e| e.to_string())?;
    namespace
        .set_string("", "LTFSCopyGUI")
        .map_err(|e| e.to_string())?;
    notify();
    Ok(())
}

fn notify() {
    // SAFETY: association change has no payload pointers and only invalidates Shell caches.
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }

    // Initialize only this call's COM reference; an existing STA remains usable.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    for name in [
        "::{20D04FE0-3AEA-1069-A2D8-08002B30309D}".to_owned(),
        format!(
            "::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}\\::{}",
            ltfs_shell_api::CLSID
        ),
    ] {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut pidl = std::ptr::null_mut();
        // SAFETY: the input is terminated; the returned absolute PIDL is task allocated.
        if unsafe { SHParseDisplayName(PCWSTR(name.as_ptr()), None, &mut pidl, 0, None) }.is_ok() {
            unsafe {
                SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl.cast()), None);
                CoTaskMemFree(Some(pidl.cast()));
            }
        }
    }
    if initialized {
        unsafe {
            CoUninitialize();
        }
    }
}

// C ABI strings are length-delimited UTF-8; no pointer is retained after return.
unsafe fn text<'a>(pointer: *const u8, length: u32) -> Result<&'a str, String> {
    if pointer.is_null() || length > 32768 {
        return Err("Invalid string".into());
    }
    unsafe { std::str::from_utf8(std::slice::from_raw_parts(pointer, length as usize)) }
        .map_err(|e| e.to_string())
}

/// Register the current user's Shell entry against this installation directory.
/// # Safety
/// directory must point to length readable bytes of UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_register(directory: *const u8, length: u32) -> i32 {
    // SAFETY: borrowed string is validated before registration.
    status(unsafe { text(directory, length) }.and_then(register))
}

/// Remove only this extension's registration, retaining every tape and file.
#[unsafe(no_mangle)]
pub extern "system" fn ltsh_unregister() -> i32 {
    let result = (|| {
        owned(CLASS)?;
        owned(NAMESPACE)?;
        owned(EXTRACT_CLASS)?;
        owned(EXTRACT_HANDLER)?;
        owned(TRANSFER_HANDLER)?;
        for path in [
            TRANSFER_HANDLER,
            EXTRACT_HANDLER,
            EXTRACT_CLASS,
            NAMESPACE,
            CLASS,
        ] {
            if CURRENT_USER.open(path).is_ok() {
                CURRENT_USER.remove_tree(path).map_err(|e| e.to_string())?;
            }
        }
        notify();
        Ok::<_, String>(())
    })();
    status(result)
}

// Mounted stores and transfer requests are owned in Rust, never queried through a VB callback.
// One in-flight operation per mount. A second request must never run later.
#[derive(Default)]
struct Operation {
    busy: bool,
    pending: Option<ltfs_shell_api::Request>,
    waiting: Option<(String, std::time::Instant)>,
}

impl Operation {
    fn expire_handoff(&mut self) {
        if self
            .waiting
            .as_ref()
            .is_some_and(|(_, since)| since.elapsed().as_secs() >= 60)
        {
            self.waiting = None;
        }
    }
}

/// Reserve the Writer UI from acceptance until dispatch, including manifest preparation.
/// # Safety
/// drive must point to len readable UTF-8 bytes for the duration of the call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_handoff(drive: *const u8, len: u32, cancel: u32) -> i32 {
    let result = (|| {
        let id = unsafe { text(drive, len)? };
        let mounts = MOUNTS.lock().map_err(|e| e.to_string())?;
        let mount = mounts.get(id).ok_or("Not mounted")?;
        let mut op = mount.operation.lock().map_err(|e| e.to_string())?;
        op.expire_handoff();

        // Cancellation must also catch an offer received just before the button click.
        let reserved = op.waiting.is_some() || op.pending.is_some();
        if cancel != 0 {
            op.waiting = None;
            let pending = op.pending.take();
            drop(op);
            drop(mounts);

            // Release the other Writer without holding either local mutex across IPC.
            if let Some(request) =
                pending.filter(|r| matches!(r.operation.as_str(), "drop-tape" | "cut-tape"))
            {
                let mut fields = request.path.split('\0');
                if let (Some(host), Some(drive), Some(_), Some(token)) =
                    (fields.next(), fields.next(), fields.next(), fields.next())
                {
                    let _ = send_offer(host, drive.to_owned(), token.to_owned());
                }
            }
        }
        Ok::<_, String>(i32::from(reserved))
    })();
    result.unwrap_or(-1)
}

/// Mirror Writer activity, including operations started outside Explorer.
/// # Safety
/// drive is a readable UTF-8 buffer for the duration of this call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_busy(drive: *const u8, len: u32, busy: u32) -> i32 {
    status((|| {
        let id = unsafe { text(drive, len)? };
        let mounts = MOUNTS.lock().map_err(|e| e.to_string())?;
        let mount = mounts.get(id).ok_or("Not mounted")?;
        let mut op = mount.operation.lock().map_err(|e| e.to_string())?;
        // A window being disabled must not silently discard an accepted command.
        op.busy = busy != 0;
        Ok(())
    })())
}

struct Mount {
    can_transfer: bool,
    menu: Vec<u8>,
    selections: std::sync::Mutex<[Option<Selection>; 2]>,
    changed: std::sync::RwLock<std::collections::HashMap<String, std::sync::Arc<DirectoryView>>>,
    store: ltfscopy_schema::StoreContext,
    root: i64,
    operation: std::sync::Mutex<Operation>,
}
static MOUNTS: std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<Mount>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

// A changed directory replaces only its original page chain. Native pages for the
// rest of the tape, including unvisited subtrees, stay lazy and independent.
struct DirectoryView {
    children: Vec<ltfs_shell_api::Entry>,
    folders: usize,
    uids: Vec<i64>,
    hashes: std::collections::HashMap<i64, Vec<(String, String)>>,
}
// Jiff parses the LTFS timestamp. FILETIME counts 100 ns ticks since 1601.
fn file_time(text: &str) -> Option<u64> {
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    let timestamp = text.trim().parse::<jiff::Timestamp>().ok()?;
    let ticks = timestamp.as_nanosecond().div_euclid(100) + UNIX_EPOCH_TICKS;
    u64::try_from(ticks).ok()
}

impl DirectoryView {
    fn page(&self, request: &ltfs_shell_api::Request) -> Result<Vec<u8>, String> {
        let end = if request.include_files {
            self.children.len()
        } else {
            self.folders
        };
        let start = request
            .cursor
            .filter(|c| c[4] == -1)
            .map_or(0, |c| c[0] as usize)
            .min(end);
        let stop = (start + 1024).min(end);
        let next = (stop < end).then_some([stop as i64, 0, 0, 0, -1]);
        ltfs_shell_api::encode_page(&ltfs_shell_api::PageData {
            entries: self.children[start..stop].to_vec(),
            next,
        })
    }
}

/// Replace a directory's metadata while retaining the provider, tickets and command queue.
/// # Safety
/// The caller pins both UTF-8 buffers for this synchronous call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_refresh(
    drive: *const u8,
    length: u32,
    data: *const u8,
    size: u32,
) -> i32 {
    let result = (|| {
        let id = unsafe { text(drive, length)? };
        if data.is_null() {
            return Err("Missing data".into());
        }
        let input = std::str::from_utf8(unsafe { std::slice::from_raw_parts(data, size as usize) })
            .map_err(|e| e.to_string())?;
        let mut fields = input.split_terminator('\0').peekable();
        // The v2 refresh carries three times. Accept legacy four-field rows as well.
        let first = fields.next().ok_or("Missing directory")?;
        let extended = first.as_bytes() == ltfs_shell_api::MAGIC;
        let folder = if extended {
            fields.next().ok_or("Missing directory")?
        } else {
            first
        };
        let mut children = Vec::new();
        let mut folders = 0;
        let mut uids = Vec::new();
        let mut hashes = std::collections::HashMap::new();
        while let Some(uid) = fields.next() {
            let uid = uid.parse::<i64>().map_err(|e| e.to_string())?;
            let name = fields.next().ok_or("Missing name")?.to_owned();
            let length = fields
                .next()
                .ok_or("Missing length")?
                .parse::<i64>()
                .map_err(|e| e.to_string())?;
            let mut times = [0; 3];
            for time in &mut times[..if extended { 3 } else { 1 }] {
                *time = file_time(fields.next().ok_or("Missing time")?).unwrap_or_default();
            }
            // Only changed files carry an optional block in the local Writer refresh.
            // A numeric UID still starts the next row in all older refresh buffers.
            if extended && length >= 0 && fields.next_if_eq(&"hashes").is_some() {
                let mut attrs = Vec::new();
                loop {
                    let key = fields.next().ok_or("Missing hash key")?;
                    if key.is_empty() {
                        break;
                    }
                    let value = fields.next().ok_or("Missing hash value")?;
                    attrs.push((key.to_owned(), value.to_owned()));
                }
                hashes.insert(uid, attrs);
            }

            folders += usize::from(length < 0);
            uids.push(uid);
            children.push(ltfs_shell_api::Entry {
                name,
                path: format!("{folder}/{uid}"),
                directory: length < 0,
                size: u64::try_from(length).ok(),
                times,
            });
        }

        // Keep display order intact and membership checks logarithmic for large selections.
        uids.sort_unstable();
        // Publish atomically, then wake only views that are displaying this mount.
        let mount = MOUNTS
            .lock()
            .map_err(|e| e.to_string())?
            .get(id)
            .cloned()
            .ok_or("Not mounted")?;
        mount.changed.write().map_err(|e| e.to_string())?.insert(
            folder.into(),
            std::sync::Arc::new(DirectoryView {
                children,
                folders,
                uids,
                hashes,
            }),
        );
        ltfs_shell_folder::notify_views(id, folder);
        Ok(())
    })();
    status(result)
}

// Entries are kept in the Writer. No file content or path list is written to disk.
struct Selection {
    token: String,
    path: std::path::PathBuf,
    paths: String,
    cut: bool,
}
impl Drop for Selection {
    fn drop(&mut self) {
        // Remove only this exact empty directory, never its contents.
        let _ = std::fs::remove_dir(&self.path);
    }
}

impl Mount {
    // A retained PIDL or transfer ticket can outlive any ancestor. Only refreshed parents
    // supersede the immutable index; a rename keeps its UID and remains navigable.
    fn current_view(&self, path: &str) -> Result<Option<std::sync::Arc<DirectoryView>>, String> {
        let changed = self.changed.read().map_err(|e| e.to_string())?;
        if changed.is_empty() {
            return Ok(None);
        }

        // Match whole UID components so removing /1 never hides /11.
        let mut child = path;
        while let Some((parent, uid)) = child.rsplit_once('/') {
            if let Some(view) = changed.get(parent) {
                let uid = uid.parse::<i64>().map_err(|e| e.to_string())?;
                if view.uids.binary_search(&uid).is_err() {
                    return Err("Entry no longer exists".into());
                }
            }
            child = parent;
        }
        Ok(changed.get(path).cloned())
    }

    // LTS2 properties use ordinary name/value rows. Retained PIDLs must still
    // refer to a file in the current directory before consulting the snapshot.
    fn hashes(&self, request: &ltfs_shell_api::Request) -> Result<Vec<u8>, String> {
        let (folder, uid) = request.path.rsplit_once('/').ok_or("Missing file UID")?;
        let uid = uid.parse::<i64>().map_err(|e| e.to_string())?;
        let view = self.current_view(folder)?;
        if view
            .as_ref()
            .is_some_and(|v| v.uids.binary_search(&uid).is_err())
        {
            return Err("Entry no longer exists".into());
        }

        // An explicit empty update also overrides the mounted file's attributes.
        let (attrs, next) = match view.as_ref().and_then(|v| v.hashes.get(&uid)) {
            Some(attrs) => (attrs.clone(), None),
            None => self
                .store
                .shell_file_attributes(self.root, folder, uid, request.cursor)?,
        };

        // Filter before IPC. Other extended attributes may contain archive metadata.
        let mut page = ltfs_shell_api::PageData {
            next,
            ..Default::default()
        };
        for (key, value) in attrs {
            let key = key.to_ascii_lowercase();
            let Some(algorithm) = key.strip_prefix("ltfs.hash.") else {
                continue;
            };
            let algorithm = algorithm.strip_suffix("sum").unwrap_or(algorithm);
            let value = value.trim();
            if algorithm.is_empty()
                || value.is_empty()
                || algorithm.chars().any(char::is_control)
                || value.chars().any(char::is_control)
            {
                continue;
            }

            // Keep unknown algorithms too, independent of the Writer column settings.
            page.entries.push(ltfs_shell_api::Entry {
                path: algorithm.to_ascii_uppercase(),
                name: value.to_owned(),
                ..Default::default()
            });
        }
        ltfs_shell_api::encode_page(&page)
    }

    fn select(&self, request: ltfs_shell_api::Request) -> Result<Vec<u8>, String> {
        if !self.can_transfer
            || request.path.is_empty()
            || request.drive.len() != 32
            || !request.drive.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("Unavailable selection".into());
        }
        let root = ltfs_shell_api::transfer_root();
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let id = unsafe { windows::Win32::System::Com::CoCreateGuid() }.map_err(|e| e.to_string())?;
        let token = format!("{:032x}", id.to_u128());
        let path = root.join(
            format!("LTFS-{}-{}-{token}", std::process::id(), request.drive),
        );
        std::fs::create_dir(&path).map_err(|e| e.to_string())?;

        // New drags cannot invalidate the clipboard. Submitted commands own their paths.
        let entry = ltfs_shell_api::Entry {
            path: path.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let selection = Selection {
            token,
            path,
            paths: request.path,
            cut: request.operation == "select-cut",
        };
        let slot = usize::from(request.operation == "select-drag");
        self.selections.lock().map_err(|e| e.to_string())?[slot] = Some(selection);
        ltfs_shell_api::encode_page(&ltfs_shell_api::PageData {
            entries: vec![entry],
            next: None,
        })
    }

    fn route(&self, request: &mut ltfs_shell_api::Request) -> Result<(), String> {
        let (token, target) = request.path.split_once('\0').ok_or("Missing target")?;
        let selections = self.selections.lock().map_err(|e| e.to_string())?;
        let item = selections
            .iter()
            .flatten()
            .find(|s| s.token == token)
            .ok_or("Expired selection")?;
        // A copied selection can be reused, but all original items must still exist.
        for path in item.paths.split('\0') {
            self.current_view(path)?;
        }
        let (operation, prefix) = if request.operation == "extract-selection" {
            (
                if item.cut {
                    "cut-export"
                } else {
                    "drop-export"
                },
                target,
            )
        } else {
            let mut fields = target.splitn(3, '\0');
            let host = fields.next().ok_or("Missing host")?;
            let drive = fields.next().ok_or("Missing destination")?;
            let folder = fields.next().ok_or("Missing folder")?;
            if drive == request.drive && host == std::process::id().to_string() {
                self.current_view(folder)?;
                (if item.cut { "same-move" } else { "same-copy" }, folder)
            } else {
                // Carry this paste's reservation, not the reusable clipboard token.
                let (_, handoff) = folder.split_once('\0').ok_or("Missing reservation")?;
                if handoff.len() != 32 || !handoff.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return Err("Invalid reservation".into());
                }
                (if item.cut { "cut-tape" } else { "drop-tape" }, target)
            }
        };
        request.operation = operation.into();
        request.path = format!("{prefix}\0{}", item.paths);
        if request.path.len() > ltfs_shell_api::MAX_MESSAGE {
            return Err("Selection too large".into());
        }
        Ok(())
    }
}

unsafe extern "system" fn query(
    context: *mut c_void,
    input: *const u8,
    input_len: u32,
    output: *mut u8,
    capacity: u32,
    written: *mut u32,
) -> i32 {
    let result = (|| {
        // SAFETY: the IPC DLL holds its removal barrier while this owned mount is borrowed.
        let mount = unsafe { &*(context as *const Mount) };
        let input = unsafe { std::slice::from_raw_parts(input, input_len as usize) };
        let mut request = ltfs_shell_api::decode_request(input)?;
        let bytes = if request.operation == "list" {
            let changed = mount.current_view(&request.path)?;
            if let Some(view) = changed {
                view.page(&request)?
            } else {
                let (items, next) = mount.store.shell_page(
                    mount.root,
                    &request.path,
                    request.cursor,
                    request.include_files,
                )?;
                let entries: Vec<_> = items
                    .into_iter()
                    .map(|item| ltfs_shell_api::Entry {
                        path: format!("{}/{}", request.path, item.uid),
                        name: item.name,
                        directory: item.directory,
                        size: item.size,
                        times: [item.modified, item.created, item.accessed]
                            .map(|time| time.as_deref().and_then(file_time).unwrap_or_default()),
                    })
                    .collect();
                ltfs_shell_api::encode_page(&ltfs_shell_api::PageData { entries, next })?
            }
        } else if request.operation == "hashes" {
            mount.hashes(&request)?
        } else if request.operation == "captions" {
            // Read-only labels do not authorize a transfer or change the busy state.
            mount.menu.clone()
        } else if request.operation == "online" && mount.can_transfer {
            ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?
        } else {
            if !mount.can_transfer {
                return Err("Index-only mount".into());
            }
            // Admission and handoff are atomic even across different Explorer processes.
            let mut op = mount.operation.lock().map_err(|e| e.to_string())?;
            op.expire_handoff();
            if op.busy || op.pending.is_some() {
                return Err("Writer is busy".into());
            }
            // While a manifest is being built, only its response can enter this Writer.
            if let Some((token, _)) = &op.waiting {
                if request.operation == "release" && token == &request.path {
                    op.waiting = None;
                } else if request.operation == "drop-offer"
                    && request.path.starts_with(&format!("{token}\0"))
                {
                    request.path.drain(..=token.len());
                    op.waiting = None;
                } else {
                    return Err("Waiting for a tape manifest".into());
                }
            } else if matches!(request.operation.as_str(), "drop-offer" | "release") {
                return Err("No matching handoff".into());
            }
            // Check the actual destination again after DragEnter, before accepting a command.
            let mut paths = request.path.split('\0');
            match request.operation.as_str() {
                "select-copy" | "select-cut" | "select-drag" | "export" | "delete" => {
                    for path in paths {
                        mount.current_view(path)?;
                    }
                }
                "menu" | "can-drop" | "import" | "rename" | "newfolder" | "move-files"
                | "drop-files" | "drop-offer" => {
                    mount.current_view(paths.next().unwrap_or_default())?;
                }
                _ => {}
            }

            match request.operation.as_str() {
                "reserve"
                    if request.path.len() == 32
                        && request.path.bytes().all(|c| c.is_ascii_hexdigit()) =>
                {
                    op.waiting = Some((request.path, std::time::Instant::now()));
                    ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?
                }
                "release" => ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?,
                // Hover validates only the ticket. Route checks all selected paths once at drop.
                "can-drag" => {
                    let selections = mount.selections.lock().map_err(|e| e.to_string())?;
                    if !selections.iter().flatten().any(|s| s.token == request.path) {
                        return Err("Expired selection".into());
                    }
                    ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?
                }
                "menu" => mount.menu.clone(),
                "can-drop" => ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?,
                "select-copy" | "select-cut" | "select-drag" => mount.select(request)?,
                "paste-selection" | "extract-selection" | "export" | "import" | "delete" | "rename"
                | "newfolder" | "move-files" | "drop-files" | "drop-offer" => {
                    if matches!(
                        request.operation.as_str(),
                        "paste-selection" | "extract-selection"
                    ) {
                        mount.route(&mut request)?;
                    }
                    op.pending = Some(request);
                    ltfs_shell_api::encode_page(&ltfs_shell_api::PageData::default())?
                }
                _ => return Err("Unsupported operation".into()),
            }
        };
        // SAFETY: the IPC caller owns these disjoint output buffers and checks the response bound.
        if bytes.len() > capacity as usize {
            return Err("Directory response too large".into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
            written.write(bytes.len() as u32);
        }
        Ok::<_, String>(())
    })();
    status(result)
}

/// Mount an independent native index view; no managed provider callback is retained.
/// # Safety
/// Strings and store must be valid for the call; store is a live lsc_store_open handle.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_mount_ex(
    drive: *const u8,
    drive_len: u32,
    label: *const u8,
    label_len: u32,
    store: *const ltfscopy_schema::StoreContext,
    root: i64,
    can_transfer: u32,
) -> i32 {
    if store.is_null() || root < 0 {
        return -1;
    }
    let result = (|| {
        // SAFETY: the GUI owns the store during this synchronous snapshot operation.
        let drive = unsafe { text(drive, drive_len)? };
        // Older clients send just a display name. Keep menu metadata out of the mount name.
        let mut fields = unsafe { text(label, label_len)? }.split('\0');
        let label = fields.next().unwrap_or_default();
        let mut menu = ltfs_shell_api::PageData::default();
        for field in fields {
            if let Some((verb, caption)) = field.split_once('=') {
                menu.entries.push(ltfs_shell_api::Entry {
                    path: verb.into(),
                    name: caption.into(),
                    ..Default::default()
                });
            }
        }

        // Encode once per Writer so opening a menu never calls into the UI thread.
        let snapshot = unsafe { &*store }.shell_snapshot()?;
        let mount = std::sync::Arc::new(Mount {
            can_transfer: can_transfer == 1,
            menu: ltfs_shell_api::encode_page(&menu)?,
            store: snapshot,
            root,
            selections: Default::default(),
            changed: Default::default(),
            operation: Default::default(),
        });
        let mut mounts = MOUNTS.lock().map_err(|e| e.to_string())?;
        if mounts.contains_key(drive) {
            return Err("Already mounted".into());
        }
        let ipc = Ipc::load()?;
        let context = std::sync::Arc::as_ptr(&mount) as *mut c_void;
        let status = unsafe { ipc.publish(drive, label, query, context) };
        if status != 0 {
            return Err(format!("IPC publish failed: {}", ipc.last_error()));
        }
        mounts.insert(drive.into(), mount);
        notify();
        Ok::<_, String>(())
    })();
    status(result)
}

/// Pop only explicit transfer commands; normal metadata never crosses back into VB.
/// # Safety
/// All buffers must be valid, writable outputs must not overlap inputs.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_next_command(
    drive: *const u8,
    drive_len: u32,
    output: *mut u8,
    capacity: u32,
    written: *mut u32,
    operation: *mut u32,
) -> i32 {
    if output.is_null() || written.is_null() || operation.is_null() {
        return -1;
    }
    let result = (|| {
        // SAFETY: GUI owns these borrowed input/output buffers for the duration of the call.
        let drive = unsafe { text(drive, drive_len)? };
        let mounts = MOUNTS.lock().map_err(|e| e.to_string())?;
        let mount = mounts.get(drive).ok_or("Not mounted")?;
        let mut op = mount.operation.lock().map_err(|e| e.to_string())?;
        unsafe {
            written.write(0);
            operation.write(0);
        }
        if op.busy {
            return Ok(());
        }
        if let Some(request) = op.pending.as_ref() {
            let bytes = request.path.as_bytes();
            if bytes.len() > capacity as usize {
                // Retain the whole command for the Writer's resized buffer.
                unsafe { written.write(bytes.len() as u32) };
                return Err("Buffer too small".into());
            }
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
                written.write(bytes.len() as u32);
                operation.write(match request.operation.as_str() {
                    "export" => 1,
                    "import" => 2,
                    "delete" => 15,
                    "rename" => 16,
                    "newfolder" => 17,
                    "move-files" => 10,
                    "same-copy" => 11,
                    "same-move" => 12,
                    "cut-tape" => 13,
                    "cut-export" => 14,
                    "drop-files" => 6,
                    "drop-tape" => 7,
                    "drop-offer" => 8,
                    "drop-export" => 9,
                    _ => return Err("Unsupported transfer".into()),
                });
            }
            op.pending = None;
            op.busy = true;
        }
        Ok::<_, String>(())
    })();
    status(result)
}

/// Remove the IPC provider before releasing the native index view.
/// # Safety
/// drive must point to length readable UTF-8 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_unmount(drive: *const u8, length: u32) -> i32 {
    let result = (|| {
        let drive = unsafe { text(drive, length)? };
        let mut mounts = MOUNTS.lock().map_err(|e| e.to_string())?;
        let status = Ipc::load()?.remove(drive);
        if status != 0 {
            return Err("IPC removal failed".into());
        }
        mounts.remove(drive);
        notify();
        Ok::<_, String>(())
    })();
    status(result)
}

/// Route a mounted Writer's paste to the original selection without scanning its marker.
/// Returns 1 for a routed selection, 0 for a local path and -1 for rejection.
/// # Safety
/// The caller pins the UTF-8 drive, folder and source path for this call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_paste_selection(buffer: *const u8, length: u32) -> i32 {
    // SAFETY: the caller supplies one pinned buffer with three NUL-separated fields.
    let Ok(value) = (unsafe { text(buffer, length) }) else {
        return -1;
    };
    let mut fields = value.splitn(3, '\0');
    let (Some(drive), Some(folder), Some(source)) = (fields.next(), fields.next(), fields.next())
    else {
        return -1;
    };

    // The destination is always the current Writer process, never supplied by the source.
    let destination = ltfs_shell_api::Location {
        host: std::process::id().to_string(),
        drive: drive.into(),
        path: folder.into(),
    };
    ltfs_shell_folder::paste_selection(&destination, Path::new(source))
        .map(i32::from)
        .unwrap_or(-1)
}

/// Route the source Writer's DirectCopy offer to the exact drop target.
/// # Safety
/// The buffer must contain length bytes of readable UTF-8 for this call.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn ltsh_drop_offer(buffer: *const u8, length: u32) -> i32 {
    // SAFETY: the caller pins the bounded payload for this synchronous call.
    let result = (|| {
        let value = unsafe { text(buffer, length)? };
        let mut parts = value.splitn(3, '\0');
        let host = parts.next().ok_or("Missing host")?;
        let drive = parts.next().ok_or("Missing mount")?.to_owned();
        let path = parts.next().ok_or("Missing destination")?.to_owned();
        send_offer(host, drive, path)
    })();
    status(result)
}

fn send_offer(host: &str, drive: String, path: String) -> Result<(), String> {
    let operation = if path.contains('\0') {
        "drop-offer"
    } else {
        "release"
    }.into();
    Ipc::load()?.request(
        host,
        &ltfs_shell_api::Request {
            drive,
            path,
            operation,
            cursor: None,
            include_files: true,
        },
    )?;
    Ok(())
}
