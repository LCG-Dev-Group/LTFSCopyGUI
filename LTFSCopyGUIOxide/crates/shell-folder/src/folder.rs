//! Shell folder interfaces expose index values and reject storage/activation interfaces.
use crate::{
    CLASS, details,
    items::{self, Enumeration, Pidl},
    lock,
};
use ltfs_shell_api::Location;
use std::{
    ffi::c_void,
    ptr,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows::{
    Win32::{
        Foundation::{
            E_ACCESSDENIED, E_NOINTERFACE, E_NOTIMPL, E_POINTER, HWND, LPARAM, PROPERTYKEY, WPARAM,
        },
        System::{
            Com::{IBindCtx, IDataObject, IPersist_Impl},
            Ole::IDropTarget,
            SystemServices::{
                SFGAO_CANCOPY, SFGAO_CANDELETE, SFGAO_CANMOVE, SFGAO_CANRENAME, SFGAO_DROPTARGET,
                SFGAO_FOLDER, SFGAO_HASPROPSHEET, SFGAO_HASSUBFOLDER, SFGAO_READONLY,
            },
            Variant::VARIANT,
        },
        UI::Shell::{
            Common::{ITEMIDLIST, SHCOLSTATE, SHELLDETAILS, STRRET},
            FOLDERFLAGS, FOLDERLOGICALVIEWMODE, FOLDERVIEWMODE, FVM_DETAILS, FWF_NOBROWSERVIEWSTATE,
            FWF_USESEARCHFOLDER, IEnumExtraSearch, IEnumIDList, IFolderViewSettings,
            IFolderViewSettings_Impl, ILClone, ILCombine, IPersistFolder_Impl, IPersistFolder2,
            IPersistFolder2_Impl, IRelatedItem_Impl, IShellFolder, IShellFolder_Impl, IShellFolder2,
            IShellFolder2_Impl, IShellFolderViewCB, IShellFolderViewCB_Impl, IShellIcon,
            IShellIcon_Impl, IShellItem, IShellView, IViewStateIdentityItem,
            IViewStateIdentityItem_Impl,
            PropertiesSystem::IPropertyStore,
            SFV_CREATE, SFVM_DEFVIEWMODE, SFVM_MESSAGE_ID, SHCreateItemFromIDList,
            SHCreateShellFolderView, SHGDN_FORPARSING, SHGDN_INFOLDER, SHGDNF, SORTCOLUMN,
        },
    },
    core::{GUID, HRESULT, IUnknownImpl, Interface, OutRef, PCWSTR, Ref, implement},
};

#[implement(
    IShellFolder2,
    IPersistFolder2,
    IShellIcon,
    IFolderViewSettings,
    IShellFolderViewCB,
    IViewStateIdentityItem,
)]
pub struct Folder {
    location: Location,
    parsing: String,
    captions: OnceLock<details::Captions>,
    online: AtomicBool,
    absolute: Mutex<Arc<Pidl>>,
}
impl Folder {
    pub fn root() -> Self {
        Self {
            location: Location::default(),
            parsing: format!(
                "::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}\\::{}",
                ltfs_shell_api::CLSID
            ),
            captions: OnceLock::new(),
            online: Default::default(),
            absolute: Default::default(),
        }
    }
}

// Return a stable Shell item for view persistence only. Normal binding and
// transfers continue to use the live process and per-mount drive identifier.
impl IViewStateIdentityItem_Impl for Folder_Impl {}
impl IRelatedItem_Impl for Folder_Impl {
    fn GetItemIDList(&self) -> windows::core::Result<*mut ITEMIDLIST> {
        let location = &self.location;
        if location.host.is_empty() || location.host == "view" {
            return self.GetCurFolder();
        }
        let captions = self
            .captions
            .get_or_init(|| details::Captions::load(location));
        let Some(volume) = &captions.volume else {
            return self.GetCurFolder();
        };

        // Strip the runtime mount and directory components from our private copy.
        let mut root = unsafe { Pidl::from_raw(self.GetCurFolder()?) };
        for _ in 0..=location.path.matches('/').count() {
            root.remove_last()?;
        }

        // Volume UUID and directory UID survive remounts, renames and time changes.
        let uid = location.path.rsplit('/').next().unwrap_or_default();
        let identity = items::Child {
            entry: ltfs_shell_api::Entry {
                name: format!("{volume}-{uid}"),
                directory: true,
                ..Default::default()
            },
            location: Location {
                host: "view".into(),
                drive: volume.clone(),
                path: uid.into(),
            },
        };
        Ok(root.append(&identity)?.into_raw())
    }

    fn GetItem(&self) -> windows::core::Result<IShellItem> {
        let identity = unsafe { Pidl::from_raw(self.GetItemIDList()?) };
        unsafe { SHCreateItemFromIDList(identity.as_ptr()) }
    }
}

impl IPersist_Impl for Folder_Impl {
    fn GetClassID(&self) -> windows::core::Result<GUID> {
        Ok(CLASS)
    }
}
impl IPersistFolder_Impl for Folder_Impl {
    fn Initialize(&self, pidl: *const ITEMIDLIST) -> windows::core::Result<()> {
        if pidl.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: Shell supplies a valid absolute PIDL; we own only its clone.
        let copy = unsafe { ILClone(pidl) };
        if copy.is_null() {
            return Err(items::error());
        }
        // Readers retain the previous PIDL until their Shell calls finish.
        *lock(&self.absolute) = Arc::new(unsafe { Pidl::from_raw(copy) });
        Ok(())
    }
}
impl IPersistFolder2_Impl for Folder_Impl {
    fn GetCurFolder(&self) -> windows::core::Result<*mut ITEMIDLIST> {
        // SAFETY: the stored PIDL remains owned by this folder.
        let copy = unsafe { ILClone(lock(&self.absolute).as_ptr()) };
        if copy.is_null() {
            Err(items::error())
        } else {
            Ok(copy)
        }
    }
}

impl IShellFolder_Impl for Folder_Impl {
    fn ParseDisplayName(
        &self,
        _: HWND,
        _: Ref<IBindCtx>,
        name: &PCWSTR,
        _: *const u32,
        output: *mut *mut ITEMIDLIST,
        attributes: *mut u32,
    ) -> windows::core::Result<()> {
        if output.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: COM supplies a terminated input string and writable output.
        unsafe {
            output.write(ptr::null_mut());
        }
        if name.is_null() {
            return Err(E_POINTER.into());
        }
        let name = unsafe { name.to_string() }?;
        let relative = name
            .strip_prefix(&format!("{}\\", self.parsing))
            .unwrap_or(&name);
        let mut location = self.location.clone();
        let mut components = relative
            .split('\\')
            .filter(|name| !name.is_empty())
            .peekable();
        let mut result = Pidl::default();

        // Resolve the scope and descendants against this Writer only. Keep the full
        // PIDL chain so search results can bind to their original parent.
        while let Some(part) = components.next() {
            let mut state = items::EnumState::default();
            let flags = if components.peek().is_some() {
                0x20
            } else {
                0x60
            };
            let child = loop {
                let child = state.next(&location, flags)?.ok_or_else(items::error)?;
                if child.entry.name == part {
                    break child;
                }
            };
            result = result.append(&child)?;
            location = child.location;
        }
        if result.as_ptr().is_null() {
            return Err(items::error());
        }

        // Attributes are an optional in/out mask supplied by the Shell parser.
        if !attributes.is_null() {
            self.GetAttributesOf(1, &result.as_ptr(), attributes)?;
        }
        unsafe { output.write(result.into_raw()) };
        Ok(())
    }
    fn EnumObjects(&self, _: HWND, flags: u32, output: OutRef<IEnumIDList>) -> HRESULT {
        let parent = lock(&self.absolute).clone();
        let absolute = parent.as_ptr();
        let notification_root = if self.location.host.is_empty() && !absolute.is_null() {
            // SAFETY: copy the complete Shell-owned absolute PIDL, including its terminator.
            let size = unsafe { windows::Win32::UI::Shell::ILGetSize(Some(absolute)) } as usize;
            Some(unsafe { std::slice::from_raw_parts(absolute.cast::<u8>(), size) }.to_vec())
        } else {
            None
        };
        output
            .write(Some(Enumeration {
                location: self.location.clone(),
                flags,
                state: Mutex::new(items::EnumState::with_root(notification_root)),
            }.into()))
            .into()
    }

    fn BindToObject(
        &self,
        pidl: *const ITEMIDLIST,
        _: Ref<IBindCtx>,
        iid: *const GUID,
        output: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if iid.is_null() || output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            output.write(ptr::null_mut());
        }
        // SAFETY: pidl is a terminated relative list. Decode each component, rejecting files.
        if unsafe { *iid } == IPropertyStore::IID {
            return details::store(unsafe { items::last(pidl)? }.entry, output);
        }
        let mut parsing = self.parsing.clone();
        let mut current = pidl;
        let mut child = unsafe { items::decode(current)? };
        loop {
            if !child.entry.directory {
                return Err(E_ACCESSDENIED.into());
            }
            parsing.push('\\');
            parsing.push_str(&child.entry.name);
            current = unsafe { items::next_id(current) };
            if unsafe { ptr::read_unaligned(current.cast::<u16>()) } == 0 {
                break;
            }
            child = unsafe { items::decode(current)? };
        }
        // SAFETY: keep the parent alive while combining the validated child PIDL.
        let absolute = unsafe { ILCombine(Some(lock(&self.absolute).as_ptr()), Some(pidl)) };
        if absolute.is_null() {
            return Err(items::error());
        }
        let folder: IShellFolder2 = Folder {
            location: child.location,
            parsing,
            captions: OnceLock::new(),
            online: Default::default(),
            absolute: Mutex::new(Arc::new(unsafe { Pidl::from_raw(absolute) })),
        }.into();
        unsafe { folder.query(iid, output).ok() }
    }

    // A property snapshot exposes index fields, never a data stream.
    fn BindToStorage(
        &self,
        pidl: *const ITEMIDLIST,
        _: Ref<IBindCtx>,
        iid: *const GUID,
        output: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if iid.is_null() || output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { output.write(ptr::null_mut()) };
        if unsafe { *iid } == IPropertyStore::IID {
            return details::store(unsafe { items::last(pidl)? }.entry, output);
        }
        Err(E_ACCESSDENIED.into())
    }

    fn CompareIDs(
        &self,
        column: LPARAM,
        left: *const ITEMIDLIST,
        right: *const ITEMIDLIST,
    ) -> HRESULT {
        let compare = || -> windows::core::Result<std::cmp::Ordering> {
            // A common mount or parent is only a prefix, not proof of identity.
            let (mut left, mut right) = (left, right);
            let (a, b, identity) = loop {
                // SAFETY: the Shell supplies terminated relative lists from this namespace.
                let (a, b) = unsafe { (items::decode(left)?, items::decode(right)?) };
                let identity = (&a.location.host, &a.location.drive, &a.location.path)
                    .cmp(&(&b.location.host, &b.location.drive, &b.location.path));
                if !identity.is_eq() {
                    break (a, b, identity);
                }

                // Compare the next components, or order the parent before its descendant.
                unsafe {
                    left = items::next_id(left);
                    right = items::next_id(right);
                    let more_left = ptr::read_unaligned(left.cast::<u16>()) != 0;
                    let more_right = ptr::read_unaligned(right.cast::<u16>()) != 0;
                    if !more_left || !more_right {
                        return Ok(more_left.cmp(&more_right));
                    }
                }
            };

            // Canonical notifications have no display metadata and survive renames.
            if column.0 as u32 & windows::Win32::UI::Shell::SHCIDS_CANONICALONLY as u32 != 0 {
                return Ok(identity);
            }
            let order = b
                .entry
                .directory
                .cmp(&a.entry.directory)
                .then_with(|| match column.0 as u16 {
                    1 => a.entry.size.cmp(&b.entry.size),
                    i @ 2..=4 => a.entry.times[i as usize - 2].cmp(&b.entry.times[i as usize - 2]),
                    _ => a
                        .entry
                        .name
                        .to_lowercase()
                        .cmp(&b.entry.name.to_lowercase()),
                });
            // Equal size, timestamp or label does not make two entries identical.
            Ok(order.then(identity))
        };
        match compare() {
            Ok(order) => HRESULT(
                (match order {
                    std::cmp::Ordering::Less => -1i16,
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => 1,
                } as u16) as i32,
            ),
            Err(e) => e.code(),
        }
    }
    fn CreateViewObject(
        &self,
        _: HWND,
        iid: *const GUID,
        output: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if iid.is_null() || output.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            output.write(ptr::null_mut());
        }
        // Some hosts ask for view settings through CreateViewObject instead of QI.
        if unsafe { *iid } == IFolderViewSettings::IID {
            return unsafe {
                self.to_interface::<IFolderViewSettings>()
                    .query(iid, output)
                    .ok()
            };
        }
        // The current directory accepts a drop even in an empty view.
        if !self.location.host.is_empty() && unsafe { *iid } == IDropTarget::IID {
            return crate::drag::target(&self.location, output);
        }
        // Route background Paste to the current tape directory.
        if !self.location.host.is_empty()
            && unsafe { *iid } == windows::Win32::UI::Shell::IContextMenu::IID
        {
            return crate::ui::background(self.location.clone(), output);
        }
        if unsafe { *iid } != IShellView::IID {
            return Err(E_NOINTERFACE.into());
        }
        let folder: IShellFolder = self.to_interface::<IShellFolder2>().cast()?;
        let create = SFV_CREATE {
            cbSize: size_of::<SFV_CREATE>() as u32,
            pshf: std::mem::ManuallyDrop::new(Some(folder)),
            psfvcb: std::mem::ManuallyDrop::new(Some(self.to_interface::<IShellFolderViewCB>())),
            ..Default::default()
        };
        // SAFETY: Shell retains its own references to the folder and its view callback.
        let view = unsafe { SHCreateShellFolderView(&create) };
        let mut create = create;
        unsafe {
            std::mem::ManuallyDrop::drop(&mut create.pshf);
            std::mem::ManuallyDrop::drop(&mut create.psfvcb);
        }
        unsafe { view?.query(iid, output).ok() }
    }

    fn GetAttributesOf(
        &self,
        count: u32,
        pidls: *const *const ITEMIDLIST,
        attributes: *mut u32,
    ) -> windows::core::Result<()> {
        if attributes.is_null() || (count > 0 && pidls.is_null()) {
            return Err(E_POINTER.into());
        }
        // Folder classification uses the PIDL alone. Explorer asks repeatedly while
        // resolving a double-click; only transfer attributes need a live Writer.
        let requested = unsafe { *attributes };
        let transfer = SFGAO_READONLY.0
            | SFGAO_DROPTARGET.0
            | SFGAO_CANCOPY.0
            | SFGAO_CANMOVE.0
            | SFGAO_CANDELETE.0
            | SFGAO_CANRENAME.0;
        let root = self.location.host.is_empty();
        let mut result = SFGAO_FOLDER.0 | SFGAO_HASSUBFOLDER.0;
        let mut mount = None;

        // Decode each PIDL at most once, including a volume selected at the root.
        for index in 0..count as usize {
            let child = unsafe { items::last(*pidls.add(index))? };
            if !child.entry.directory {
                result = 0;
            }
            if root && count == 1 {
                mount = Some(child.location);
            }
        }

        if count == 1 {
            result |= SFGAO_HASPROPSHEET.0;
        }
        if requested & transfer == 0 {
            unsafe { *attributes = requested & result };
            return Ok(());
        }
        let online = if root {
            mount.as_ref().is_some_and(crate::drag::available)
        } else {
            // A timeout while Explorer creates the view must not leave it read-only.
            self.online.load(Ordering::Relaxed) || {
                let ready = crate::drag::submit(&self.location, "online", String::new()).is_ok();
                if ready {
                    self.online.store(true, Ordering::Relaxed);
                }
                ready
            }
        };
        unsafe {
            if online && count > 0 && !root {
                result |= SFGAO_CANCOPY.0 | SFGAO_CANMOVE.0 | SFGAO_CANDELETE.0;
                if count == 1 {
                    result |= SFGAO_CANRENAME.0;
                }
            }
            if online && result & SFGAO_FOLDER.0 != 0 {
                result |= SFGAO_DROPTARGET.0;
            }
            *attributes &= if online {
                result
            } else {
                result | SFGAO_READONLY.0
            };
        }
        Ok(())
    }
    fn GetUIObjectOf(
        &self,
        _: HWND,
        count: u32,
        pidls: *const *const ITEMIDLIST,
        iid: *const GUID,
        _: *const u32,
        output: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if output.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            output.write(ptr::null_mut());
        }
        // Some Shell hosts request the background through GetUIObjectOf rather
        // than CreateViewObject. Both routes must use the current directory.
        if count == 0
            && !self.location.host.is_empty()
            && (unsafe { *iid } == IDropTarget::IID
                || unsafe { *iid } == windows::Win32::UI::Shell::IContextMenu::IID)
        {
            return self.CreateViewObject(HWND::default(), iid, output);
        }
        if count == 0 || pidls.is_null() {
            return Err(E_NOINTERFACE.into());
        }
        // Decode every sibling before sending a single command for this selection.
        let ids = unsafe { std::slice::from_raw_parts(pidls, count as usize) };
        let children = ids
            .iter()
            .map(|id| unsafe { items::last(*id) })
            .collect::<windows::core::Result<Vec<_>>>()?;
        if count == 1 && unsafe { *iid } == IPropertyStore::IID {
            return details::store(
                children.into_iter().next().ok_or(E_NOINTERFACE)?.entry,
                output,
            );
        }
        // The filesystem target receives one opaque ticket for the complete selection.
        if unsafe { *iid } == IDataObject::IID && !self.location.host.is_empty() {
            let paths = crate::ui::selection(&children)?;
            let data = crate::transfer::data(&self.location, paths, "select-drag")?;
            return unsafe { data.query(iid, output).ok() };
        }
        if unsafe { *iid } == IDropTarget::IID && count == 1 && children[0].entry.directory {
            return crate::drag::target(&children[0].location, output);
        }
        let parent = lock(&self.absolute).clone();
        crate::ui::object(children, parent.as_ptr(), ids[0], iid, output)
    }
    fn GetDisplayNameOf(
        &self,
        pidl: *const ITEMIDLIST,
        flags: SHGDNF,
        output: *mut STRRET,
    ) -> windows::core::Result<()> {
        if output.is_null() {
            return Err(E_POINTER.into());
        }
        // Search scopes need a desktop-absolute parsing path, not a filesystem path.
        let name = if flags.0 & SHGDN_FORPARSING.0 != 0 {
            let mut name = if flags.0 & SHGDN_INFOLDER.0 == 0 {
                self.parsing.clone()
            } else {
                String::new()
            };
            let mut current = pidl;
            loop {
                let child = unsafe { items::decode(current)? };
                if !name.is_empty() {
                    name.push('\\');
                }
                name.push_str(&child.entry.name);
                current = unsafe { items::next_id(current) };
                if unsafe { ptr::read_unaligned(current.cast::<u16>()) } == 0 {
                    break;
                }
            }
            name
        } else {
            unsafe { items::last(pidl)? }.entry.name
        };
        unsafe { output.write(items::string(&name)?) };
        Ok(())
    }
    fn SetNameOf(
        &self,
        _: HWND,
        pidl: *const ITEMIDLIST,
        name: &PCWSTR,
        _: SHGDNF,
        output: *mut *mut ITEMIDLIST,
    ) -> windows::core::Result<()> {
        if !output.is_null() {
            unsafe {
                output.write(ptr::null_mut());
            }
        }
        if pidl.is_null() || name.is_null() || self.location.host.is_empty() {
            return Err(E_ACCESSDENIED.into());
        }
        // A flat result can include several parents. Rename only the final UID.
        let mut child = unsafe { items::last(pidl)? };
        if child.location.path.is_empty()
            || child.location.drive != self.location.drive
            || child.location.host != self.location.host
        {
            return Err(E_ACCESSDENIED.into());
        }
        child.entry.name = unsafe { name.to_string()? };

        // Allocate the complete result before handing off the operation to the Writer.
        let renamed = if output.is_null() {
            Pidl::default()
        } else {
            let mut parent = unsafe { Pidl::from_raw(ILClone(pidl)) };
            parent.remove_last()?;
            parent.append(&child)?
        };

        // The Writer validates the new name and publishes the committed view.
        crate::drag::submit(
            &self.location,
            "rename",
            format!("{}\0{}", child.location.path, child.entry.name),
        )?;
        if !output.is_null() {
            unsafe { output.write(renamed.into_raw()) };
        }
        Ok(())
    }
}

// DefView queries its callback for IFolderViewSettings. A default mode is
// needed only when the Shell has no saved state for this directory.
impl IShellFolderViewCB_Impl for Folder_Impl {
    fn MessageSFVCB(
        &self,
        message: &SFVM_MESSAGE_ID,
        _: WPARAM,
        param: LPARAM,
    ) -> windows::core::Result<()> {
        if *message != SFVM_DEFVIEWMODE {
            return Err(E_NOTIMPL.into());
        }
        if param.0 == 0 {
            return Err(E_POINTER.into());
        }
        // SAFETY: SFVM_DEFVIEWMODE passes a writable FOLDERVIEWMODE pointer.
        unsafe { (param.0 as *mut FOLDERVIEWMODE).write(FVM_DETAILS) };
        Ok(())
    }
}

// Use the standard scoped search folder. Explorer walks IShellFolder children
// and evaluates the typed index properties without opening a tape stream.
impl IFolderViewSettings_Impl for Folder_Impl {
    fn GetFolderFlags(
        &self,
        mask: *mut FOLDERFLAGS,
        flags: *mut FOLDERFLAGS,
    ) -> windows::core::Result<()> {
        if mask.is_null() || flags.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            mask.write(FWF_USESEARCHFOLDER | FWF_NOBROWSERVIEWSTATE);
            flags.write(FWF_USESEARCHFOLDER);
        }
        Ok(())
    }

    // Let saved columns and layout win. IShellFolder2 supplies the initial columns.
    fn GetColumnPropertyList(
        &self,
        _: *const GUID,
        _: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetViewMode(&self) -> windows::core::Result<FOLDERLOGICALVIEWMODE> {
        Err(E_NOTIMPL.into())
    }

    // Leave grouping, icon sizing and user-selected sort order to the view.
    fn GetGroupByProperty(
        &self,
        _: *mut PROPERTYKEY,
        _: *mut windows::core::BOOL,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetIconSize(&self) -> windows::core::Result<u32> {
        Err(E_NOTIMPL.into())
    }
    fn GetSortColumns(&self, _: *mut SORTCOLUMN, _: u32, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetGroupSubsetCount(&self) -> windows::core::Result<u32> {
        Err(E_NOTIMPL.into())
    }
}

impl IShellFolder2_Impl for Folder_Impl {
    fn GetDefaultSearchGUID(&self) -> windows::core::Result<GUID> {
        Err(E_NOTIMPL.into())
    }
    fn EnumSearches(&self) -> windows::core::Result<IEnumExtraSearch> {
        Err(E_NOTIMPL.into())
    }
    fn GetDefaultColumn(
        &self,
        _: u32,
        sort: *mut u32,
        display: *mut u32,
    ) -> windows::core::Result<()> {
        if sort.is_null() || display.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            sort.write(0);
            display.write(0);
        }
        Ok(())
    }
    fn GetDefaultColumnState(&self, column: u32) -> windows::core::Result<SHCOLSTATE> {
        use windows::Win32::UI::Shell::Common::{
            SHCOLSTATE_DEFAULT, SHCOLSTATE_ONBYDEFAULT, SHCOLSTATE_TYPE_DATE, SHCOLSTATE_TYPE_STR,
        };
        let kind = match column {
            0 => SHCOLSTATE_TYPE_STR,
            // Use the Shell's System.Size display rules; the property remains a byte count.
            1 => SHCOLSTATE_DEFAULT,
            2..=4 => SHCOLSTATE_TYPE_DATE,
            _ => return Err(items::error()),
        };
        Ok(SHCOLSTATE(kind.0 | SHCOLSTATE_ONBYDEFAULT.0))
    }

    fn GetDetailsEx(
        &self,
        pidl: *const ITEMIDLIST,
        key: *const PROPERTYKEY,
    ) -> windows::core::Result<VARIANT> {
        if key.is_null() {
            return Err(E_POINTER.into());
        }
        // Explorer asks for typed properties when sorting and evaluating a search.
        let child = unsafe { items::last(pidl)? };
        let value = details::value(&child.entry, unsafe { *key })?;
        unsafe { windows::Win32::System::Com::StructuredStorage::PropVariantToVariant(&value) }
    }

    fn GetDetailsOf(
        &self,
        pidl: *const ITEMIDLIST,
        column: u32,
        output: *mut SHELLDETAILS,
    ) -> windows::core::Result<()> {
        let i = column as usize;
        if output.is_null() || i >= details::COLUMNS.len() {
            return Err(items::error());
        }
        let value = if pidl.is_null() {
            self.captions
                .get_or_init(|| details::Captions::load(&self.location))
                .columns[i]
                .clone()
        } else {
            let child = unsafe { items::last(pidl)? };
            details::display(&child.entry, i)?
        };

        // The string is task-allocated for Explorer; only sizes are right-aligned.
        unsafe {
            output.write(SHELLDETAILS {
                fmt: if column == 1 { 1 } else { 0 },
                cxChar: [40, 14, 24, 24, 24][i],
                str: items::string(&value)?,
            });
        }
        Ok(())
    }
    fn MapColumnToSCID(&self, column: u32, key: *mut PROPERTYKEY) -> windows::core::Result<()> {
        if key.is_null() {
            return Err(E_POINTER.into());
        }
        let property = details::COLUMNS
            .get(column as usize)
            .ok_or_else(items::error)?;
        unsafe { key.write(*property) };
        Ok(())
    }
}

impl IShellIcon_Impl for Folder_Impl {
    fn GetIconOf(&self, pidl: *const ITEMIDLIST, _: u32) -> windows::core::Result<i32> {
        // SAFETY: valid child input; icon query receives only synthetic file type data.
        crate::ui::icon_index(&unsafe { items::last(pidl)? }.entry)
    }
}
