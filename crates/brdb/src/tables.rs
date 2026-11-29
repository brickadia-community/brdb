use crate::{
    compression::{MAX_UNCOMPRESSED_SIZE, decompress},
    errors::BrFsError,
};

#[derive(Clone, Debug)]
pub struct BrBlob {
    pub blob_id: i64,
    pub compression: i64,
    pub size_uncompressed: i64,
    pub size_compressed: i64,
    pub delta_base_id: Option<i64>, // always null
    pub hash: Vec<u8>,
    pub content: Vec<u8>,
}

impl BrBlob {
    /// Get the BLAKE3 hash of the given content.
    pub fn hash(content: &[u8]) -> [u8; 32] {
        *blake3::hash(content).as_bytes()
    }

    /// Read (and decompress) the content of a blob in the brdb filesystem.
    pub fn read(self) -> Result<Vec<u8>, BrFsError> {
        // The sizes come from the file: refuse a negative or oversized one
        // before anything is allocated for it (`-1 as usize` is usize::MAX).
        let declared = |name: &str, size: i64| {
            usize::try_from(size)
                .ok()
                .filter(|size| *size <= MAX_UNCOMPRESSED_SIZE)
                .ok_or_else(|| BrFsError::InvalidDeclaredSize {
                    name: name.to_string(),
                    size,
                    max: MAX_UNCOMPRESSED_SIZE,
                })
        };
        let size_uncompressed = declared("uncompressed content", self.size_uncompressed)?;

        let content = if self.compression == 0 {
            self.content
        } else {
            // Ensure blob compressed content length is correct
            let size_compressed = declared("compressed content", self.size_compressed)?;
            if self.content.len() != size_compressed {
                return Err(BrFsError::InvalidSize {
                    name: "compressed content".to_string(),
                    found: self.content.len(),
                    expected: size_compressed,
                });
            }

            // Decompress the content
            decompress(&self.content, size_uncompressed).map_err(BrFsError::Decompress)?
        };

        // Verify the size of the decompressed content
        if content.len() != size_uncompressed {
            return Err(BrFsError::InvalidSize {
                name: "uncompressed content".to_string(),
                found: content.len(),
                expected: size_uncompressed,
            });
        }

        let hash = Self::hash(&content);

        // Verify the hash of the decompressed content
        if hash != self.hash.as_slice() {
            return Err(BrFsError::InvalidHash {
                found: hash.to_vec(),
                expected: self.hash,
            });
        }

        Ok(content)
    }
}

#[derive(Default, Clone, Debug)]
pub struct BrRevision {
    pub revision_id: i64,
    pub description: String,
    pub created_at: i64,
}

#[derive(Default, Clone, Debug)]
pub struct BrFolder {
    pub folder_id: i64,
    pub parent_id: Option<i64>, // references folder_id
    pub name: String,
    pub created_at: i64,
    pub deleted_at: Option<i64>,
}

#[derive(Default, Clone, Debug)]

pub struct BrFile {
    pub file_id: i64,
    pub parent_id: Option<i64>, // references folders(folder_id),
    pub name: String,
    pub content_id: Option<i64>,
    pub created_at: i64,
    pub deleted_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::BrBlob;
    use crate::{
        compression::{MAX_UNCOMPRESSED_SIZE, compress},
        errors::BrFsError,
    };

    /// A zstd blob of `content` that declares `size_uncompressed`.
    fn blob(content: &[u8], size_uncompressed: i64) -> BrBlob {
        let compressed = compress(content, 3).unwrap();
        BrBlob {
            blob_id: 1,
            compression: 1,
            size_uncompressed,
            size_compressed: compressed.len() as i64,
            delta_base_id: None,
            hash: BrBlob::hash(content).to_vec(),
            content: compressed,
        }
    }

    #[test]
    fn blob_reads_its_declared_size() {
        let content = vec![7u8; 1000];
        assert_eq!(blob(&content, 1000).read().unwrap(), content);
    }

    #[test]
    fn blob_refuses_negative_size() {
        // `-1 as usize` asked zstd for usize::MAX bytes, which panicked.
        let err = blob(b"brick", -1).read().unwrap_err();
        assert!(
            matches!(err, BrFsError::InvalidDeclaredSize { size: -1, .. }),
            "{err}"
        );
    }

    #[test]
    fn blob_refuses_size_over_limit() {
        // Before the limit, a declared 2^40 allocated a terabyte and aborted.
        for size in [MAX_UNCOMPRESSED_SIZE as i64 + 1, 1 << 40, i64::MAX] {
            let err = blob(b"brick", size).read().unwrap_err();
            assert!(
                matches!(err, BrFsError::InvalidDeclaredSize { .. }),
                "{err}"
            );
        }
        let mut negative = blob(b"brick", 5);
        negative.size_compressed = -1;
        let err = negative.read().unwrap_err();
        assert!(
            matches!(err, BrFsError::InvalidDeclaredSize { size: -1, .. }),
            "{err}"
        );
    }

    #[test]
    fn blob_never_expands_past_its_declared_size() {
        // Content that expands to more than it declares is refused by zstd,
        // which writes into a buffer of the declared size only.
        for declared in [0, 1, 999] {
            let err = blob(&[7u8; 1000], declared).read().unwrap_err();
            assert!(matches!(err, BrFsError::Decompress(_)), "{err}");
        }
    }

    #[cfg(feature = "brdb")]
    #[test]
    fn world_blob_over_limit_is_refused() {
        use crate::{BrFsReader, Brdb};
        // The audit's huge.brdb and negative.brdb: a blob row whose declared
        // size is 2^40 or -1, read through a world's reader.
        let db = Brdb::new_memory().unwrap();
        for size in [1i64 << 40, -1] {
            let id = db.insert_blob_row(blob(b"brick", size)).unwrap();
            let err = db.find_blob(id).unwrap().read().unwrap_err();
            assert!(
                matches!(err, BrFsError::InvalidDeclaredSize { .. }),
                "{err}"
            );
        }
    }
}
