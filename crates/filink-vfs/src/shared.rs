//! Composite backend exposing several directories with per-directory access.
//!
//! Every shared directory is mounted as a virtual top-level folder. With a
//! single directory the mount is transparent (its contents live at `/`), which
//! keeps existing single-folder shares and paths working. With two or more
//! directories, `/` lists exactly those directories and requests outside them
//! are refused.
//!
//! Write permission is enforced per mount: a directory configured for
//! read-only access rejects uploads, renames and deletes from peers even
//! though the underlying physical filesystem is writable.

use std::io;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use filink_protocol::{
    file_name_of, normalize_virtual_path, parent_of, BrowseResponse, EntryKind, FileEntry,
    MAX_PAGE_SIZE,
};
use tokio::io::AsyncWriteExt;

use crate::{LocalVfs, ReadHandle, RootEntry, Vfs, VfsError, WriteHandle};

/// Root-level hidden folder holding resumable transfer parts. It is routed to
/// the first writable share (or the first share when all are read-only).
const PARTS_DIR: &str = "/.filink-parts";
const PARTS_PREFIX: &str = "/.filink-parts/";

/// Description of one mount passed to [`SharedVfs::new`].
#[derive(Debug, Clone)]
pub struct MountSpec {
    pub path: PathBuf,
    pub writable: bool,
}

impl MountSpec {
    pub fn new(path: impl Into<PathBuf>, writable: bool) -> Self {
        Self {
            path: path.into(),
            writable,
        }
    }
}

struct Mount {
    /// Unique virtual folder name at `/`.
    name: String,
    /// Public virtual path of the mount root, e.g. `/Documents`.
    mount_path: String,
    fs: LocalVfs,
    writable: bool,
}

impl Mount {
    /// Translate a public path inside this mount back into its public form.
    fn public_path(&self, relative: &str) -> String {
        if relative == "/" {
            self.mount_path.clone()
        } else {
            format!("{}{}", self.mount_path, relative)
        }
    }
}

/// Multi-root VFS: a virtual root listing the configured shared directories.
pub struct SharedVfs {
    mounts: Vec<Mount>,
    /// Index of the mount used for `/.filink-parts/...` staging files.
    staging: usize,
}

impl SharedVfs {
    /// Build a backend from the given mounts. Every directory is created if it
    /// does not exist yet, matching [`LocalVfs::new`].
    pub fn new(specs: &[MountSpec]) -> io::Result<Self> {
        if specs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "at least one shared directory is required",
            ));
        }
        let mut used_names: Vec<String> = Vec::new();
        let mut mounts = Vec::with_capacity(specs.len());
        for spec in specs {
            let name = unique_share_name(&spec.path, &mut used_names);
            let mount_path = format!("/{name}");
            // The physical backend always stays writable; access control is
            // enforced here so the local panel can edit its own read-only-for-
            // peers directories while the peer server cannot.
            let fs = LocalVfs::new(&spec.path)?;
            mounts.push(Mount {
                name,
                mount_path,
                fs,
                writable: spec.writable,
            });
        }
        let staging = mounts
            .iter()
            .position(|mount| mount.writable)
            .unwrap_or(0);
        Ok(Self { mounts, staging })
    }

    /// Single-share mode exposes the only share directly at `/`.
    fn direct(&self) -> Option<&Mount> {
        if self.mounts.len() == 1 {
            self.mounts.first()
        } else {
            None
        }
    }

    fn is_parts_path(normalized: &str) -> bool {
        normalized == PARTS_DIR || normalized.starts_with(PARTS_PREFIX)
    }

    /// Resolve a normalized virtual path to `(mount, relative_path)`.
    fn locate(&self, normalized: &str) -> Result<(&Mount, String), VfsError> {
        if self.direct().is_some() {
            let mount = &self.mounts[0];
            return Ok((mount, normalized.to_string()));
        }
        if Self::is_parts_path(normalized) {
            let mount = &self.mounts[self.staging];
            return Ok((mount, normalized.to_string()));
        }
        if normalized == "/" {
            return Err(VfsError::NotADirectory);
        }
        let rest = normalized.trim_start_matches('/');
        let (first, tail) = match rest.split_once('/') {
            Some((first, tail)) => (first, Some(tail)),
            None => (rest, None),
        };
        let mount = self
            .mounts
            .iter()
            .find(|mount| mount.name == first)
            .ok_or(VfsError::NotFound)?;
        let sub = match tail {
            Some(tail) if !tail.is_empty() => format!("/{tail}"),
            _ => "/".to_string(),
        };
        Ok((mount, sub))
    }

    fn ensure_writable(mount: &Mount) -> Result<(), VfsError> {
        if mount.writable {
            Ok(())
        } else {
            Err(VfsError::PermissionDenied)
        }
    }

    fn root_metadata(&self) -> FileEntry {
        FileEntry {
            name: "/".to_string(),
            path: "/".to_string(),
            kind: EntryKind::Directory,
            size: 0,
            modified: None,
            hidden: false,
            readonly: self.mounts.iter().all(|mount| !mount.writable),
        }
    }

    async fn browse_root(
        &self,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, VfsError> {
        let mut entries: Vec<FileEntry> = self
            .mounts
            .iter()
            .map(|mount| {
                let modified = std::fs::metadata(mount.fs.root())
                    .ok()
                    .and_then(|meta| {
                        meta.modified().ok().and_then(|time| {
                            time.duration_since(std::time::UNIX_EPOCH)
                                .ok()
                                .map(|d| d.as_millis() as u64)
                        })
                    });
                FileEntry {
                    name: mount.name.clone(),
                    path: mount.mount_path.clone(),
                    kind: EntryKind::Directory,
                    size: 0,
                    modified,
                    hidden: false,
                    // Peers use this flag to tell read-only shares apart.
                    readonly: !mount.writable,
                }
            })
            .collect();
        entries.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        let total = entries.len() as u64;
        let limit = limit.clamp(1, MAX_PAGE_SIZE) as usize;
        let start = (offset as usize).min(entries.len());
        let end = (start + limit).min(entries.len());
        let page = entries.drain(start..end).collect();
        Ok(BrowseResponse {
            path: "/".to_string(),
            parent: None,
            entries: page,
            total,
            offset,
            limit: limit as u32,
        })
    }

    fn rewrite_entry(&self, mount: &Mount, entry: &mut FileEntry, public_path: Option<&str>) {
        if let Some(path) = public_path {
            entry.path = path.to_string();
        }
        if !mount.writable {
            entry.readonly = true;
        }
    }
}

/// Turn a directory path into a unique, portable virtual folder name.
fn unique_share_name(path: &Path, used: &mut Vec<String>) -> String {
    let raw = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            // Drive root (`C:\`) or filesystem root: keep something readable.
            let text = path.display().to_string();
            let trimmed: String = text
                .chars()
                .filter(|c| !matches!(c, ':' | '/' | '\\'))
                .collect();
            if trimmed.trim().is_empty() {
                "root".to_string()
            } else {
                trimmed
            }
        });
    let mut base: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' ) || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    if base.is_empty() || base == "." || base == ".." {
        base = "share".to_string();
    }
    // `.filink-*` is reserved for staging and hidden from listings.
    if base.starts_with('.') {
        base = format!("_{}", base.trim_start_matches('.'));
    }
    let mut candidate = base.clone();
    let mut index = 2;
    while used
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&candidate))
    {
        candidate = format!("{base} ({index})");
        index += 1;
    }
    used.push(candidate.clone());
    candidate
}

#[async_trait]
impl Vfs for SharedVfs {
    fn roots(&self) -> Vec<RootEntry> {
        let direct = self.direct().is_some();
        self.mounts
            .iter()
            .map(|mount| RootEntry {
                name: mount.name.clone(),
                path: if direct {
                    "/".to_string()
                } else {
                    mount.mount_path.clone()
                },
                writable: mount.writable,
            })
            .collect()
    }

    async fn browse(
        &self,
        path: &str,
        offset: u64,
        limit: u32,
    ) -> Result<BrowseResponse, VfsError> {
        let norm = normalize_virtual_path(path)?;
        if self.direct().is_none() && norm == "/" {
            return self.browse_root(offset, limit).await;
        }
        let is_parts = Self::is_parts_path(&norm);
        let (mount, sub) = self.locate(&norm)?;
        let mut response = mount.fs.browse(&sub, offset, limit).await?;
        // The mount itself may be empty/hidden; rewrite paths into public ones.
        for entry in &mut response.entries {
            let public = if self.mounts.len() == 1 || is_parts {
                None
            } else {
                Some(mount.public_path(&entry.path))
            };
            self.rewrite_entry(mount, entry, public.as_deref());
        }
        if self.mounts.len() > 1 {
            response.path = norm.clone();
            response.parent = if is_parts {
                (norm != PARTS_DIR).then(|| "/".to_string())
            } else {
                parent_of(&norm)
            };
        }
        Ok(response)
    }

    async fn metadata(&self, path: &str) -> Result<FileEntry, VfsError> {
        let norm = normalize_virtual_path(path)?;
        if self.direct().is_none() && norm == "/" {
            return Ok(self.root_metadata());
        }
        let (mount, sub) = self.locate(&norm)?;
        if self.mounts.len() > 1 && sub == "/" {
            let mut entry = mount.fs.metadata("/").await?;
            entry.name = mount.name.clone();
            entry.path = mount.mount_path.clone();
            entry.readonly = !mount.writable;
            return Ok(entry);
        }
        let mut entry = mount.fs.metadata(&sub).await?;
        let public = if self.mounts.len() == 1 {
            None
        } else {
            Some(norm.clone())
        };
        self.rewrite_entry(mount, &mut entry, public.as_deref());
        if self.mounts.len() > 1 {
            entry.name = file_name_of(&norm).to_string();
        }
        Ok(entry)
    }

    async fn open_read(&self, path: &str) -> Result<ReadHandle, VfsError> {
        let norm = normalize_virtual_path(path)?;
        let (mount, sub) = self.locate(&norm)?;
        mount.fs.open_read(&sub).await
    }

    async fn open_write(&self, path: &str, offset: u64) -> Result<WriteHandle, VfsError> {
        let norm = normalize_virtual_path(path)?;
        let (mount, sub) = self.locate(&norm)?;
        Self::ensure_writable(mount)?;
        if self.mounts.len() > 1 && sub == "/" {
            return Err(VfsError::PermissionDenied);
        }
        mount.fs.open_write(&sub, offset).await
    }

    async fn create_dir(&self, path: &str) -> Result<(), VfsError> {
        let norm = normalize_virtual_path(path)?;
        if self.direct().is_none() && norm == "/" {
            return Err(VfsError::AlreadyExists);
        }
        let (mount, sub) = self.locate(&norm)?;
        Self::ensure_writable(mount)?;
        if self.mounts.len() > 1 && sub == "/" {
            return Err(VfsError::AlreadyExists);
        }
        mount.fs.create_dir(&sub).await
    }

    async fn rename(&self, from: &str, to: &str) -> Result<(), VfsError> {
        let from_norm = normalize_virtual_path(from)?;
        let to_norm = normalize_virtual_path(to)?;
        if self.direct().is_none() && (from_norm == "/" || to_norm == "/") {
            return Err(VfsError::PermissionDenied);
        }
        let (from_mount, from_sub) = self.locate(&from_norm)?;
        let (to_mount, to_sub) = self.locate(&to_norm)?;
        if self.mounts.len() > 1 && (from_sub == "/" || to_sub == "/") {
            return Err(VfsError::PermissionDenied);
        }
        if std::ptr::eq(from_mount, to_mount) {
            Self::ensure_writable(from_mount)?;
            return from_mount.fs.rename(&from_sub, &to_sub).await;
        }

        // Moving a file between two shares (for example a resumable staging
        // part into its destination folder) cannot use a filesystem rename
        // across mount points, so stream it into the other share instead.
        Self::ensure_writable(from_mount)?;
        Self::ensure_writable(to_mount)?;
        match to_mount.fs.metadata(&to_sub).await {
            Ok(_) => return Err(VfsError::AlreadyExists),
            Err(VfsError::NotFound) => {}
            Err(err) => return Err(err),
        }
        let meta = from_mount.fs.metadata(&from_sub).await?;
        if meta.kind == EntryKind::Directory {
            return Err(VfsError::Unsupported(
                "moving directories across shared folders",
            ));
        }
        let mut reader = from_mount.fs.open_read(&from_sub).await?;
        let mut writer = to_mount.fs.open_write(&to_sub, 0).await?;
        if let Err(err) = tokio::io::copy(&mut reader, &mut writer).await {
            drop(writer);
            let _ = to_mount.fs.remove(&to_sub).await;
            return Err(err.into());
        }
        if let Err(err) = writer.flush().await {
            drop(writer);
            let _ = to_mount.fs.remove(&to_sub).await;
            return Err(err.into());
        }
        drop(writer);
        drop(reader);
        from_mount.fs.remove(&from_sub).await?;
        Ok(())
    }

    async fn remove(&self, path: &str) -> Result<(), VfsError> {
        let norm = normalize_virtual_path(path)?;
        if self.direct().is_none() && norm == "/" {
            return Err(VfsError::PermissionDenied);
        }
        let (mount, sub) = self.locate(&norm)?;
        Self::ensure_writable(mount)?;
        if self.mounts.len() > 1 && sub == "/" {
            return Err(VfsError::PermissionDenied);
        }
        mount.fs.remove(&sub).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("filink-shared-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn root_lists_only_shared_directories() {
        let base = temp_dir("root");
        let docs = base.join("Docs");
        let photos = base.join("Photos");
        let secret = base.join("Secret");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(docs.join("a.txt"), b"a").unwrap();
        std::fs::write(secret.join("hidden.txt"), b"secret").unwrap();

        let vfs = SharedVfs::new(&[
            MountSpec::new(&docs, false),
            MountSpec::new(&photos, true),
        ])
        .unwrap();
        let page = vfs.browse("/", 0, 10).await.unwrap();
        assert_eq!(page.total, 2);
        let names: Vec<&str> = page.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Docs", "Photos"]);
        let docs_entry = page.entries.iter().find(|e| e.name == "Docs").unwrap();
        assert!(docs_entry.readonly, "read-only share must be marked readonly");
        let photos_entry = page.entries.iter().find(|e| e.name == "Photos").unwrap();
        assert!(!photos_entry.readonly);

        // A directory outside the share list is not reachable.
        assert!(matches!(
            vfs.browse("/Secret", 0, 10).await,
            Err(VfsError::NotFound)
        ));
        // Only the allowed contents are listed under a share.
        let docs_page = vfs.browse("/Docs", 0, 10).await.unwrap();
        assert_eq!(docs_page.entries.len(), 1);
        assert_eq!(docs_page.entries[0].path, "/Docs/a.txt");
        assert!(docs_page.entries[0].readonly);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn enforces_read_only_per_share() {
        let base = temp_dir("access");
        let ro = base.join("ReadOnly");
        let rw = base.join("Writable");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::create_dir_all(&rw).unwrap();

        let vfs = SharedVfs::new(&[
            MountSpec::new(&ro, false),
            MountSpec::new(&rw, true),
        ])
        .unwrap();

        assert!(matches!(
            vfs.open_write("/ReadOnly/x.txt", 0).await,
            Err(VfsError::PermissionDenied)
        ));
        assert!(matches!(
            vfs.create_dir("/ReadOnly/dir").await,
            Err(VfsError::PermissionDenied)
        ));
        // Writable share accepts mutations.
        let mut writer = vfs.open_write("/Writable/ok.txt", 0).await.unwrap();
        writer.write_all(b"ok").await.unwrap();
        writer.flush().await.unwrap();
        drop(writer);
        assert!(vfs.metadata("/Writable/ok.txt").await.is_ok());

        // Moving into a read-only share is refused.
        assert!(matches!(
            vfs.rename("/Writable/ok.txt", "/ReadOnly/moved.txt").await,
            Err(VfsError::PermissionDenied)
        ));
        // Moving a file between two writable shares streams it across.
        let other_rw = base.join("OtherWritable");
        std::fs::create_dir_all(&other_rw).unwrap();
        let vfs = SharedVfs::new(&[
            MountSpec::new(&ro, false),
            MountSpec::new(&rw, true),
            MountSpec::new(&other_rw, true),
        ])
        .unwrap();
        vfs.rename("/Writable/ok.txt", "/OtherWritable/moved.txt")
            .await
            .unwrap();
        assert!(!rw.join("ok.txt").exists());
        assert_eq!(std::fs::read(other_rw.join("moved.txt")).unwrap(), b"ok");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn single_share_is_transparent_at_root() {
        let base = temp_dir("single");
        let root = base.join("Docs");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("hello.txt"), b"hi").unwrap();
        let vfs = SharedVfs::new(&[MountSpec::new(&root, true)]).unwrap();
        let page = vfs.browse("/", 0, 10).await.unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.entries[0].path, "/hello.txt");
        let meta = vfs.metadata("/hello.txt").await.unwrap();
        assert_eq!(meta.path, "/hello.txt");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn duplicate_names_are_disambiguated() {
        let base = temp_dir("dups");
        let a = base.join("a").join("Docs");
        let b = base.join("b").join("Docs");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let vfs = SharedVfs::new(&[
            MountSpec::new(&a, true),
            MountSpec::new(&b, true),
        ])
        .unwrap();
        let page = vfs.browse("/", 0, 10).await.unwrap();
        let names: Vec<&str> = page.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["Docs", "Docs (2)"]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
