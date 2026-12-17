//! Owned metadata PIDLs; parsing never resolves a Windows filesystem path.
use crate::lock;
use ltfs_shell_api::{Entry, Location, MAGIC};
use std::{ptr, sync::Mutex};
use windows::{
    Win32::{
        Foundation::{E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, S_FALSE, S_OK},
        System::Com::CoTaskMemAlloc,
        UI::Shell::{
            Common::{ITEMIDLIST, STRRET, STRRET_0},
            IEnumIDList, IEnumIDList_Impl,
        },
    },
    core::{HRESULT, OutRef, PWSTR, implement},
};

// A Shell-allocated absolute PIDL is immutable and contains no COM interfaces.
#[derive(Default)]
pub(crate) struct Pidl(*mut ITEMIDLIST);

// SAFETY: only owned clones/combinations are stored. Readers share immutable bytes,
// and the task allocator permits the final owner to free them on any thread.
unsafe impl Send for Pidl {}
unsafe impl Sync for Pidl {}

impl Pidl {
    // SAFETY: the caller transfers an ILClone/ILCombine allocation or null.
    pub(crate) unsafe fn from_raw(ptr: *mut ITEMIDLIST) -> Self {
        Self(ptr)
    }

    pub(crate) fn into_raw(mut self) -> *mut ITEMIDLIST {
        std::mem::replace(&mut self.0, ptr::null_mut())
    }

    // Combine owned lists without leaking partial paths on a cancelled search.
    pub(crate) fn append(&self, child: &Child) -> windows::core::Result<Self> {
        let next = unsafe { Self::from_raw(allocate(child)?) };
        if self.0.is_null() {
            return Ok(next);
        }
        let combined = unsafe { windows::Win32::UI::Shell::ILCombine(Some(self.0), Some(next.0)) };
        if combined.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        Ok(unsafe { Self::from_raw(combined) })
    }

    // Only an exclusively owned, terminated copy may be shortened in place.
    pub(crate) fn remove_last(&mut self) -> windows::core::Result<()> {
        if self.0.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        if !unsafe { windows::Win32::UI::Shell::ILRemoveLastID(Some(self.0)) }.as_bool() {
            return Err(error());
        }
        Ok(())
    }

    pub(crate) fn as_ptr(&self) -> *const ITEMIDLIST {
        self.0
    }
}

impl Drop for Pidl {
    fn drop(&mut self) {
        // SAFETY: this is the sole owner, and CoTaskMemFree accepts null.
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(self.0.cast())) };
    }
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub struct Child {
    pub entry: Entry,
    pub location: Location,
}

pub fn error() -> windows::core::Error {
    E_INVALIDARG.into()
}

pub fn allocate(child: &Child) -> windows::core::Result<*mut ITEMIDLIST> {
    let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(child).map_err(|_| error())?;
    let size = u16::try_from(bytes.len() + MAGIC.len() + 2).map_err(|_| error())?;
    // SAFETY: COM task allocation owns size bytes plus the terminal SHITEMID.
    let memory = unsafe { CoTaskMemAlloc(usize::from(size) + 2) } as *mut u8;
    if memory.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    unsafe {
        ptr::write_unaligned(memory.cast::<u16>(), size);
        ptr::copy_nonoverlapping(bytes.as_ptr(), memory.add(2), bytes.len());
        memory.add(2 + bytes.len()).cast::<[u8; 4]>().write(*MAGIC);
        ptr::write_unaligned(memory.add(usize::from(size)).cast::<u16>(), 0);
    }
    Ok(memory.cast())
}

/// Advance past one decoded child, leaving the terminator in place.
/// # Safety
/// The caller supplies a decoded component of a terminated PIDL.
pub unsafe fn next_id(pidl: *const ITEMIDLIST) -> *const ITEMIDLIST {
    // SAFETY: the component length includes the unaligned size word.
    let size = unsafe { ptr::read_unaligned(pidl.cast::<u16>()) };
    unsafe { pidl.cast::<u8>().add(size as usize).cast() }
}

// SAFETY: callers must pass a valid, terminated COM PIDL for this namespace.
pub unsafe fn decode(pidl: *const ITEMIDLIST) -> windows::core::Result<Child> {
    if pidl.is_null() {
        return Err(E_POINTER.into());
    }
    let size = unsafe { ptr::read_unaligned(pidl.cast::<u16>()) } as usize;
    if size < 2 {
        return Err(error());
    }
    let bytes = unsafe { std::slice::from_raw_parts(pidl.cast::<u8>().add(2), size - 2) };
    // Explorer can retain a PIDL across an extension upgrade.
    let bytes = bytes.strip_suffix(MAGIC).ok_or_else(error)?;
    rkyv::from_bytes::<Child, rkyv::rancor::Error>(bytes).map_err(|_| error())
}

// SAFETY: search results may supply a complete relative chain, not just a child.
pub unsafe fn last(pidl: *const ITEMIDLIST) -> windows::core::Result<Child> {
    if pidl.is_null() {
        return Err(E_POINTER.into());
    }
    unsafe { decode(windows::Win32::UI::Shell::ILFindLastID(pidl)) }
}

pub fn string(value: &str) -> windows::core::Result<STRRET> {
    let text: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    // SAFETY: allocate a terminated UTF-16 string; Shell takes ownership of STRRET_WSTR.
    let output = unsafe { CoTaskMemAlloc(text.len() * 2) } as *mut u16;
    if output.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    unsafe {
        ptr::copy_nonoverlapping(text.as_ptr(), output, text.len());
    }
    Ok(STRRET {
        uType: 0,
        Anonymous: STRRET_0 {
            pOleStr: PWSTR(output),
        },
    })
}

#[derive(Default, Clone)]
pub struct EnumState {
    notification_root: Option<Vec<u8>>,
    page: Vec<Child>,
    position: usize,
    cursor: Option<[i64; 5]>,
    finished: bool,
}
impl EnumState {
    pub(crate) fn with_root(notification_root: Option<Vec<u8>>) -> Self {
        Self {
            notification_root,
            ..Default::default()
        }
    }
    pub fn next(
        &mut self,
        location: &Location,
        flags: u32,
    ) -> windows::core::Result<Option<Child>> {
        loop {
            if let Some(child) = self.page.get(self.position) {
                self.position += 1;
                let wanted = if child.entry.directory { 0x20 } else { 0x40 };
                if flags & wanted != 0 {
                    return Ok(Some(child.clone()));
                }
                continue;
            }
            if self.finished {
                return Ok(None);
            }
            let request = ltfs_shell_api::Request {
                drive: location.drive.clone(),
                path: location.path.clone(),
                operation: "list".into(),
                cursor: self.cursor,
                include_files: flags & 0x40 != 0,
            };
            self.page.clear();
            self.position = 0;

            // Root discovery is small. Native index pages are fetched only when Next consumes them.
            if location.host.is_empty() {
                for (host, page) in ltfs_shell_api::hosts() {
                    if !page.data().entries.is_empty()
                        && let Some(root) = &self.notification_root
                    {
                        crate::watch::host(&host, root);
                    }
                    for item in page.data().entries.iter() {
                        let entry = rkyv::deserialize::<Entry, rkyv::rancor::Error>(item)
                            .map_err(|_| error())?;
                        self.page.push(Child {
                            location: Location {
                                host: host.clone(),
                                drive: entry.path.clone(),
                                path: String::new(),
                            },
                            entry,
                        });
                    }
                }
                // Assign repeatable names across hosts, including labels already ending in (2).
                self.page
                    .sort_by(|a, b| a.location.drive.cmp(&b.location.drive));
                let mut names = std::collections::HashSet::new();
                for child in &mut self.page {
                    let base = &child.entry.name;
                    if names.insert(base.to_lowercase()) {
                        continue;
                    }

                    // ParseDisplayName must resolve each visible label to just one mount.
                    for number in 2.. {
                        let label = format!("{base} ({number})");
                        if names.insert(label.to_lowercase()) {
                            child.entry.name = label;
                            break;
                        }
                    }
                }
                self.finished = true;
            } else {
                let page = match ltfs_shell_api::Ipc::load()
                    .and_then(|ipc| ipc.request(&location.host, &request))
                {
                    Ok(page) => page,
                    Err(_) => {
                        self.finished = true;
                        return Ok(None);
                    }
                };
                let data = page.data();
                for item in data.entries.iter() {
                    let entry =
                        rkyv::deserialize::<Entry, rkyv::rancor::Error>(item).map_err(|_| error())?;
                    self.page.push(Child {
                        location: Location {
                            path: entry.path.clone(),
                            ..location.clone()
                        },
                        entry,
                    });
                }
                let previous_cursor = self.cursor;
                self.cursor = rkyv::deserialize::<Option<[i64; 5]>, rkyv::rancor::Error>(&data.next)
                    .map_err(|_| error())?;
                // A malformed provider cannot keep Explorer in an empty/non-progressing loop.
                self.finished =
                    self.cursor.is_none() || self.page.is_empty() || self.cursor == previous_cursor;
            }
        }
    }
}

// DefView can request a flat list while browsing an ordinary folder. Only
// return immediate children; a search folder binds each descendant itself.
#[implement(IEnumIDList)]
pub struct Enumeration {
    pub location: Location,
    pub flags: u32,
    pub state: Mutex<EnumState>,
}
impl IEnumIDList_Impl for Enumeration_Impl {
    fn Next(&self, count: u32, output: *mut *mut ITEMIDLIST, fetched: *mut u32) -> HRESULT {
        if output.is_null() || (count != 1 && fetched.is_null()) {
            return E_POINTER;
        }
        if !fetched.is_null() {
            unsafe {
                fetched.write(0);
            }
        }
        let mut done = 0;
        let result = (|| -> windows::core::Result<()> {
            // A batch advances a single cursor without interleaving another Next.
            let mut state = lock(&self.state);
            while done < count {
                let Some(child) = state.next(&self.location, self.flags)? else {
                    break;
                };
                let pidl = allocate(&child)?;
                // SAFETY: the caller supplies count slots, and each PIDL has a separate allocation.
                unsafe {
                    output.add(done as usize).write(pidl);
                }
                done += 1;
            }
            Ok(())
        })();

        // COM requires every output to be invalid on failure, even after partial enumeration.
        if let Err(error) = result {
            for index in 0..done as usize {
                unsafe {
                    windows::Win32::System::Com::CoTaskMemFree(Some((*output.add(index)).cast()));
                    output.add(index).write(ptr::null_mut());
                }
            }
            return error.code();
        }
        if !fetched.is_null() {
            unsafe {
                fetched.write(done);
            }
        }
        if done == count { S_OK } else { S_FALSE }
    }
    fn Skip(&self, count: u32) -> HRESULT {
        let mut state = lock(&self.state);
        for _ in 0..count {
            match state.next(&self.location, self.flags) {
                Ok(Some(_)) => {}
                Ok(None) => return S_FALSE,
                Err(e) => return e.code(),
            }
        }
        S_OK
    }
    fn Reset(&self) -> HRESULT {
        let mut state = lock(&self.state);
        *state = EnumState::with_root(state.notification_root.take());
        S_OK
    }
    fn Clone(&self, output: OutRef<IEnumIDList>) -> HRESULT {
        output
            .write(Some(Enumeration {
                location: self.location.clone(),
                flags: self.flags,
                state: Mutex::new(lock(&self.state).clone()),
            }.into()))
            .into()
    }
}
