//! Native, index-only metadata access for the Shell namespace.
use super::{
    StoreContext, read_store_at, read_store_directory_header, read_store_directory_scalars,
    read_store_length, store_directory_index_entry, store_file_index_entry,
};
use quick_xml::{Reader, events::Event};
use std::{
    fs::File,
    os::windows::io::{AsRawHandle, FromRawHandle},
    sync::Mutex,
};

// Bound transport and temporary metadata to one directory batch.
const PAGE_SIZE: i64 = 1024;
type ShellPage<T> = (Vec<T>, Option<[i64; 5]>);

/// Metadata available directly from an LTFS index record.
#[derive(Debug)]
pub struct IndexEntry {
    pub name: String,
    pub uid: i64,
    pub directory: bool,
    pub size: Option<u64>,
    pub modified: Option<String>,
    pub created: Option<String>,
    pub accessed: Option<String>,
}

// ReOpenFile creates independent file positions; try_clone would share the seek position.
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReOpenFile(
        original: *mut std::ffi::c_void,
        access: u32,
        share: u32,
        flags: u32,
    ) -> *mut std::ffi::c_void;
}
fn reopen(source: &Mutex<File>) -> Result<Mutex<File>, String> {
    let source = source.lock().map_err(|e| e.to_string())?;
    // SAFETY: source remains alive during the call; the returned handle has a unique owner.
    let handle = unsafe { ReOpenFile(source.as_raw_handle(), 0x8000_0000, 7, 0) };
    if handle as isize == -1 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(Mutex::new(unsafe { File::from_raw_handle(handle) }))
}

impl StoreContext {
    /// Retain native backing files without borrowing a managed handle or sharing seek positions.
    pub fn shell_snapshot(&self) -> Result<Self, String> {
        Ok(Self {
            file_records: reopen(&self.file_records)?,
            directory_records: reopen(&self.directory_records)?,
            file_index: reopen(&self.file_index)?,
            directory_index: reopen(&self.directory_index)?,
        })
    }

    // Both enumeration and property lookup use the same validated paging cursor.
    fn shell_cursor(
        &self,
        root: i64,
        path: &str,
        cursor: Option<[i64; 5]>,
        include_files: bool,
    ) -> Result<[i64; 5], String> {
        let mut current = cursor.map(|c| c[4]).unwrap_or(root);
        for component in path
            .split('/')
            .filter(|s| cursor.is_none() && !s.is_empty())
        {
            let uid: i64 = component.parse::<i64>().map_err(|e| e.to_string())?;
            let header = read_store_directory_header(self, current)?;
            let mut next = header.directory_index_offset;
            let mut found = None;
            for _ in 0..header.directory_count {
                let child = store_directory_index_entry(self, next)?;
                let header = read_store_directory_header(self, child.record_offset)?;
                if read_store_directory_scalars(self, &header)?.file_uid == uid {
                    found = Some(child.record_offset);
                    break;
                }
                next = child.next_offset;
            }
            current = found.ok_or("Directory no longer exists in the mounted index")?;
        }

        // Follow the backing store chains directly; do not materialize VB directory/file objects.
        let header = read_store_directory_header(self, current)?;
        let state = cursor.unwrap_or([
            header.directory_index_offset,
            header.directory_count,
            header.file_index_offset,
            if include_files { header.file_count } else { 0 },
            current,
        ]);
        if state[1] < 0
            || state[1] > header.directory_count
            || state[3] < 0
            || state[3] > header.file_count
        {
            return Err("Invalid directory cursor".into());
        }
        Ok(state)
    }

    // Read a single file record from the mounted index, never from tape.
    fn shell_record(&self, child: &super::LscStoreFileIndexEntry) -> Result<Vec<u8>, String> {
        read_store_at(
            &self.file_records,
            child.record_offset,
            read_store_length(child.record_length, "file")?,
            "file",
        )
    }

    /// Look up one file's xattrs. Keep each request bounded like a list page.
    pub fn shell_file_attributes(
        &self,
        root: i64,
        path: &str,
        uid: i64,
        cursor: Option<[i64; 5]>,
    ) -> Result<ShellPage<(String, String)>, String> {
        let mut state = self.shell_cursor(root, path, cursor, true)?;
        for _ in 0..state[3].min(PAGE_SIZE) {
            let child = store_file_index_entry(self, state[2])?;
            let bytes = self.shell_record(&child)?;

            // Only decode the selected file's extended attributes.
            if file_metadata(&bytes)?.uid == uid {
                return Ok((super::parse_file_bytes(&bytes)?.xattrs, None));
            }
            state[2] = child.next_offset;
            state[3] -= 1;
        }
        Ok((Vec::new(), (state[3] > 0).then_some(state)))
    }

    /// Enumerate one indexed directory; this API has no access to any tape device.
    pub fn shell_page(
        &self,
        root: i64,
        path: &str,
        cursor: Option<[i64; 5]>,
        include_files: bool,
    ) -> Result<ShellPage<IndexEntry>, String> {
        let mut entries = Vec::new();
        let mut state = self.shell_cursor(root, path, cursor, include_files)?;
        let mut next = state[0];
        for _ in 0..state[1].min(PAGE_SIZE) {
            let child = store_directory_index_entry(self, next)?;
            let child_header = read_store_directory_header(self, child.record_offset)?;
            let scalar = read_store_directory_scalars(self, &child_header)?;
            entries.push(IndexEntry {
                name: scalar.name.unwrap_or_default(),
                uid: scalar.file_uid,
                directory: true,
                size: None,
                modified: scalar.modify_time,
                created: scalar.creation_time,
                accessed: scalar.access_time,
            });
            next = child.next_offset;
            state[1] -= 1;
        }
        state[0] = next;

        // Parse only the display fields; skip extent and extended-attribute subtrees entirely.
        next = state[2];
        for _ in 0..state[3].min(PAGE_SIZE - entries.len() as i64) {
            let child = store_file_index_entry(self, next)?;
            let bytes = self.shell_record(&child)?;
            entries.push(file_metadata(&bytes)?);
            next = child.next_offset;
            state[3] -= 1;
        }
        state[2] = next;
        Ok((entries, (state[1] > 0 || state[3] > 0).then_some(state)))
    }
}

fn file_metadata(bytes: &[u8]) -> Result<IndexEntry, String> {
    let mut reader = Reader::from_reader(bytes);
    let mut entry = IndexEntry {
        name: String::new(),
        uid: 0,
        directory: false,
        size: None,
        modified: None,
        created: None,
        accessed: None,
    };
    loop {
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(tag) if tag.local_name().as_ref() == "file" => {}
            Event::Start(tag) => {
                let name = tag.local_name();
                if matches!(
                    name.as_ref(),
                    "name" | "length" | "modifytime" | "creationtime" | "accesstime" | "fileuid"
                ) {
                    let value = reader.read_text(tag.name()).map_err(|e| e.to_string())?;
                    let value = quick_xml::escape::unescape(&value).map_err(|e| e.to_string())?;
                    match name.as_ref() {
                        "name" => entry.name = super::decode_schema_value(value.into_owned()),
                        "length" => {
                            entry.size = Some(value.parse::<u64>().map_err(|e| e.to_string())?)
                        }
                        "modifytime" => entry.modified = Some(value.into_owned()),
                        "creationtime" => entry.created = Some(value.into_owned()),
                        "accesstime" => entry.accessed = Some(value.into_owned()),
                        _ => entry.uid = value.parse::<i64>().map_err(|e| e.to_string())?,
                    }
                } else {
                    reader.read_to_end(tag.name()).map_err(|e| e.to_string())?;
                }
            }
            Event::DocType(_) | Event::GeneralRef(_) => return Err("Unsafe XML in index".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(entry)
}
