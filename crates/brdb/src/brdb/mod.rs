use std::{collections::HashMap, path::Path};

use indexmap::IndexMap;
use rusqlite::{Connection, config::DbConfig, limits::Limit, params};

use crate::{
    BrFsReader, IntoReader, World,
    compression::{MAX_UNCOMPRESSED_SIZE, compress},
    errors::{BrError, BrFsError},
    fs::{BrFs, MAX_FOLDER_DEPTH, fold_tree, now},
    pending::BrPendingFs,
    tables::{BrBlob, BrFile, BrFolder},
};

mod errors;
pub use errors::*;
mod reader;

pub struct Brdb {
    pub conn: Connection,
}

pub const REQUIRED_TABLES: [&str; 4] = ["blobs", "revisions", "folders", "files"];
pub const BRDB_SQLITE_SCHEMA: &str = include_str!("./brdb.sql");

/// Apply SQLite's advice for opening a database file that may have been
/// crafted ("Untrusted SQLite Database Files" in
/// <https://www.sqlite.org/security.html>), before the file's schema is read:
///
/// - defensive mode, so that SQL can't corrupt the file through its internals;
/// - `trusted_schema` off, so that views, triggers and generated columns in
///   the file's own schema can't call functions with side effects;
/// - `cell_size_check` on, to find corrupt pages before they are used;
/// - `mmap_size` 0, so that pages are read, not mapped;
/// - a length limit on strings and blobs, so that a generated column such as
///   `zeroblob(1000000000)` can't allocate gigabytes on every read. No blob
///   holds more than its expanded size, which is limited to
///   [`MAX_UNCOMPRESSED_SIZE`].
fn harden(conn: &Connection) -> Result<(), BrdbError> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.pragma_update(None, "cell_size_check", true)?;
    conn.pragma_update(None, "mmap_size", 0)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_UNCOMPRESSED_SIZE as i32)?;
    Ok(())
}

impl Brdb {
    /// Open a new in-memory BRDB database.
    pub fn new_memory() -> Result<Self, BrdbError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(BRDB_SQLITE_SCHEMA)?;
        let db = Self { conn };
        db.ensure_tables_exist()?;
        db.create_revision("Initial Revision", now())?;
        Ok(db)
    }

    /// Create a new BRDB database at the specified path.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, BrdbError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(BRDB_SQLITE_SCHEMA)?;
        let db = Self { conn };
        db.ensure_tables_exist()?;
        db.create_revision("Initial Revision", now())?;
        Ok(db)
    }

    /// Open an existing BRDB database at the specified path.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, BrdbError> {
        let db = Self {
            conn: Connection::open(path)?,
        };
        db.ensure_tables_exist()?;
        Ok(db)
    }

    /// Open a BRDB database from an in-memory byte buffer in read-only mode.
    ///
    /// Loads via `sqlite3_deserialize` instead of a file VFS, for targets
    /// without a filesystem (e.g. wasm).
    #[cfg(feature = "wasm")]
    pub fn from_bytes(data: &[u8]) -> Result<Self, BrdbError> {
        let mut conn = Connection::open_in_memory()?;
        conn.deserialize_read_exact(rusqlite::MAIN_DB, std::io::Cursor::new(data), data.len(), true)?;
        harden(&conn)?;
        let db = Self { conn };
        db.ensure_tables_exist()?;
        Ok(db)
    }

    /// Open an existing BRDB database at the specified path in read-only mode,
    /// with SQLite's settings for a database that may have been crafted (see
    /// `harden`), as a world from someone else may be.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self, BrdbError> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        harden(&conn)?;
        let db = Self { conn };
        db.ensure_tables_exist()?;
        Ok(db)
    }

    /// Create or open a BRDB database at the specified path.
    pub fn new(path: impl AsRef<Path>) -> Result<Self, BrdbError> {
        let path = path.as_ref();
        if path.exists() {
            Self::open(path)
        } else {
            Self::create(path)
        }
    }

    /// Write a pending operation to the BRDB filesystem.
    pub fn write_pending(
        &self,
        description: impl AsRef<str>,
        pending: BrPendingFs,
    ) -> Result<(), BrError> {
        let fs = self.tree()?;
        fs.write_pending(description.as_ref(), self, pending, Some(14))?;
        Ok(())
    }

    // Convert a Brdb to a filled out pending filesystem
    pub fn to_pending(&self) -> Result<BrPendingFs, BrError> {
        let reader = self.into_reader();
        Ok(reader.get_fs()?.to_pending(&*reader)?)
    }

    // Convert a Brdb to a partial pending filesystem, for patching
    // specific files inside
    pub fn to_pending_patch(&self) -> Result<BrPendingFs, BrError> {
        let reader = self.into_reader();
        Ok(reader.get_fs()?.to_pending(&*reader)?)
    }

    /// Save a world to the BRDB database.
    pub fn save(&self, description: impl AsRef<str>, world: &World) -> Result<(), BrError> {
        self.write_pending(description.as_ref(), world.to_unsaved()?.to_pending()?)?;
        Ok(())
    }

    /// Ensure that all required tables exist in the database.
    fn ensure_tables_exist(&self) -> Result<(), BrdbError> {
        for t in &REQUIRED_TABLES {
            if !self.conn.table_exists(None, *t)? {
                return Err(BrdbError::MissingTable(t));
            }
        }
        Ok(())
    }

    /// Obtain the SQLite schema of the BRDB database as a string.
    pub fn sqlite_schema(&self) -> Result<String, BrdbError> {
        let schemas = self
            .conn
            .prepare("SELECT sql FROM sqlite_schema")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(format!("{}", schemas.join("\n")))
    }

    /// Insert a new folder into the database.
    pub fn insert_folder(
        &self,
        name: &str,
        parent_id: Option<i64>,
        created_at: i64,
    ) -> Result<i64, BrdbError> {
        self.conn.execute(
            "INSERT INTO folders (name, parent_id, created_at)
            VALUES (?1, ?2, ?3);",
            params![name, parent_id, created_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Insert a new file into the database, linking it to a content blob.
    pub fn insert_file(
        &self,
        name: &str,
        parent_id: Option<i64>,
        content_id: i64,
        created_at: i64,
    ) -> Result<i64, BrdbError> {
        self.conn.execute(
            "INSERT INTO files (name, parent_id, content_id, created_at)
            VALUES (?1, ?2, ?3, ?4);",
            params![name, parent_id, content_id, created_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Insert a new blob into the database, compressing it if a zstd level is specified.
    pub fn insert_blob(
        &self,
        mut content: Vec<u8>,
        hash: [u8; 32],
        zstd_level: Option<i32>,
    ) -> Result<i64, BrdbError> {
        if let Some(existing) = self.find_blob_by_hash(content.len(), &hash)? {
            return Ok(existing.blob_id);
        }
        let size_uncompressed = content.len() as i64;
        let mut size_compressed = size_uncompressed;
        let mut compression = 0;

        // Compress the content if a zstd level is specified
        if let Some(zstd_level) = zstd_level {
            let compressed = compress(&content, zstd_level).map_err(BrFsError::Compress)?;
            if (compressed.len() as i64) < size_uncompressed {
                size_compressed = compressed.len() as i64;
                compression = 1;
                content = compressed;
            }
        }

        Ok(self.insert_blob_row(BrBlob {
            blob_id: -1,
            compression,
            size_uncompressed,
            size_compressed,
            delta_base_id: None,
            hash: hash.to_vec(),
            content,
        })?)
    }

    /// Insert a new blob into the database, ignoring the id
    pub fn insert_blob_row(&self, blob: BrBlob) -> Result<i64, BrdbError> {
        self.conn.execute(
            "INSERT INTO blobs (compression, size_uncompressed, size_compressed, delta_base_id, hash, content)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
            params![
                blob.compression,
                blob.size_uncompressed,
                blob.size_compressed,
                blob.delta_base_id,
                blob.hash,
                blob.content
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Check if a blob with the given hash exists in the database.
    pub fn find_blob_by_hash(&self, size: usize, hash: &[u8]) -> Result<Option<BrBlob>, BrdbError> {
        let res = self.conn
            .query_one(
                "SELECT blob_id, compression, size_uncompressed, size_compressed, delta_base_id, hash, content
                FROM blobs
                WHERE hash = ?1 AND size_uncompressed = ?2
                LIMIT 1;",
                params![hash, size as i64],
                |row| {
                    Ok(BrBlob {
                        blob_id: row.get(0)?,
                        compression: row.get(1)?,
                        size_uncompressed: row.get(2)?,
                        size_compressed: row.get(3)?,
                        delta_base_id: row.get(4)?,
                        hash: row.get(5)?,
                        content: row.get(6)?,
                    })
                },
            );
        match res {
            Ok(blob) => Ok(Some(blob)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(BrdbError::Sqlite(e)),
        }
    }

    /// Create a new revision in the database with the given description and timestamp.
    pub fn create_revision(&self, description: &str, created_at: i64) -> Result<i64, BrdbError> {
        self.conn.execute(
            "INSERT INTO revisions (description, created_at)
            VALUES (?1, ?2);",
            params![description, created_at],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Mark a file as deleted by setting its `deleted_at` timestamp.
    pub fn delete_file(&self, file_id: i64, deleted_at: i64) -> Result<(), BrdbError> {
        self.conn.execute(
            "UPDATE files SET deleted_at = ?2 WHERE file_id = ?1;",
            params![file_id, deleted_at],
        )?;
        Ok(())
    }

    /// Mark a folder as deleted by setting its `deleted_at` timestamp.
    pub fn delete_folder(&self, folder_id: i64, deleted_at: i64) -> Result<(), BrdbError> {
        self.conn.execute(
            "UPDATE folders SET deleted_at = ?2 WHERE folder_id = ?1;",
            params![folder_id, deleted_at],
        )?;
        Ok(())
    }

    /// The folders and files not deleted, each folder's subfolders first and
    /// then its files.
    fn tree(&self) -> Result<BrFs, BrFsError> {
        fold_tree(
            None,
            MAX_FOLDER_DEPTH,
            |parent| self.subfolders(parent.as_ref()),
            |parent, dirs| self.close_folder(parent, dirs),
        )
    }

    fn subfolders(&self, parent: Option<&BrFolder>) -> Result<Vec<Option<BrFolder>>, BrFsError> {
        let (parent_query, params) = if let Some(p) = parent {
            ("= ?1", params![p.folder_id])
        } else {
            ("IS NULL", params![])
        };
        let dirs = self
            .conn
            .prepare(&format!(
                "SELECT name, folder_id, parent_id, created_at, deleted_at
                FROM folders
                WHERE parent_id {parent_query} AND deleted_at IS NULL
                ORDER BY name;"
            ))?
            .query_map(params, |row| {
                Ok(BrFolder {
                    name: row.get(0)?,
                    folder_id: row.get(1)?,
                    parent_id: row.get(2)?,
                    created_at: row.get(3)?,
                    deleted_at: row.get(4)?,
                })
            })?
            .map(|dir| dir.map(Some))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(dirs)
    }

    fn close_folder(&self, parent: Option<BrFolder>, dirs: Vec<BrFs>) -> Result<BrFs, BrFsError> {
        let mut children = IndexMap::new();

        for dir in dirs {
            children.insert(dir.name(), dir);
        }

        if let Some(parent) = parent.as_ref() {
            let files = self
                .conn
                .prepare(
                    "SELECT name, file_id, parent_id, content_id, created_at, deleted_at
                    FROM files
                    WHERE parent_id = ?1 AND deleted_at IS NULL
                    ORDER BY name;",
                )?
                .query_map(params![parent.folder_id], |row| {
                    let name: String = row.get(0)?;
                    Ok((
                        name.clone(),
                        BrFs::File(BrFile {
                            name,
                            file_id: row.get(1)?,
                            parent_id: row.get(2)?,
                            content_id: row.get(3)?,
                            created_at: row.get(4)?,
                            deleted_at: row.get(5)?,
                        }),
                    ))
                })?
                .collect::<Result<HashMap<_, _>, _>>()?;
            children.extend(files);
        }

        Ok(match parent {
            Some(p) => BrFs::Folder(p, children),
            None => BrFs::Root(children),
        })
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::{Connection, config::DbConfig, limits::Limit};

    use super::{BRDB_SQLITE_SCHEMA, Brdb};
    use crate::{
        BrFsReader, compression::MAX_UNCOMPRESSED_SIZE, errors::BrFsError, fs::MAX_FOLDER_DEPTH,
    };

    /// A world file whose blob content is a generated column of 300 MB of
    /// zeros, made on every read when the file's schema is trusted.
    fn zeroblob_world(path: &std::path::Path) {
        let conn = Connection::open(path).unwrap();
        let schema = BRDB_SQLITE_SCHEMA.replacen(
            "content BLOB",
            "content BLOB GENERATED ALWAYS AS (zeroblob(300000000)) VIRTUAL",
            1,
        );
        conn.execute_batch(&schema).unwrap();
        conn.execute(
            "INSERT INTO blobs (compression, size_uncompressed, size_compressed, hash) VALUES (0, 1, 1, x'00')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn readonly_worlds_are_opened_defensively() {
        let path = std::env::temp_dir().join(format!("brdb-zeroblob-{}.brdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        zeroblob_world(&path);
        let db = Brdb::open_readonly(&path).unwrap();

        assert!(db.conn.db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE).unwrap());
        assert!(!db.conn.db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA).unwrap());
        let pragma = |name| db.conn.pragma_query_value(None, name, |row| row.get::<_, i64>(0));
        assert_eq!(pragma("cell_size_check").unwrap(), 1);
        assert_eq!(pragma("mmap_size").unwrap(), 0);
        let length = db.conn.limit(Limit::SQLITE_LIMIT_LENGTH).unwrap();
        assert_eq!(length, MAX_UNCOMPRESSED_SIZE as i32);

        // The 300 MB generated blob is over the length limit.
        let err = db.find_blob(1).unwrap_err();
        assert!(err.to_string().contains("too big"), "{err}");

        drop(db);
        std::fs::remove_file(&path).unwrap();
    }

    /// A world whose folders form one chain `depth` deep, each the only child
    /// of the one before, with a file in the deepest.
    fn folder_chain(depth: usize) -> Brdb {
        let db = Brdb::new_memory().unwrap();
        db.conn
            .execute(
                "WITH RECURSIVE chain(id) AS (SELECT 1 UNION ALL SELECT id + 1 FROM chain WHERE id < ?1)
                INSERT INTO folders (folder_id, parent_id, name, created_at)
                SELECT id, NULLIF(id - 1, 0), 'a', 0 FROM chain",
                [depth as i64],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO files (parent_id, name, created_at) VALUES (?1, 'file', 0)",
                [depth as i64],
            )
            .unwrap();
        db
    }

    #[test]
    fn a_deep_chain_of_folders_is_refused() {
        // Walking a chain of 100000 folders by recursion overflowed the stack
        // and aborted.
        let db = folder_chain(100_000);
        let err = db.get_fs().unwrap_err();
        assert!(matches!(err, BrFsError::TooDeep(MAX_FOLDER_DEPTH)), "{err}");
        let err = db.to_pending().unwrap_err();
        assert!(err.to_string().contains("nested deeper"), "{err}");
    }

    #[test]
    fn folders_at_the_depth_limit_are_read() {
        let fs = folder_chain(MAX_FOLDER_DEPTH).get_fs().unwrap();
        let path = format!("{}file", "a/".repeat(MAX_FOLDER_DEPTH));
        assert!(fs.cd(&path).unwrap().is_file());
        fs.to_pending_patch().unwrap();

        let err = folder_chain(MAX_FOLDER_DEPTH + 1).get_fs().unwrap_err();
        assert!(matches!(err, BrFsError::TooDeep(MAX_FOLDER_DEPTH)), "{err}");
    }
}
