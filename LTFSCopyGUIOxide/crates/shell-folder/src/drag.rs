//! Explorer passes identities during a drag. Only a completed copy drop queues a transfer.
use crate::{items, lock};
use ltfs_shell_api::{Ipc, Location, Request};
use std::{ffi::c_void, sync::Mutex};
use windows::{
    Win32::{
        Foundation::{E_POINTER, POINTL},
        System::{
            Com::{
                CoCreateGuid, CoTaskMemFree, DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM,
                TYMED_HGLOBAL,
            },
            Ole::{
                CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget,
                IDropTarget_Impl, ReleaseStgMedium,
            },
            SystemServices::{MK_LBUTTON, MK_MBUTTON, MK_RBUTTON, MODIFIERKEYS_FLAGS},
        },
        UI::Shell::{
            DragQueryFileW, HDROP, IShellItemArray, SHCreateShellItemArrayFromDataObject,
            SIGDN_FILESYSPATH,
        },
    },
    core::{Interface, Ref, Result, implement},
};

pub(crate) enum Intent {
    Paste,
    Copy,
    Cut,
    Tape(Location, String),
}

impl Intent {
    // A busy source or a replaced ticket invalidates this gesture, even if it later becomes idle.
    fn source_available(&self) -> bool {
        match self {
            Self::Tape(source, token) => submit(source, "can-drag", token.clone()).is_ok(),
            _ => true,
        }
    }
}

#[implement(IDropTarget)]
struct Target {
    location: Location,
    intent: Mutex<Option<Intent>>,
}

pub fn target(location: &Location, output: *mut *mut c_void) -> Result<()> {
    let target: IDropTarget = Target {
        location: location.clone(),
        intent: Mutex::new(None),
    }.into();
    // SAFETY: the folder verified the requested interface and output pointer.
    unsafe { target.query(&IDropTarget::IID, output).ok() }
}

pub fn submit(location: &Location, operation: &str, path: String) -> Result<()> {
    let request = Request {
        drive: location.drive.clone(),
        operation: operation.into(),
        path,
        cursor: None,
        include_files: true,
    };
    Ipc::load()
        .and_then(|ipc| ipc.request(&location.host, &request))
        .map_err(|_| items::error())?;
    Ok(())
}

// A filesystem selection can arrive as a native file list without Shell item IDs.
// Keep its storage medium alive while DragQueryFileW reads individual paths.
struct FileDrop(STGMEDIUM);
impl Drop for FileDrop {
    fn drop(&mut self) {
        unsafe { ReleaseStgMedium(&mut self.0) };
    }
}

enum Selection {
    Files(FileDrop),
    Items(IShellItemArray),
}

impl Selection {
    fn count(&self) -> Result<u32> {
        // SAFETY: selection() checked the medium type and owns it for this call.
        unsafe {
            match self {
                Self::Files(drop) => Ok(DragQueryFileW(HDROP(drop.0.u.hGlobal.0), u32::MAX, None)),
                Self::Items(array) => array.GetCount(),
            }
        }
    }

    fn path(&self, index: u32) -> Result<String> {
        let drop = match self {
            Self::Items(array) => return file_path(&unsafe { array.GetItemAt(index)? }),
            Self::Files(drop) => unsafe { HDROP(drop.0.u.hGlobal.0) },
        };
        // Ask for the full UTF-16 length so long paths are never silently truncated.
        let len = unsafe { DragQueryFileW(drop, index, None) };
        if len == 0 || len > 32767 {
            return Err(items::error());
        }
        let mut name = vec![0u16; len as usize + 1];
        if unsafe { DragQueryFileW(drop, index, Some(&mut name)) } != len {
            return Err(items::error());
        }
        String::from_utf16(&name[..len as usize]).map_err(|_| items::error())
    }
}

fn selection(data: &IDataObject) -> Result<Selection> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };

    // The Shell item array remains the fallback for sources without CF_HDROP.
    if let Ok(medium) = unsafe { data.GetData(&format) } {
        let drop = FileDrop(medium);
        if drop.0.tymed == TYMED_HGLOBAL.0 as u32 && !unsafe { drop.0.u.hGlobal.0 }.is_null() {
            return Ok(Selection::Files(drop));
        }
    }
    unsafe { SHCreateShellItemArrayFromDataObject(data) }.map(Selection::Items)
}

fn file_path(item: &windows::Win32::UI::Shell::IShellItem) -> Result<String> {
    // The Shell allocates each string separately.
    let value = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH)? };
    let text = unsafe { value.to_string() };
    unsafe { CoTaskMemFree(Some(value.0.cast())) };
    Ok(text?)
}

// Explorer and the mounted Writer use the same selection and reservation protocol.
fn send_selection(destination: &Location, source: Location, token: &str) -> Result<()> {
    let payload = format!(
        "{token}\0{}\0{}\0{}",
        destination.host, destination.drive, destination.path
    );
    // The clipboard selection may outlive many independent handoffs.
    if source.drive == destination.drive && source.host == destination.host {
        return submit(&source, "paste-selection", payload);
    }
    let handoff = format!("{:032x}", unsafe { CoCreateGuid()? }.to_u128());
    submit(destination, "reserve", handoff.clone())?;
    let result = submit(&source, "paste-selection", format!("{payload}\0{handoff}"));
    if result.is_err() {
        let _ = submit(destination, "release", handoff);
    }
    result
}

/// A Writer window may receive the marker via CF_HDROP instead of IDropTarget.
/// Ordinary local paths stay on the existing file import path.
pub fn paste_selection(destination: &Location, path: &std::path::Path) -> Result<bool> {
    let Some((source, token)) = crate::transfer::ticket(path) else {
        return Ok(false);
    };
    if !available(destination) {
        return Err(items::error());
    }
    send_selection(destination, source, &token)?;
    Ok(true)
}

pub(crate) fn enqueue(destination: &Location, data: &IDataObject, intent: Intent) -> Result<()> {
    if !available(destination) {
        return Err(items::error());
    }
    let array = selection(data)?;
    let count = array.count()?;
    let mut files = vec![destination.path.clone()];
    for index in 0..count {
        let name = array.path(index)?;
        if let Some((source, token)) = crate::transfer::ticket(std::path::Path::new(&name)) {
            // A paste resolves its ticket now. A drag must still carry the original selection.
            let matches = match &intent {
                Intent::Paste => true,
                Intent::Tape(start, id) => {
                    start.host == source.host && start.drive == source.drive && *id == token
                }
                _ => false,
            };
            if count != 1 || !matches {
                return Err(items::error());
            }
            return send_selection(destination, source, &token);
        }
        files.push(name);
    }
    // Never fall back to a local import when the source tape disappears.
    if count == 0 || matches!(intent, Intent::Tape(..)) {
        return Err(items::error());
    }
    let cut =
        matches!(intent, Intent::Paste | Intent::Cut) && crate::transfer::preferred_move(data);
    submit(
        destination,
        if cut { "move-files" } else { "drop-files" },
        files.join("\0"),
    )
}

pub fn available(location: &Location) -> bool {
    !location.host.is_empty() && submit(location, "can-drop", location.path.clone()).is_ok()
}

impl Target_Impl {
    fn effect(&self, effect: *mut DROPEFFECT) -> Result<()> {
        if effect.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: OLE supplies a writable effect mask. Never ask the source to delete data.
        unsafe {
            *effect = if lock(&self.intent).is_some() && effect.read().0 & DROPEFFECT_COPY.0 != 0 {
                DROPEFFECT_COPY
            } else {
                DROPEFFECT_NONE
            };
        }
        Ok(())
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        keys: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        // A clipboard paste may enter through IDropTarget. A physical drag defaults
        // to copy even if its source advertises a preferred move on the same volume.
        let intent = data.as_ref().and_then(|object| {
            if !available(&self.location) {
                return None;
            }
            let array = selection(object).ok()?;
            let count = array.count().ok()?;
            if count == 0 {
                return None;
            }

            // A tape selection, even a mixed batch, has one opaque marker.
            if count == 1 {
                let name = array.path(0).ok()?;
                if let Some((source, token)) = crate::transfer::ticket(std::path::Path::new(&name))
                {
                    return Some(Intent::Tape(source, token));
                }
            }
            let mouse = MK_LBUTTON | MK_MBUTTON | MK_RBUTTON;
            let cut = keys.0 & mouse.0 == 0 && crate::transfer::preferred_move(object);
            Some(if cut { Intent::Cut } else { Intent::Copy })
        });
        *lock(&self.intent) = intent.filter(Intent::source_available);
        self.effect(effect)
    }
    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, _: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // A rejected gesture stays rejected even if the Writer finishes before button-up.
        lock(&self.intent)
            .take_if(|intent| !available(&self.location) || !intent.source_available());
        self.effect(effect)
    }
    fn DragLeave(&self) -> Result<()> {
        lock(&self.intent).take();
        Ok(())
    }
    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.effect(effect)?;
        let intent = lock(&self.intent).take();
        // Return COPY even for a cut: only the Writer may delete after committing the index.
        if unsafe { *effect } == DROPEFFECT_COPY {
            unsafe { *effect = DROPEFFECT_NONE };
            enqueue(&self.location, data.ok()?, intent.ok_or_else(items::error)?)?;
            unsafe { *effect = DROPEFFECT_COPY };
        }
        Ok(())
    }
}

// Right-drag commands receive the actual filesystem destination without opening a stream.
use windows::{
    Win32::{
        Foundation::{E_NOTIMPL, S_OK},
        System::Registry::HKEY,
        UI::{
            Shell::{
                CMF_DEFAULTONLY, CMINVOKECOMMANDINFO, Common::ITEMIDLIST, IContextMenu,
                IContextMenu_Impl, ICopyHookW, IShellExtInit, IShellExtInit_Impl,
                SHGetNameFromIDList,
            },
            WindowsAndMessaging::{HMENU, InsertMenuW, MF_BYPOSITION, MF_STRING},
        },
    },
    core::{GUID, HRESULT, PSTR},
};

pub const EXTRACT: GUID = GUID::from_u128(0x75842941_76bb_4fe7_b780_a7d14a7ff5c0);
#[implement(IShellExtInit, IContextMenu, ICopyHookW)]
#[derive(Default)]
pub struct Extract {
    request: Mutex<Option<(Location, String)>>,
}

impl IShellExtInit_Impl for Extract_Impl {
    fn Initialize(&self, folder: *const ITEMIDLIST, data: Ref<IDataObject>, _: HKEY) -> Result<()> {
        lock(&self.request).take();
        if folder.is_null() {
            return Err(E_POINTER.into());
        }
        let array = selection(data.ok()?)?;
        // Only a single opaque ticket represents a tape selection.
        if array.count()? != 1 {
            return Err(items::error());
        }
        let path = array.path(0)?;
        let (source, token) =
            crate::transfer::ticket(std::path::Path::new(&path)).ok_or_else(items::error)?;
        let value = unsafe { SHGetNameFromIDList(folder, SIGDN_FILESYSPATH)? };
        let name = unsafe { value.to_string() };
        unsafe { CoTaskMemFree(Some(value.0.cast())) };
        submit(&source, "can-drop", String::new())?;
        *lock(&self.request) = Some((source, format!("{token}\0{}", name?)));
        Ok(())
    }
}

impl IContextMenu_Impl for Extract_Impl {
    fn QueryContextMenu(
        &self,
        menu: HMENU,
        index: u32,
        first: u32,
        last: u32,
        flags: u32,
    ) -> HRESULT {
        if first > last || flags & CMF_DEFAULTONLY != 0 {
            return S_OK;
        }
        // Right-drag captions belong to the source Writer, even over a local folder.
        let source = lock(&self.request)
            .as_ref()
            .map(|(source, _)| source.clone());
        let Some(source) = source else {
            return S_OK;
        };
        let Some(labels) = crate::ui::menu_labels(&source) else {
            return S_OK;
        };
        let label = crate::ui::menu_label(&labels, "extracthere", "Extract here");

        // SAFETY: the menu belongs to Shell and the verb uses one allocated command ID.
        match unsafe {
            InsertMenuW(
                menu,
                index,
                MF_BYPOSITION | MF_STRING,
                first as usize,
                &label,
            )
        } {
            Ok(()) => HRESULT(1),
            Err(error) => error.code(),
        }
    }
    fn InvokeCommand(&self, command: *const CMINVOKECOMMANDINFO) -> Result<()> {
        // SAFETY: accept only the numbered command inserted for this right-drop.
        if command.is_null() || !unsafe { (*command).lpVerb.is_null() } {
            return Err(E_NOTIMPL.into());
        }
        let (source, payload) = lock(&self.request).take().ok_or_else(items::error)?;
        submit(&source, "extract-selection", payload)
    }
    fn GetCommandString(&self, _: usize, _: u32, _: *const u32, _: PSTR, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}
