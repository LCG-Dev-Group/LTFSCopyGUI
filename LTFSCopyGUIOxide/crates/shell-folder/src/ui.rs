//! Association icons and explicit import/export commands; no default file verb.
use crate::{
    items::{self, Child, Pidl},
    lock,
};
use ltfs_shell_api::{Entry, Ipc, Request};
use std::{ffi::c_void, path::Path, sync::Mutex};
use windows::{
    Win32::{
        Foundation::{E_NOINTERFACE, E_NOTIMPL, E_POINTER, S_OK},
        Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        System::Ole::{IObjectWithSite, IObjectWithSite_Impl},
        UI::{
            Shell::{
                CMF_DEFAULTONLY, CMF_NODEFAULT, CMINVOKECOMMANDINFO, CMINVOKECOMMANDINFOEX,
                Common::ITEMIDLIST, GIL_DONTCACHE, GIL_NOTFILENAME, IContextMenu, IContextMenu_Impl,
                IExtractIconW, IExtractIconW_Impl, ILCombine, IShellBrowser, IUnknown_QueryService,
                SBSP_ABSOLUTE, SBSP_SAMEBROWSER, SEE_MASK_UNICODE, SHFILEINFOW, SHGFI_ICON,
                SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
                SHOpenFolderAndSelectItems, SID_STopLevelBrowser,
            },
            WindowsAndMessaging::{
                HICON, HMENU, InsertMenuW, MF_BYPOSITION, MF_STRING, SetMenuDefaultItem,
            },
        },
    },
    core::{AgileReference, GUID, HRESULT, IUnknown, Interface, PCWSTR, PSTR, PWSTR, Ref, implement},
};

fn file_type(entry: &Entry) -> Vec<u16> {
    let name = if entry.directory {
        "folder".into()
    } else {
        Path::new(&entry.name)
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(|s| format!(".{s}"))
            .unwrap_or_else(|| "file".into())
    };
    name.encode_utf16().chain(Some(0)).collect()
}
pub fn icon_index(entry: &Entry) -> windows::core::Result<i32> {
    let name = file_type(entry);
    let mut info = SHFILEINFOW::default();
    // SAFETY: USEFILEATTRIBUTES forbids access to a real file; name is only a type suffix.
    let result = unsafe {
        SHGetFileInfoW(
            PCWSTR(name.as_ptr()),
            if entry.directory {
                FILE_ATTRIBUTE_DIRECTORY
            } else {
                FILE_ATTRIBUTE_NORMAL
            },
            Some(&mut info),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_USEFILEATTRIBUTES | SHGFI_SYSICONINDEX,
        )
    };
    if result == 0 {
        Err(items::error())
    } else {
        Ok(info.iIcon)
    }
}

#[implement(IExtractIconW)]
struct Icon {
    entry: Entry,
}
impl IExtractIconW_Impl for Icon_Impl {
    fn GetIconLocation(
        &self,
        _: u32,
        name: PWSTR,
        capacity: u32,
        index: *mut i32,
        flags: *mut u32,
    ) -> windows::core::Result<()> {
        if name.is_null() || capacity == 0 || index.is_null() || flags.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: no actual path is returned; Extract supplies association icons itself.
        unsafe {
            name.0.write(0);
            index.write(0);
            flags.write(GIL_NOTFILENAME | GIL_DONTCACHE);
        }
        Ok(())
    }
    fn Extract(
        &self,
        _: &PCWSTR,
        _: u32,
        large: *mut HICON,
        small: *mut HICON,
        _: u32,
    ) -> windows::core::Result<()> {
        let name = file_type(&self.entry);
        for (output, small_icon) in [(large, false), (small, true)] {
            if output.is_null() {
                continue;
            }
            let mut info = SHFILEINFOW::default();
            // SAFETY: only an extension and synthetic attributes are supplied, never a tape path.
            let result = unsafe {
                SHGetFileInfoW(
                    PCWSTR(name.as_ptr()),
                    if self.entry.directory {
                        FILE_ATTRIBUTE_DIRECTORY
                    } else {
                        FILE_ATTRIBUTE_NORMAL
                    },
                    Some(&mut info),
                    size_of::<SHFILEINFOW>() as u32,
                    SHGFI_USEFILEATTRIBUTES
                        | SHGFI_ICON
                        | if small_icon {
                            SHGFI_SMALLICON
                        } else {
                            Default::default()
                        },
                )
            };
            if result == 0 {
                return Err(items::error());
            }
            // Shell takes ownership of each extracted HICON.
            unsafe {
                output.write(info.hIcon);
            }
        }
        Ok(())
    }
}

#[implement(IContextMenu, IObjectWithSite)]
struct Menu {
    site: Mutex<Option<AgileReference<IUnknown>>>,
    target: Pidl,
    child: Child,
    background: bool,
    paths: String,
}
pub fn background(
    location: ltfs_shell_api::Location,
    output: *mut *mut c_void,
) -> windows::core::Result<()> {
    let child = Child {
        location,
        entry: Entry {
            directory: true,
            ..Default::default()
        },
    };
    let menu: IContextMenu = Menu {
        paths: child.location.path.clone(),
        child,
        background: true,
        site: Mutex::default(),
        target: Pidl::default(),
    }.into();
    // SAFETY: CreateViewObject validated the output pointer.
    unsafe { menu.query(&IContextMenu::IID, output).ok() }
}

// The mount's language may differ from Explorer's. Fetch captions and check admission together.
pub(crate) fn menu_labels(location: &ltfs_shell_api::Location) -> Option<ltfs_shell_api::Page> {
    captions(location, "menu")
}

pub(crate) fn captions(
    location: &ltfs_shell_api::Location,
    operation: &str,
) -> Option<ltfs_shell_api::Page> {
    if location.host.is_empty() {
        return None;
    }
    let request = Request {
        drive: location.drive.clone(),
        path: location.path.clone(),
        operation: operation.into(),
        cursor: None,
        include_files: false,
    };
    Ipc::load().ok()?.request(&location.host, &request).ok()
}

// Keep shortcuts separate from translations and canonical Shell verbs.
pub(crate) fn menu_label(
    page: &ltfs_shell_api::Page,
    verb: &str,
    fallback: &str,
) -> windows::core::HSTRING {
    let caption = page
        .data()
        .entries
        .iter()
        .find(|entry| entry.path.as_str() == verb)
        .map(|entry| entry.name.as_str())
        .filter(|label| !label.is_empty())
        .unwrap_or(fallback);

    let shortcut = match verb {
        "copy" => "\tCtrl+C",
        "cut" => "\tCtrl+X",
        "paste" => "\tCtrl+V",
        "delete" => "\tDel",
        "rename" => "\tF2",
        "properties" => "\tAlt+Enter",
        _ => "",
    };
    windows::core::HSTRING::from(format!("{caption}{shortcut}"))
}

impl IObjectWithSite_Impl for Menu_Impl {
    fn SetSite(&self, site: Ref<IUnknown>) -> windows::core::Result<()> {
        // Marshal the Explorer site into the caller's apartment on demand.
        let next = site.as_ref().map(AgileReference::new).transpose()?;
        let previous = std::mem::replace(&mut *lock(&self.site), next);
        drop(previous);
        Ok(())
    }

    fn GetSite(&self, iid: *const GUID, output: *mut *mut c_void) -> windows::core::Result<()> {
        if iid.is_null() || output.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: initialize the COM out parameter even when the site has been cleared.
        unsafe { output.write(std::ptr::null_mut()) };
        let site = self.site()?;
        unsafe { site.query(iid, output).ok() }
    }
}

impl Menu_Impl {
    fn site(&self) -> windows::core::Result<IUnknown> {
        // Release the lock before resolving a potentially reentrant COM proxy.
        let site = lock(&self.site).clone().ok_or(E_NOINTERFACE)?;
        site.resolve()
    }

    fn open(&self) -> windows::core::Result<()> {
        if self.target.as_ptr().is_null() {
            return Err(E_NOTIMPL.into());
        }
        if let Ok(site) = self.site()
            && let Ok(browser) =
                unsafe { IUnknown_QueryService::<_, IShellBrowser>(&site, &SID_STopLevelBrowser) }
            && unsafe {
                browser.BrowseObject(self.target.as_ptr(), SBSP_ABSOLUTE | SBSP_SAMEBROWSER)
            }.is_ok()
        {
            return Ok(());
        }

        // Hosts without a browser site can still navigate by absolute virtual PIDL.
        unsafe { SHOpenFolderAndSelectItems(self.target.as_ptr(), None, 0) }
    }

    // Keep numeric commands, keyboard verbs and displayed menu order aligned.
    fn commands(&self) -> &'static [(&'static str, &'static str)] {
        const PROPERTIES: (&str, &str) = ("properties", "Properties");
        const OPEN: (&str, &str) = ("open", "Open");
        const COPY: (&str, &str) = ("copy", "Copy");
        const CUT: (&str, &str) = ("cut", "Cut");
        const PASTE: (&str, &str) = ("paste", "Paste");
        const EXPORT: (&str, &str) = ("export", "Extract...");
        const IMPORT: (&str, &str) = ("import", "Import...");
        const DELETE: (&str, &str) = ("delete", "Delete");
        const RENAME: (&str, &str) = ("rename", "Rename");
        const NEW_FOLDER: (&str, &str) = ("newfolder", "New folder");

        // Multi-selection only supplies sources, never an ambiguous destination.
        if self.background {
            &[PASTE, IMPORT, NEW_FOLDER]
        } else if self.paths.is_empty() {
            &[OPEN, PROPERTIES, PASTE, IMPORT, NEW_FOLDER]
        } else if self.child.entry.directory && !self.paths.contains('\0') {
            &[
                OPEN, PROPERTIES, COPY, CUT, PASTE, EXPORT, IMPORT, NEW_FOLDER, RENAME, DELETE,
            ]
        } else if !self.paths.contains('\0') {
            &[PROPERTIES, COPY, CUT, EXPORT, RENAME, DELETE]
        } else {
            &[COPY, CUT, EXPORT, DELETE]
        }
    }
}

impl IContextMenu_Impl for Menu_Impl {
    fn QueryContextMenu(
        &self,
        menu: HMENU,
        index: u32,
        first: u32,
        last: u32,
        flags: u32,
    ) -> HRESULT {
        // Explorer asks only for the default action on double-click or Enter.
        // Navigation is local, independent of Writer transfer admission.
        let default_only = flags & CMF_DEFAULTONLY != 0;
        let folder = !self.target.as_ptr().is_null();
        if first > last || (default_only && !folder) {
            return S_OK;
        }
        let labels = if default_only {
            None
        } else {
            menu_labels(&self.child.location)
        };
        let read_only = labels.is_none();

        // A browse-only or busy Writer can supply the Open caption without admitting commands.
        let labels = labels.or_else(|| {
            (!default_only)
                .then(|| captions(&self.child.location, "captions"))
                .flatten()
        });
        let mut count = 0;
        for &(verb, fallback) in self.commands() {
            if count > last - first
                || (default_only && verb != "open")
                || (read_only && !matches!(verb, "open" | "properties"))
            {
                break;
            }
            let label = match &labels {
                Some(page) => menu_label(page, verb, fallback),
                None => windows::core::HSTRING::from(fallback),
            };
            // SAFETY: Explorer owns the menu, and InsertMenuW copies the label.
            let result = unsafe {
                InsertMenuW(
                    menu,
                    index + count,
                    MF_BYPOSITION | MF_STRING,
                    (first + count) as usize,
                    &label,
                )
            };
            if let Err(error) = result {
                return error.code();
            }
            count += 1;
        }

        // Open is command zero for single folders, never for files or the background.
        if folder
            && flags & CMF_NODEFAULT == 0
            && let Err(error) = unsafe { SetMenuDefaultItem(menu, first, 0) }
        {
            return error.code();
        }
        HRESULT(count as i32)
    }
    fn InvokeCommand(&self, command: *const CMINVOKECOMMANDINFO) -> windows::core::Result<()> {
        if command.is_null() {
            return Err(E_POINTER.into());
        }
        // Explorer can send a UTF-16 canonical verb with a null ANSI field.
        // Respect cbSize before reading the extended structure, including ordinal zero.
        let info = unsafe { &*command };
        let location = &self.child.location;
        let wide = info.cbSize as usize >= size_of::<CMINVOKECOMMANDINFOEX>()
            && info.fMask & SEE_MASK_UNICODE == SEE_MASK_UNICODE;
        let unicode = if wide {
            unsafe { (*command.cast::<CMINVOKECOMMANDINFOEX>()).lpVerbW }
        } else {
            PCWSTR::null()
        };

        // For offsets the order must agree with QueryContextMenu. String verbs are ASCII.
        let verb = info.lpVerb.0 as usize;
        let name = if unicode.0 as usize > 0xffff {
            let raw = unsafe { unicode.to_string()? };
            self.commands()
                .iter()
                .find(|pair| raw.eq_ignore_ascii_case(pair.0))
        } else if verb <= 0xffff {
            self.commands().get(verb)
        } else {
            let raw = unsafe { std::ffi::CStr::from_ptr(verb as *const i8) }.to_bytes();
            self.commands()
                .iter()
                .find(|pair| raw.eq_ignore_ascii_case(pair.0.as_bytes()))
        }.map(|pair| pair.0);
        let operation = match name.ok_or(E_NOTIMPL)? {
            "open" => return self.open(),
            "properties" => return crate::details::show(&self.child, info.hwnd),
            "copy" | "cut" => {
                return crate::transfer::copy(location, self.paths.clone(), name == Some("cut"));
            }
            "paste" => return crate::transfer::paste(location),
            other => other,
        };
        let request = Request {
            drive: location.drive.clone(),
            path: self.paths.clone(),
            cursor: None,
            include_files: true,
            operation: operation.into(),
        };
        Ipc::load()
            .and_then(|ipc| ipc.request(&location.host, &request))
            .map_err(|_| items::error())?;
        Ok(())
    }
    fn GetCommandString(
        &self,
        id: usize,
        flags: u32,
        _: *const u32,
        out: PSTR,
        capacity: u32,
    ) -> windows::core::Result<()> {
        let name = self.commands().get(id).ok_or(E_NOTIMPL)?.0;
        if flags == 2 || flags == 6 {
            return Ok(());
        }
        if !matches!(flags, 0 | 4) || out.is_null() || capacity as usize <= name.len() {
            return Err(E_NOTIMPL.into());
        }

        // SAFETY: canonical verbs are ASCII and fit the supplied character count.
        for (index, byte) in name.bytes().chain(Some(0)).enumerate() {
            unsafe {
                if flags == 4 {
                    out.0.cast::<u16>().add(index).write_unaligned(byte.into());
                } else {
                    out.0.add(index).write(byte);
                }
            }
        }
        Ok(())
    }
}

// PIDL paths are slash-separated integer UIDs; NUL separates siblings losslessly.
pub fn selection(children: &[Child]) -> windows::core::Result<String> {
    let first = &children.first().ok_or(E_NOINTERFACE)?.location;
    if children.iter().any(|child| {
        child.location.host != first.host
            || child.location.drive != first.drive
            || child.location.path.contains('\0')
            || (children.len() > 1 && child.location.path.is_empty())
    }) {
        return Err(E_NOINTERFACE.into());
    }
    Ok(
        children
            .iter()
            .map(|item| item.location.path.as_str())
            .collect::<Vec<_>>()
            .join("\0"),
    )
}

pub fn object(
    children: Vec<Child>,
    parent: *const ITEMIDLIST,
    relative: *const ITEMIDLIST,
    iid: *const GUID,
    output: *mut *mut c_void,
) -> windows::core::Result<()> {
    // SAFETY: the folder validates both pointers before calling this helper.
    let iid_value = unsafe { *iid };
    let paths = selection(&children)?;
    let child = children.into_iter().next().ok_or(E_NOINTERFACE)?;
    if iid_value == IExtractIconW::IID && !paths.contains('\0') {
        let icon: IExtractIconW = Icon { entry: child.entry }.into();
        return unsafe { icon.query(iid, output).ok() };
    }
    if iid_value == IContextMenu::IID {
        // The borrowed child PIDL expires when GetUIObjectOf returns. Keep the complete
        // namespace path, including the selected Writer, for a single folder only.
        let target = if child.entry.directory && !paths.contains('\0') && !parent.is_null() {
            unsafe { ILCombine(Some(parent), Some(relative)) }
        } else {
            std::ptr::null_mut()
        };
        let menu: IContextMenu = Menu {
            // SAFETY: the menu takes ownership of the ILCombine result.
            target: unsafe { Pidl::from_raw(target) },
            site: Mutex::default(),
            paths,
            child,
            background: false,
        }.into();
        return unsafe { menu.query(iid, output).ok() };
    }
    // No preview handler, thumbnail provider or stream fallback is exposed.
    Err(E_NOINTERFACE.into())
}
