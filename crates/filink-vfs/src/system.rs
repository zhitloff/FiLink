//! Local-PC backend used by the host's own file panel.
//!
//! Unlike [`SharedVfs`](crate::SharedVfs), which exposes only directories
//! explicitly shared with peers, this backend lets the person at the host PC
//! browse the whole machine: on Windows `/` lists the available drive letters
//! (`/C`, `/D`, …), elsewhere `/` is the filesystem root. The resumable
//! transfer staging folder `/.filink-parts` is kept in a private directory
//! outside the visible tree.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use filink_protocol::{
    child_path, file_name_of, normalize_virtual_path, parent_of, BrowseResponse, EntryKind,
    FileEntry, MAX_PAGE_SIZE,
};
use tokio::io::AsyncSeekExt;

use crate::local::{entry_from_metadata, map_io, remove_dir_if_empty_or_staging};
use crate::{ReadHandle, RootEntry, Vfs, VfsError, WriteHandle};

const PARTS_DIR: &str = "/.filink-parts";
const PARTS_PREFIX: &str = "/.filink-parts/";

/// Backend exposing the complete local filesystem to its own user.
pub struct SystemVfs {
    /// Physical folder backing virtual `/.filink-parts/`.
    parts_root: PathBuf,
}

impl SystemVfs {
    pub fn new(parts_root: impl Into<PathBuf>) -> Self {
        Self {
            parts_root: parts_root.into(),
        }
    }

    pub fn parts_root(&self) -> &Path {
        &self.parts_root
    }

    /// Convert a physical local path into the virtual path used by the local
    /// panel (for example `C:\Users\Paul` becomes `/C/Users/Paul` on Windows,
    /// `/home/paul` on Unix). Relative paths are resolved against the current
    /// directory.
    pub fn virtual_path(path: &Path) -> Result<String, VfsError> {
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        #[cfg(windows)]
        {
            let text = absolute.to_string_lossy();
            let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
            let bytes = text.as_bytes();
            if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
                return Err(VfsError::InvalidPath(format!(
                    "path has no drive letter: {text}"
                )));
            }
            let drive = (bytes[0] as char).to_ascii_uppercase();
            let rest = text[2..].replace('\\', "/");
            let rest = rest.trim_matches('/');
            if rest.is_empty() {
                Ok(format!("/{drive}"))
            } else {
                Ok(format!("/{drive}/{rest}"))
            }
        }
        #[cfg(not(windows))]
        {
            Ok(absolute.to_string_lossy().replace('\\', "/"))
        }
    }

    fn is_parts_path(normalized: &str) -> bool {
        normalized == PARTS_DIR || normalized.starts_with(PARTS_PREFIX)
    }

    fn parts_path(&self, normalized: &str) -> PathBuf {
        let rest = normalized
            .strip_prefix(PARTS_PREFIX)
            .unwrap_or("")
            .trim_start_matches('/');
        let mut path = self.parts_root.clone();
        if !rest.is_empty() {
            for segment in rest.split('/') {
                if !segment.is_empty() {
                    path.push(segment);
                }
            }
        }
        path
    }

    /// Resolve a normalized virtual path to its physical location. `None`
    /// means the synthetic drive-list root used on Windows.
    fn locate(&self, normalized: &str) -> Result<Option<PathBuf>, VfsError> {
        if Self::is_parts_path(normalized) {
            return Ok(Some(self.parts_path(normalized)));
        }

        #[cfg(windows)]
        {
            if normalized == "/" {
                return Ok(None);
            }
            let rest = normalized.trim_start_matches('/');
            let (first, tail) = match rest.split_once('/') {
                Some((first, tail)) => (first, Some(tail)),
                None => (rest, None),
            };
            let bytes = first.as_bytes();
            if bytes.len() != 1 || !bytes[0].is_ascii_alphabetic() {
                return Err(VfsError::InvalidPath(
                    "expected a drive letter (for example /C)".into(),
                ));
            }
            let drive = (bytes[0] as char).to_ascii_uppercase();
            let root = PathBuf::from(format!("{drive}:\\"));
            if !root.exists() {
                return Err(VfsError::NotFound);
            }
            let mut path = root;
            if let Some(tail) = tail {
                for segment in tail.split('/') {
                    if !segment.is_empty() {
                        path.push(segment);
                    }
                }
            }
            Ok(Some(path))
        }

        #[cfg(not(windows))]
        {
            let _ = normalized;
            Ok(Some(PathBuf::from(normalized)))
        }
    }

    fn locate_existing(&self, normalized: &str) -> Result<PathBuf, VfsError> {
        match self.locate(normalized)? {
            Some(path) => Ok(path),
            None => Err(VfsError::NotFound),
        }
    }

    fn resolve_parent(&self, normalized: &str) -> Result<(PathBuf, String), VfsError> {
        let parent = parent_of(normalized).ok_or(VfsError::PermissionDenied)?;
        let name = file_name_of(normalized).to_string();
        if name.is_empty() || name == "/" {
            return Err(VfsError::InvalidPath("empty file name".into()));
        }
        let parent_path = self.locate_existing(&parent)?;
        Ok((parent_path, name))
    }

    fn display_name(normalized: &str) -> String {
        #[cfg(windows)]
        {
            let rest = normalized.trim_start_matches('/');
            if !rest.is_empty()
                && !rest.contains('/')
                && rest.len() == 1
                && rest.as_bytes()[0].is_ascii_alphabetic()
            {
                return format!("{}:", rest.to_ascii_uppercase());
            }
        }
        file_name_of(normalized).to_string()
    }

    fn is_filesystem_root(path: &Path) -> bool {
        path.parent().is_none()
    }

    #[cfg(windows)]
    fn drive_entries() -> Vec<FileEntry> {
        let mut entries = Vec::new();
        for letter in 'A'..='Z' {
            let root = PathBuf::from(format!("{letter}:\\"));
            let Ok(metadata) = std::fs::metadata(&root) else {
                continue;
            };
            if !metadata.is_dir() {
                continue;
            }
            entries.push(FileEntry {
                name: format!("{letter}:"),
                path: format!("/{letter}"),
                kind: EntryKind::Directory,
                size: 0,
                modified: modified_ms(&metadata),
                hidden: false,
                readonly: metadata.permissions().readonly(),
            });
        }
        entries
    }

    #[cfg(not(windows))]
    fn drive_entries() -> Vec<FileEntry> {
        Vec::new()
    }

    async fn browse_root(&self, offset: u64, limit: u32) -> Result<BrowseResponse, VfsError> {
        let entries = Self::drive_entries();
        paginate(entries, "/".to_string(), None, offset, limit)
    }
}

fn paginate(
    mut entries: Vec<FileEntry>,
    path: String,
    parent: Option<String>,
    offset: u64,
    limit: u32,
) -> Result<BrowseResponse, VfsError> {
    entries.sort_by(|a, b| {
        let a_dir = a.kind == EntryKind::Directory;
        let b_dir = b.kind == EntryKind::Directory;
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name))
    });
    let total = entries.len() as u64;
    let limit = limit.clamp(1, MAX_PAGE_SIZE) as usize;
    let start = (offset as usize).min(entries.len());
    let end = (start + limit).min(entries.len());
    let page = entries.drain(start..end).collect();
    Ok(BrowseResponse {
        path,
        parent,
        entries: page,
        total,
        offset,
        limit: limit as u32,
    })
}

#[async_trait]
impl Vfs for SystemVfs {
    fn roots(&self) -> Vec<RootEntry> {
        #[cfg(windows)]
        {
            return Self::drive_entries()
                .into_iter()
                .map(|entry| RootEntry {
                    path: entry.path,
                    name: entry.name,
                    writable: !entry.readonly,
                })
                .collect();
        }
        #[cfg(not(windows))]
        {
            vec![RootEntry {
                name: "/".to_string(),
                path: "/".to_string(),
                writable: true,
            }]
        }
    }

    async fn browse(
        &self,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, VfsError> {
        let norm = normalize_virtual_path(path)?;

        #[cfg(windows)]
        if norm == "/" {
            return self.browse_root(offset, limit).await;
        }
        let dir = self.locate_existing(&norm)?;
        let meta = tokio::fs::metadata(&dir).await.map_err(map_io)?;
        if !meta.is_dir() {
            return Err(VfsError::NotADirectory);
        }

        let mut entries: Vec<FileEntry> = Vec::new();
        let mut reader = tokio::fs::read_dir(&dir).await.map_err(map_io)?;
        while let Some(entry) = reader.next_entry().await.map_err(map_io)? {
            let name = entry.file_name().to_string_lossy().to_string();
            // `.filink-*` is reserved for internal staging (resumable transfer
            // parts); it is never shown in listings.
            if name.starts_with(".filink-") {
                continue;
            }
            let file_type = entry.file_type().await.map_err(map_io)?;
            let metadata = match entry.metadata().await {
                Ok(md) => md,
                Err(_) => continue,
            };
            let kind = if file_type.is_symlink() {
                EntryKind::Symlink
            } else if file_type.is_dir() {
                EntryKind::Directory
            } else {
                EntryKind::File
            };
            let child = child_path(&norm, &name);
            entries.push(entry_from_metadata(&name, &child, kind, &metadata));
        }

        paginate(entries, norm.clone(), parent_of(&norm), offset, limit)
    }

    async fn metadata(&self, path: &str) -> Result<FileEntry, VfsError> {
        let norm = normalize_virtual_path(path)?;
        #[cfg(windows)]
        if norm == "/" {
            return Ok(FileEntry {
                name: "/".to_string(),
                path: "/".to_string(),
                kind: EntryKind::Directory,
                size: 0,
                modified: None,
                hidden: false,
                readonly: true,
            });
        }
        let target = self.locate_existing(&norm)?;
        let metadata = tokio::fs::symlink_metadata(&target).await.map_err(map_io)?;
        let file_type = metadata.file_type();
        let kind = if file_type.is_symlink() {
            EntryKind::Symlink
        } else if file_type.is_dir() {
            EntryKind::Directory
        } else {
            EntryKind::File
        };
        let name = Self::display_name(&norm);
        Ok(entry_from_metadata(&name, &norm, kind, &metadata))
    }

    async fn open_read(&self, path: &str) -> Result<ReadHandle, VfsError> {
        let norm = normalize_virtual_path(path)?;
        let target = self.locate_existing(&norm)?;
        let file = tokio::fs::File::open(&target).await.map_err(map_io)?;
        Ok(Box::new(file))
    }

    async fn open_write(&self, path: &str, offset: u64) -> Result<WriteHandle, VfsError> {
        let norm = normalize_virtual_path(path)?;
        let (parent, name) = self.resolve_parent(&norm)?;
        let target = parent.join(&name);

        if offset == 0 {
            let file = tokio::fs::File::create(&target).await.map_err(map_io)?;
            return Ok(Box::new(file));
        }

        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .await
            .map_err(map_io)?;
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(map_io)?;
        Ok(Box::new(file))
    }

    async fn create_dir(&self, path: &str) -> Result<(), VfsError> {
        let norm = normalize_virtual_path(path)?;
        if norm == PARTS_DIR {
            return tokio::fs::create_dir(&self.parts_root)
                .await
                .map_err(map_io);
        }
        let (parent, name) = self.resolve_parent(&norm)?;
        tokio::fs::create_dir(parent.join(name))
            .await
            .map_err(map_io)
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        let from_norm = normalize_virtual_path(from)?;
        let to_norm = normalize_virtual_path(to)?;
        if from_norm == "/"
            || to_norm == "/"
            || from_norm == PARTS_DIR
            || to_norm == PARTS_DIR
        {
            return Err(VfsError::PermissionDenied);
        }
        let source = self.locate_existing(&from_norm)?;
        let target = self.locate_existing(&to_norm)?;
        if Self::is_filesystem_root(&source) || Self::is_filesystem_root(&target) {
            return Err(VfsError::PermissionDenied);
        }
        if target.exists() {
            return Err(VfsError::AlreadyExists);
        }
        tokio::fs::rename(source, target).await.map_err(map_io)
    }

    async fn remove(&self, path: &str) -> Result<(), VfsError> {
        let norm = normalize_virtual_path(path)?;
        if norm == "/" || norm == PARTS_DIR {
            return Err(VfsError::PermissionDenied);
        }
        let target = self.locate_existing(&norm)?;
        if Self::is_filesystem_root(&target) {
            return Err(VfsError::PermissionDenied);
        }
        let metadata = tokio::fs::symlink_metadata(&target).await.map_err(map_io)?;
        if metadata.is_dir() {
            remove_dir_if_empty_or_staging(&target).await.map_err(map_io)
        } else {
            tokio::fs::remove_file(&target).await.map_err(map_io)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "filink-system-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn virtual_path(path: &Path) -> String {
        SystemVfs::virtual_path(path).unwrap()
    }

    #[tokio::test]
    async fn browses_writes_and_hides_staging() {
        let base = temp_dir("tree");
        let folder = base.join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("hello.txt"), b"hi").unwrap();

        let parts = base.join("private-parts");
        let vfs = SystemVfs::new(&parts);
        let folder_v = virtual_path(&folder);

        // The whole PC tree is reachable, not only shared roots.
        let page = vfs.browse(&folder_v, 0, 10).await.unwrap();
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].name, "hello.txt");

        let meta = vfs.metadata(&format!("{folder_v}/hello.txt")).await.unwrap();
        assert_eq!(meta.name, "hello.txt");

        // Writes work anywhere the OS allows them.
        let created = format!("{folder_v}/new.txt");
        let mut writer = vfs.open_write(&created, 0).await.unwrap();
        use tokio::io::AsyncWriteExt;
        writer.write_all(b"data").await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);
        assert_eq!(std::fs::read(folder.join("new.txt")).unwrap(), b"data");
        vfs.remove(&created).await.unwrap();
        assert!(!folder.join("new.txt").exists());
        vfs.remove(&format!("{folder_v}/hello.txt")).await.unwrap();
        assert!(!folder.join("hello.txt").exists());

        // Staging lives in its private directory and is not visible in the tree.
        vfs.create_dir(PARTS_DIR).await.unwrap();
        let part = format!("{PARTS_PREFIX}dl-test.part");
        let mut writer = vfs.open_write(&part, 0).await.unwrap();
        writer.write_all(b"part").await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);
        assert_eq!(std::fs::read(parts.join("dl-test.part")).unwrap(), b"part");
        assert!(vfs.metadata(&part).await.is_ok());
        let listing = vfs.browse(&folder_v, 0, 10).await.unwrap();
        assert!(listing.entries.iter().all(|e| !e.name.starts_with(".filink-")));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn root_and_traversal_are_safe() {
        let base = temp_dir("safe");
        let vfs = SystemVfs::new(base.join("parts"));
        let root = vfs.browse("/", 0, 100).await.unwrap();
        assert_eq!(root.path, "/");
        assert!(root.parent.is_none());
        assert!(matches!(
            vfs.browse("/../", 0, 10).await,
            Err(VfsError::InvalidPath(_))
        ));
        #[cfg(windows)]
        {
            assert!(!root.entries.is_empty(), "at least the system drive is listed");
            assert!(matches!(
                vfs.remove("/").await,
                Err(VfsError::PermissionDenied)
            ));
            // Drive roots cannot be removed either.
            let drive = &root.entries[0].path;
            assert!(matches!(
                vfs.remove(drive).await,
                Err(VfsError::PermissionDenied)
            ));
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
