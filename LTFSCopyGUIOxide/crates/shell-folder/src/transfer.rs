//! A Shell directory represents a selection, never the files on the tape.
use crate::{drag, items};
use ltfs_shell_api::{Ipc, Location, Request};
use std::path::{Path, PathBuf};
use windows::{
    Win32::{
        Foundation::HWND,
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
            DataExchange::RegisterClipboardFormatW,
            Memory::{GlobalLock, GlobalSize, GlobalUnlock},
            Ole::{DROPEFFECT_MOVE, OleGetClipboard, OleSetClipboard, ReleaseStgMedium},
        },
        UI::{
            Shell::{
                BHID_DataObject, FO_COPY, FO_MOVE, ICopyHookW_Impl, IShellItem,
                SHCreateItemFromParsingName,
            },
            WindowsAndMessaging::{IDNO, IDYES},
        },
    },
    core::{HSTRING, PCWSTR, Result, w},
};

// Only accept a Writer-issued token in the private transfer directory.
pub fn ticket(path: &Path) -> Option<(Location, String)> {
    let name = path.file_name()?.to_str()?;
    let mut parts = name.strip_prefix("LTFS-")?.split('-');
    let host = parts.next()?.parse::<u32>().ok()?.to_string();
    let drive = parts.next()?;
    let token = parts.next()?;
    if parts.next().is_some()
        || [drive, token]
            .iter()
            .any(|p| p.len() != 32 || !p.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return None;
    }
    if path.parent()? != ltfs_shell_api::transfer_root() {
        return None;
    }
    Some((
        Location {
            host,
            drive: drive.into(),
            path: String::new(),
        },
        token.into(),
    ))
}

pub fn data(location: &Location, paths: String, operation: &str) -> Result<IDataObject> {
    let request = Request {
        drive: location.drive.clone(),
        operation: operation.into(),
        path: paths,
        cursor: None,
        include_files: true,
    };
    let page = Ipc::load()
        .and_then(|ipc| ipc.request(&location.host, &request))
        .map_err(|_| items::error())?;
    let path = PathBuf::from(
        page.data()
            .entries
            .first()
            .ok_or_else(items::error)?
            .path
            .as_str(),
    );
    let (source, _) = ticket(&path).ok_or_else(items::error)?;
    if source.drive != location.drive || source.host != location.host {
        return Err(items::error());
    }

    // Let the Shell supply its normal formats for the empty marker only.
    let name = HSTRING::from(path.as_os_str());
    let item: IShellItem = unsafe { SHCreateItemFromParsingName(&name, None)? };
    unsafe { item.BindToHandler(None, &BHID_DataObject) }
}

pub fn copy(location: &Location, paths: String, cut: bool) -> Result<()> {
    let object = data(
        location,
        paths,
        if cut { "select-cut" } else { "select-copy" },
    )?;
    // Only the Writer knows the cut intent. Shell must never remove the marker on success.
    unsafe { OleSetClipboard(&object) }
}

pub fn paste(location: &Location) -> Result<()> {
    // Capture the object before queueing, not when the destination Writer becomes idle.
    let object = unsafe { OleGetClipboard()? };
    drag::enqueue(location, &object, drag::Intent::Paste)
}

pub(crate) fn preferred_move(object: &IDataObject) -> bool {
    let format = FORMATETC {
        cfFormat: unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) } as u16,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // Only an explicit move is a cut. Unknown/preferred copy or link defaults to copy.
    let Ok(mut medium) = (unsafe { object.GetData(&format) }) else {
        return false;
    };
    let mut cut = false;
    unsafe {
        if medium.tymed == TYMED_HGLOBAL.0 as u32 {
            let handle = medium.u.hGlobal;
            if GlobalSize(handle) >= 4 {
                let ptr = GlobalLock(handle);
                if !ptr.is_null() {
                    cut = ptr.cast::<u32>().read_unaligned() == DROPEFFECT_MOVE.0;
                    let _ = GlobalUnlock(handle);
                }
            }
        }
        ReleaseStgMedium(&mut medium);
    }
    cut
}

// All three interfaces must be reachable even when Explorer requests IUnknown first.
impl ICopyHookW_Impl for drag::Extract_Impl {
    fn CopyCallback(
        &self,
        _: HWND,
        op: u32,
        _: u32,
        src: &PCWSTR,
        _: u32,
        dest: &PCWSTR,
        _: u32,
    ) -> u32 {
        if !matches!(op, FO_COPY | FO_MOVE) || src.is_null() || dest.is_null() {
            return IDYES.0 as u32;
        }
        // All unrelated directory operations pass through without IPC or file access.
        let Ok(source) = (unsafe { src.to_string() }) else {
            return IDYES.0 as u32;
        };
        let source = Path::new(&source);
        let Some((location, token)) = ticket(source) else {
            return IDYES.0 as u32;
        };

        // The callback supplies either the destination directory or the full new path.
        if let Ok(target) = unsafe { dest.to_string() } {
            let path = Path::new(&target);
            let folder = if path.file_name() == source.file_name() {
                path.parent()
            } else {
                Some(path)
            };
            if let Some(folder) = folder.filter(|p| p.is_absolute()) {
                let _ = drag::submit(
                    &location,
                    "extract-selection",
                    format!("{token}\0{}", folder.display()),
                );
            }
        }
        IDNO.0 as u32
    }
}
