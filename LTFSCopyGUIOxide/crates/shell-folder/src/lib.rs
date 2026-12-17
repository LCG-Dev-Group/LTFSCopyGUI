//! Index-only LTFS Shell namespace, linked into ltfscopy_oxide.dll.
#![cfg(windows)]
mod details;
mod drag;
mod folder;
mod items;
mod transfer;
mod ui;
mod watch;

pub use drag::paste_selection;

use std::{ffi::c_void, ptr};
use windows::{
    Win32::{
        Foundation::{CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_POINTER, S_FALSE},
        System::Com::{IClassFactory, IClassFactory_Impl},
        UI::Shell::IShellFolder2,
    },
    core::{BOOL, GUID, HRESULT, IUnknown, Interface, Ref, implement},
};

pub const CLASS: GUID = GUID::from_u128(0x8d428170_9fb0_43b5_8730_4bf9abf55be8);

// COM callbacks can overlap. Keep each guard local to the state it protects.
fn lock<T>(state: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[implement(IClassFactory)]
struct Factory {
    extract: bool,
}
impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        output: *mut *mut c_void,
    ) -> windows::core::Result<()> {
        if output.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: COM supplies writable output and a readable IID for this call.
        unsafe {
            output.write(ptr::null_mut());
        }
        if !outer.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }

        if self.extract {
            let handler: windows::Win32::UI::Shell::IShellExtInit = drag::Extract::default().into();
            return unsafe { handler.query(iid, output).ok() };
        }
        let folder: IShellFolder2 = folder::Folder::root().into();
        // SAFETY: the requested interface is returned with a new reference.
        unsafe { folder.query(iid, output).ok() }
    }
    fn LockServer(&self, _: BOOL) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Notify open views by the same drive/UID chain used for normal namespace binding.
pub fn notify_views(drive: &str, folder: &str) {
    use windows::Win32::{
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        UI::Shell::{ILCombine, SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify, SHParseDisplayName},
    };
    let name = windows::core::HSTRING::from(format!(
        "::{{20D04FE0-3AEA-1069-A2D8-08002B30309D}}\\::{}",
        ltfs_shell_api::CLSID
    ));
    // A worker may lack COM initialization, or run inside an existing STA.
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let mut pidl = ptr::null_mut();
    if unsafe { SHParseDisplayName(&name, None, &mut pidl, 0, None) }.is_ok() {
        let mut location = ltfs_shell_api::Location {
            host: std::process::id().to_string(),
            drive: drive.into(),
            path: String::new(),
        };
        for part in folder.split('/') {
            if !part.is_empty() {
                location.path.push('/');
                location.path.push_str(part);
            }
            let child = items::Child {
                location: location.clone(),
                entry: ltfs_shell_api::Entry {
                    directory: true,
                    path: location.path.clone(),
                    ..Default::default()
                },
            };
            let Ok(relative) = items::allocate(&child) else {
                break;
            };
            // ILCombine allocates an independent absolute list. Release both inputs.
            unsafe {
                let combined = ILCombine(Some(pidl), Some(relative));
                CoTaskMemFree(Some(relative.cast()));
                CoTaskMemFree(Some(pidl.cast()));
                pidl = combined;
                if pidl.is_null() {
                    break;
                }
            }
        }
        if !pidl.is_null() {
            unsafe {
                SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl.cast()), None);
                CoTaskMemFree(Some(pidl.cast()));
            }
        }
    }
    if initialized {
        unsafe { CoUninitialize() };
    }
}

/// COM class factory export, forwarded from the unified Oxide library.
/// # Safety
/// COM supplies valid class/IID pointers and a writable interface output.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    output: *mut *mut c_void,
) -> HRESULT {
    if output.is_null() || class.is_null() || iid.is_null() {
        return E_POINTER;
    }
    // SAFETY: caller supplied valid COM argument pointers.
    unsafe {
        output.write(ptr::null_mut());
    }
    let extract = unsafe { *class } == drag::EXTRACT;
    if !extract && unsafe { *class } != CLASS {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = Factory { extract }.into();
    // SAFETY: query validates the IID and adds the returned interface reference.
    unsafe { factory.query(iid, output) }
}

/// Keep the unified DLL loaded: other Oxide APIs and the IPC binding retain state.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}
