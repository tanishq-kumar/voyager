//! Shared SHA-256 hashing and atomic file writing for `config` and `migrations`.

use std::fs;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Computes the 32-byte SHA-256 digest of `data`.
pub fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

/// Computes lowercase hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = sha256_bytes(data);
    let mut s = String::with_capacity(64);
    for byte in digest {
        s.push(HEX[(byte >> 4) as usize] as char);
        s.push(HEX[(byte & 0x0f) as usize] as char);
    }
    s
}

/// Computes `sha256:<hex>` digest of `data`.
pub fn sha256_prefixed(data: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(data))
}

/// Streaming atomic file writer: a sibling temporary file, `fsync`, then a rename.
///
/// The CLI's command output files go through this type, either directly through
/// [`write_file_atomic`] or through the streaming [`AtomicFile`] API used by `fmt`,
/// `exec --output`, and shell exports. The interactive shell's history file is the one
/// exception: reedline's `FileBackedHistory` writes it and sets mode 0600.
///
/// Existing symlinks are followed so the link survives, an existing target's permissions are
/// preserved, and a read-only target is refused. On Unix, `new_file_mode` sets the permissions
/// of a target that does not exist yet; an existing target always keeps its own permissions.
/// Dropping a writer without committing removes the temporary file and leaves the target
/// untouched.
pub struct AtomicFile {
    writer: std::io::BufWriter<fs::File>,
    temp: PathBuf,
    target: PathBuf,
    permissions: Option<fs::Permissions>,
    committed: bool,
}

impl AtomicFile {
    /// Opens a streaming atomic writer for `path`.
    pub fn create(path: &Path, new_file_mode: Option<u32>) -> std::io::Result<Self> {
        #[cfg(not(unix))]
        let _ = new_file_mode;
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let raw = path.to_string_lossy();
        if path.as_os_str().is_empty() || raw.ends_with(['/', '\\']) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }

        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if let Err(error) = fs::metadata(path) {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("{} is a dangling symlink", path.display()),
                        ));
                    }
                    return Err(error);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        // Write through an existing symlink so the link itself survives and only its target changes.
        let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let permissions = match fs::metadata(&target) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is not a regular file", target.display()),
                    ));
                }
                if metadata.permissions().readonly() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("{} is read-only", target.display()),
                    ));
                }
                Some(metadata.permissions())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };

        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_metadata = fs::metadata(parent).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "{} is not a usable output directory: {error}",
                    parent.display()
                ),
            )
        })?;
        if !parent_metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a directory", parent.display()),
            ));
        }

        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "voyager-output".to_string());
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = parent.join(format!(
            ".{name}.voyager-tmp-{}-{sequence}",
            std::process::id()
        ));

        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(mode) = new_file_mode {
                options.mode(mode);
            }
        }
        let file = options.open(&temp)?;
        Ok(Self {
            writer: std::io::BufWriter::new(file),
            temp,
            target,
            permissions,
            committed: false,
        })
    }

    /// Overrides the permissions of the committed file, including when the target already
    /// exists with a different mode.
    ///
    /// [`Self::create`] preserves an existing target's permissions; secret files such as the
    /// trust store use this to keep mode `0600` instead of inheriting a wider mode.
    #[cfg(feature = "config")]
    pub fn force_mode(&mut self, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            self.permissions = Some(fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    /// Writes bytes to the temporary file.
    pub fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.write_all(bytes)
    }

    /// Flushes buffered bytes to the temporary file.
    #[cfg(feature = "config")]
    pub fn flush(&mut self) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.flush()
    }

    /// Flushes, syncs, restores permissions, and renames the temporary file over the target.
    pub fn commit(&mut self) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        if let Some(permissions) = self.permissions.clone() {
            fs::set_permissions(&self.temp, permissions)?;
        }
        match fs::symlink_metadata(&self.target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is a symlink", self.target.display()),
                    ));
                }
                if !metadata.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is not a regular file", self.target.display()),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&self.temp, &self.target)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

/// Writes `bytes` to `path` through [`AtomicFile`].
pub fn write_file_atomic(
    path: &Path,
    bytes: &[u8],
    new_file_mode: Option<u32>,
) -> std::io::Result<()> {
    let mut file = AtomicFile::create(path, new_file_mode)?;
    file.write_all(bytes)?;
    file.commit()
}
