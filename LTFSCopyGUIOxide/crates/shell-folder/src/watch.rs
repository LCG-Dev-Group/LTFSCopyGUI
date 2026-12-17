//! Notify the open namespace view when a published host process exits without unmounting.
use std::{
    collections::BTreeSet,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::Mutex,
};
use windows::Win32::UI::Shell::{SHCNE_UPDATEDIR, SHCNF_IDLIST, SHChangeNotify};
use windows_sys::Win32::System::Threading::{
    INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

static WATCHED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());

pub fn host(host: &str, root: &[u8]) {
    let Ok(pid) = host.parse::<u32>() else {
        return;
    };
    let Ok(mut watched) = WATCHED.lock() else {
        return;
    };
    if watched.contains(&pid) {
        return;
    }
    // SAFETY: only a synchronization handle is requested; no memory/device access is permitted.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let root = root.to_vec();
    watched.insert(pid);

    // A single sleeping waiter is shared by all mounted drives of this host in this Explorer.
    let result = std::thread::Builder::new()
        .name("ltfs-shell-host".into())
        .spawn(move || {
            // SAFETY: the owned process handle remains live throughout the wait.
            let exited = unsafe { WaitForSingleObject(handle.as_raw_handle(), INFINITE) } == 0;
            if exited {
                ltfs_shell_api::forget_host(&pid.to_string());
            }
            if let Ok(mut watched) = WATCHED.lock() {
                watched.remove(&pid);
            }
            // SAFETY: root is a copied, terminated absolute PIDL owned by this closure.
            if exited {
                unsafe {
                    SHChangeNotify(
                        SHCNE_UPDATEDIR,
                        SHCNF_IDLIST,
                        Some(root.as_ptr().cast()),
                        None,
                    );
                }
            }
        });
    if result.is_err() {
        watched.remove(&pid);
    }
}
