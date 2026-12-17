//! Read-only index properties shared by the details view, search and Alt+Enter.
use crate::{items::Child, ui};
use ltfs_shell_api::{Entry, Location};
use std::{ffi::c_void, path::Path};
use windows::{
    Win32::{
        Foundation::{E_ACCESSDENIED, E_INVALIDARG, E_POINTER, FILETIME, HWND, PROPERTYKEY},
        Storage::{
            EnhancedStorage::*,
            FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL},
        },
        System::Com::{
            CoTaskMemFree,
            StructuredStorage::{InitPropVariantFromFileTime, PROPVARIANT},
        },
        UI::{
            Controls::{TDCBF_OK_BUTTON, TaskDialog},
            Shell::PropertiesSystem::{
                IPropertyDescription, IPropertyStore, IPropertyStore_Impl, PDFF_DEFAULT,
                PDFF_LONGTIME, PDFF_SHORTDATE, PSFormatForDisplay, PSGetPropertyDescription,
            },
        },
    },
    core::{HSTRING, Interface, PCWSTR, Result, implement},
};

// The first five keys are the visible columns. Search may request aliases by key.
pub const COLUMNS: [PROPERTYKEY; 5] = [
    PKEY_ItemNameDisplay,
    PKEY_Size,
    PKEY_DateModified,
    PKEY_DateCreated,
    PKEY_DateAccessed,
];
const EXTRA: [PROPERTYKEY; 6] = [
    PKEY_FileName,
    PKEY_ItemName,
    PKEY_FileExtension,
    PKEY_ItemType,
    PKEY_FileAttributes,
    PKEY_SFGAOFlags,
];
const LABELS: [&str; 5] = ["name", "size", "modified", "created", "accessed"];
const FALLBACK: [&str; 5] = [
    "Name",
    "Size",
    "Date modified",
    "Date created",
    "Date accessed",
];

// Use the Windows display name outside a Writer, including the shared mount root.
fn system_label(column: usize) -> Result<String> {
    let mut raw = std::ptr::null_mut();
    // SAFETY: the description and its task-allocated text each have one owner.
    unsafe {
        PSGetPropertyDescription(&COLUMNS[column], &IPropertyDescription::IID, &mut raw)?;
        let description = IPropertyDescription::from_raw(raw);
        let text = description.GetDisplayName()?;
        let value = text.to_string();
        CoTaskMemFree(Some(text.0.cast()));
        Ok(value?)
    }
}

pub struct Captions {
    pub columns: [String; 5],
    pub properties: String,
    pub volume: Option<String>,
}
impl Captions {
    pub fn load(location: &Location) -> Self {
        let page = ui::captions(location, "captions");
        let label = |key: &str| {
            page.as_ref()?
                .data()
                .entries
                .iter()
                .find(|entry| entry.path.as_str() == key && !entry.name.is_empty())
                .map(|entry| entry.name.to_string())
        };
        Self {
            columns: std::array::from_fn(|i| {
                label(LABELS[i])
                    .or_else(|| system_label(i).ok())
                    .unwrap_or_else(|| FALLBACK[i].into())
            }),
            volume: label("viewid"),
            properties: label("properties").unwrap_or_else(|| "Properties".into()),
        }
    }
}

// Always expose UTC FILETIME for range filters; Windows applies local time for display.
fn timestamp(ticks: u64) -> Result<PROPVARIANT> {
    if ticks == 0 {
        return Ok(PROPVARIANT::default());
    }
    let ft = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    unsafe { InitPropVariantFromFileTime(&ft) }
}

pub fn display(entry: &Entry, column: usize) -> Result<String> {
    // Let the System.Size property choose the unit, keeping exact bytes for tiny files.
    let (property, flags) = match column {
        0 => return Ok(entry.name.clone()),
        1 => match entry.size {
            None => return Ok(String::new()),
            Some(bytes @ 0..=1023) => return Ok(format!("{bytes} B")),
            Some(bytes) => (PROPVARIANT::from(bytes), PDFF_DEFAULT),
        },

        // Missing dates stay blank rather than displaying the FILETIME epoch.
        2..=4 if entry.times[column - 2] == 0 => return Ok(String::new()),
        2..=4 => (
            timestamp(entry.times[column - 2])?,
            PDFF_SHORTDATE | PDFF_LONGTIME,
        ),
        _ => return Err(E_INVALIDARG.into()),
    };

    // SAFETY: the formatter owns neither the input nor the bounded output buffer.
    let mut text = [0u16; 128];
    unsafe { PSFormatForDisplay(&COLUMNS[column], &property, flags, &mut text)? };
    let end = text.iter().position(|c| *c == 0).unwrap_or(text.len());
    Ok(String::from_utf16_lossy(&text[..end]))
}

pub fn value(entry: &Entry, key: PROPERTYKEY) -> Result<PROPVARIANT> {
    if let Some(column) = COLUMNS.iter().position(|k| *k == key) {
        return match column {
            0 => Ok(PROPVARIANT::from(entry.name.as_str())),
            1 => Ok(entry.size.map(PROPVARIANT::from).unwrap_or_default()),
            _ => timestamp(entry.times[column - 2]),
        };
    }

    // Explorer's name and extension predicates also query non-column properties.
    if key == PKEY_FileName || key == PKEY_ItemName {
        return Ok(PROPVARIANT::from(entry.name.as_str()));
    }
    // The non-indexed search walker must be able to identify traversable folders.
    if key == PKEY_SFGAOFlags {
        use windows::Win32::System::SystemServices::{
            SFGAO_FOLDER, SFGAO_HASPROPSHEET, SFGAO_HASSUBFOLDER,
        };
        let mut flags = SFGAO_HASPROPSHEET.0;
        if entry.directory {
            flags |= SFGAO_FOLDER.0 | SFGAO_HASSUBFOLDER.0;
        }
        return Ok(PROPVARIANT::from(flags));
    }
    if key == PKEY_FileAttributes {
        let attrs = if entry.directory {
            FILE_ATTRIBUTE_DIRECTORY
        } else {
            FILE_ATTRIBUTE_NORMAL
        };
        return Ok(PROPVARIANT::from(attrs.0));
    }
    if key == PKEY_FileExtension || key == PKEY_ItemType {
        if entry.directory && key == PKEY_ItemType {
            return Ok(PROPVARIANT::from("Directory"));
        }
        if !entry.directory
            && let Some(ext) = Path::new(&entry.name).extension().and_then(|s| s.to_str())
        {
            return Ok(PROPVARIANT::from(format!(".{ext}").as_str()));
        }
    }
    Ok(PROPVARIANT::default())
}

// Search can query a snapshot after its parent view has been released.
#[implement(IPropertyStore)]
struct Properties(Entry);
impl IPropertyStore_Impl for Properties_Impl {
    fn GetCount(&self) -> Result<u32> {
        Ok((COLUMNS.len() + EXTRA.len()) as u32)
    }
    fn GetAt(&self, index: u32, key: *mut PROPERTYKEY) -> Result<()> {
        if key.is_null() {
            return Err(E_POINTER.into());
        }
        let item = COLUMNS
            .iter()
            .chain(EXTRA.iter())
            .nth(index as usize)
            .ok_or(E_INVALIDARG)?;
        unsafe { key.write(*item) };
        Ok(())
    }
    fn GetValue(&self, key: *const PROPERTYKEY) -> Result<PROPVARIANT> {
        if key.is_null() {
            return Err(E_POINTER.into());
        }
        value(&self.0, unsafe { *key })
    }

    // Changes only go through the Writer's explicit command queue.
    fn SetValue(&self, _: *const PROPERTYKEY, _: *const PROPVARIANT) -> Result<()> {
        Err(E_ACCESSDENIED.into())
    }
    fn Commit(&self) -> Result<()> {
        Err(E_ACCESSDENIED.into())
    }
}

pub fn store(entry: Entry, output: *mut *mut c_void) -> Result<()> {
    let store: IPropertyStore = Properties(entry).into();
    // SAFETY: the caller validated the requested interface and output pointer.
    unsafe { store.query(&IPropertyStore::IID, output).ok() }
}

// Only Properties asks for hashes. A disconnected or older Writer can still
// display the size and timestamps already held by the Shell item.
fn file_hashes(location: &Location) -> Option<ltfs_shell_api::Page> {
    let ipc = ltfs_shell_api::Ipc::load().ok()?;
    let mut request = ltfs_shell_api::Request {
        drive: location.drive.clone(),
        path: location.path.clone(),
        operation: "hashes".into(),
        cursor: None,
        include_files: true,
    };

    // Continue only while the provider is making progress through the file chain.
    loop {
        let page = ipc.request(&location.host, &request).ok()?;
        let next =
            rkyv::deserialize::<Option<[i64; 5]>, rkyv::rancor::Error>(&page.data().next).ok()?;
        let Some(cursor) = next else {
            return Some(page);
        };
        if request
            .cursor
            .is_some_and(|previous| cursor[3] >= previous[3])
        {
            return None;
        }
        request.cursor = Some(cursor);
    }
}

pub fn show(child: &Child, owner: HWND) -> Result<()> {
    let captions = Captions::load(&child.location);
    let entry = &child.entry;
    let mut lines = Vec::new();
    for (column, label) in captions.columns.iter().enumerate().skip(1) {
        if column == 1 && entry.directory {
            continue;
        }
        let mut text = display(entry, column)?;
        if column == 1
            && let Some(bytes @ 1024..) = entry.size
        {
            text.push_str(&format!(" ({bytes} B)"));
        }
        lines.push(format!("{label}:  {text}"));
    }

    // Show only hashes present in this index, preserving the exact digest text.
    if !entry.directory
        && let Some(page) = file_hashes(&child.location)
    {
        for hash in page.data().entries.iter() {
            lines.push(format!("{}:  {}", hash.path.as_str(), hash.name.as_str()));
        }
    }

    // No filesystem path or shell association is needed, even for detached indexes.
    unsafe {
        TaskDialog(
            Some(owner),
            None,
            &HSTRING::from(captions.properties),
            &HSTRING::from(&entry.name),
            &HSTRING::from(lines.join("\n")),
            TDCBF_OK_BUTTON,
            PCWSTR::null(),
            None,
        )
    }
}
