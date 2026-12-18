struct Handle(HANDLE);
unsafe impl Send for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                CloseHandle(self.0);
            }
        }
    }
}

struct FileHashes {
    mask: u32,
    sha1: Option<Sha1>,
    sha256: Option<Sha256>,
    sha512: Option<Sha512>,
    md5: Option<Md5>,
    crc32: Option<crc32fast::Hasher>,
    blake3: Option<blake3::Hasher>,
    xxh3: Option<xxhash_rust::xxh3::Xxh3>,
}

fn append_hash(output: &mut String, name: &str, bytes: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    if !output.is_empty() {
        output.push('\t');
    }
    output.push_str(name);
    output.push('=');

    // Write uppercase hexadecimal straight into the ABI result.
    for &byte in bytes {
        output.push(DIGITS[(byte >> 4) as usize] as char);
        output.push(DIGITS[(byte & 15) as usize] as char);
    }
}

impl FileHashes {
    fn new(mask: u32) -> Self {
        // Both xxHash digests use the same streaming state.
        Self {
            mask,
            sha1: (mask & LFR_HASH_SHA1 != 0).then(Sha1::new),
            sha256: (mask & LFR_HASH_SHA256 != 0).then(Sha256::new),
            sha512: (mask & LFR_HASH_SHA512 != 0).then(Sha512::new),
            md5: (mask & LFR_HASH_MD5 != 0).then(Md5::new),
            crc32: (mask & LFR_HASH_CRC32 != 0).then(crc32fast::Hasher::new),
            blake3: (mask & LFR_HASH_BLAKE3 != 0).then(blake3::Hasher::new),
            xxh3: (mask & (LFR_HASH_XXH3 | LFR_HASH_XXH128) != 0)
                .then(xxhash_rust::xxh3::Xxh3::new),
        }
    }

    fn update(&mut self, slice: &[u8]) {
        // All enabled algorithms consume the same logical bytes in file order.
        if let Some(h) = self.sha1.as_mut() {
            h.update(slice);
        }
        if let Some(h) = self.sha256.as_mut() {
            h.update(slice);
        }
        if let Some(h) = self.sha512.as_mut() {
            h.update(slice);
        }

        // Update the remaining digests once per input slice.
        if let Some(h) = self.md5.as_mut() {
            h.update(slice);
        }
        if let Some(c) = self.crc32.as_mut() {
            c.update(slice);
        }
        if let Some(h) = self.blake3.as_mut() {
            h.update(slice);
        }
        if let Some(h) = self.xxh3.as_mut() {
            h.update(slice);
        }
    }

    fn finish(self) -> String {
        // Finalize into fixed-size digests. Both xxHash outputs share one state.
        let sha1 = self.sha1.map(Digest::finalize);
        let sha256 = self.sha256.map(Digest::finalize);
        let sha512 = self.sha512.map(Digest::finalize);
        let md5 = self.md5.map(Digest::finalize);
        let crc32 = self.crc32.map(|h| h.finalize().to_be_bytes());
        let blake3 = self.blake3.map(|h| h.finalize());
        let xxh3 = self
            .xxh3
            .as_ref()
            .filter(|_| self.mask & LFR_HASH_XXH3 != 0)
            .map(|h| h.digest().to_be_bytes());
        let xxh128 = self
            .xxh3
            .as_ref()
            .filter(|_| self.mask & LFR_HASH_XXH128 != 0)
            .map(|h| h.digest128().to_be_bytes());

        // Keep the field order and numeric byte order used by both ABIs.
        let fields: [(&str, Option<&[u8]>); 8] = [
            ("SHA1", sha1.as_deref()),
            ("SHA256", sha256.as_deref()),
            ("SHA512", sha512.as_deref()),
            ("MD5", md5.as_deref()),
            ("CRC32", crc32.as_ref().map(|v| v.as_slice())),
            ("BLAKE3", blake3.as_ref().map(|v| v.as_bytes().as_slice())),
            ("XxHash3", xxh3.as_ref().map(|v| v.as_slice())),
            ("XxHash128", xxh128.as_ref().map(|v| v.as_slice())),
        ];

        // Reserve the exact size including '=' and tabs, without a trailing tab.
        let enabled = fields
            .into_iter()
            .filter_map(|(name, bytes)| bytes.map(|v| (name, v)));
        let len = enabled
            .clone()
            .map(|(name, bytes)| name.len() + 2 + bytes.len() * 2)
            .sum::<usize>()
            .saturating_sub(1);
        let mut output = String::with_capacity(len);
        for (name, bytes) in enabled {
            append_hash(&mut output, name, bytes);
        }
        output
    }
}
