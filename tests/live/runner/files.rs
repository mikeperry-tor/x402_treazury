//! Private, bounded evidence and registry filesystem operations.
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
};
pub const DOCUMENT_BYTES: usize = x402_treazury::qualification::LIMIT;
pub const CATALOG_BYTES: usize = x402_treazury::deployment::QUALIFICATION_SNAPSHOT_BYTES;
pub type Ownership = x402_treazury::private_fs::ExclusiveLock;
#[cfg(test)]
pub fn regular(path: &Path) -> Result<()> {
    x402_treazury::private_fs::open_file(path, false).with_context(|| {
        format!(
            "file must be owner-only and singly linked: {}",
            path.display()
        )
    })?;
    Ok(())
}
pub fn directory(path: &Path) -> Result<()> {
    x402_treazury::private_fs::directory(path)?;
    Ok(())
}
pub fn create_dir(path: &Path) -> Result<()> {
    x402_treazury::private_fs::create_dir(path)?;
    File::open(path.parent().context("missing parent")?)?.sync_all()?;
    Ok(())
}
pub fn create_file(path: &Path) -> Result<File> {
    x402_treazury::private_fs::create_file(path)
}
pub fn lock(path: &Path) -> Result<Ownership> {
    let file = x402_treazury::private_fs::open_file(path, true)?;
    x402_treazury::private_fs::ExclusiveLock::acquire(file, "qualification")
        .context("another process owns this registry/treasury")
}
pub fn read(path: &Path) -> Result<Vec<u8>> {
    x402_treazury::qualification::read_document(File::open(path)?, path, DOCUMENT_BYTES)
}
pub fn read_private(path: &Path) -> Result<Vec<u8>> {
    read_bounded(path, DOCUMENT_BYTES)
}
fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let file = x402_treazury::private_fs::open_file(path, false)?;
    x402_treazury::qualification::read_document(file, path, limit)
}
pub fn hash(bytes: impl AsRef<[u8]>) -> String {
    alloy_primitives::hex::encode(Sha256::digest(bytes.as_ref()))
}
/// Portable launch uses a canonical path. Recheck its content and file
/// identity just before each spawn, including preliminary version probes.
pub struct Executable {
    path: std::path::PathBuf,
    identity: x402_treazury::private_fs::FileIdentity,
    pub digest: String,
    #[cfg(test)]
    pub cancel_after_hash: Option<tokio_util::sync::CancellationToken>,
}
impl Executable {
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_canonical(path.canonicalize()?)
    }
    fn load_canonical(path: std::path::PathBuf) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        use x402_treazury::private_fs::FileIdentity;
        let identity = FileIdentity::at(&path)?;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        ensure!(
            identity == FileIdentity::of(&file)?,
            "executable changed during open"
        );
        let digest = hash_from(file)?;
        Ok(Self {
            path,
            identity,
            digest,
            #[cfg(test)]
            cancel_after_hash: None,
        })
    }
    pub fn verify_identity(&self) -> Result<()> {
        ensure!(
            x402_treazury::private_fs::FileIdentity::at(&self.path)? == self.identity,
            "executable replaced before spawn"
        );
        Ok(())
    }
    pub fn checked(&self) -> Result<&Path> {
        let current = Self::load_canonical(self.path.clone())?;
        ensure!(
            current.identity == self.identity && current.digest == self.digest,
            "executable changed before launch"
        );
        #[cfg(test)]
        if let Some(stop) = &self.cancel_after_hash {
            stop.cancel();
        }
        Ok(&self.path)
    }
    pub fn checked_for(
        &self,
        (stop, deadline): (&tokio_util::sync::CancellationToken, tokio::time::Instant),
    ) -> Result<(&Path, std::time::Duration)> {
        let path = self.checked()?;
        ensure!(!stop.is_cancelled(), "child launch cancelled");
        let remaining = deadline
            .checked_duration_since(tokio::time::Instant::now())
            .filter(|d| !d.is_zero())
            .context("child launch deadline exceeded")?;
        Ok((path, remaining))
    }
}

pub fn hash_file(path: &Path) -> Result<String> {
    hash_from(File::open(path)?)
}
pub fn hash_private(path: &Path) -> Result<String> {
    hash_from(x402_treazury::private_fs::open_file(path, false)?)
}
pub(crate) fn hash_from(mut file: File) -> Result<String> {
    const LIMIT: u64 = 2 * 1024 * 1024 * 1024;
    let mut hash = Sha256::new();
    let mut count = 0u64;
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        ensure!(count <= LIMIT, "file hash exceeds {LIMIT} byte limit");
        hash.update(&buf[..n]);
    }
    Ok(alloy_primitives::hex::encode(hash.finalize()))
}
pub fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    publish_bounded(path, bytes, DOCUMENT_BYTES)
}
pub fn publish_catalog(path: &Path, bytes: &[u8]) -> Result<()> {
    publish_bounded(path, bytes, CATALOG_BYTES)
}
fn publish_bounded(path: &Path, bytes: &[u8], limit: usize) -> Result<()> {
    ensure!(bytes.len() <= limit, "evidence exceeds {limit} byte limit");
    let parent = path.parent().context("evidence parent missing")?;
    directory(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .map_err(|e| e.error)
        .context("evidence already exists; refusing overwrite")?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_documents_refuse_overflow_and_never_publish_partial_evidence() {
        let tmp = tempfile::tempdir().unwrap();
        let private = tmp.path().join("private");
        create_dir(&private).unwrap();
        let path = private.join("evidence");
        let error = publish_bounded(&path, b"12345", 4).unwrap_err();
        assert!(error.to_string().contains("4 byte limit"));
        assert!(!path.exists());
        publish_bounded(&path, b"1234", 4).unwrap();
        assert_eq!(read_bounded(&path, 4).unwrap(), b"1234");
        assert!(
            read_bounded(&path, 3)
                .unwrap_err()
                .to_string()
                .contains("3 byte limit")
        );
        assert!(publish_bounded(&path, b"12", 4).is_err());
        assert_eq!(read_bounded(&path, 4).unwrap(), b"1234");
    }
}

#[cfg(test)]
#[test]
fn launch_rejects_content_change_replacement_and_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("binary");
    std::fs::write(&path, b"first").unwrap();
    let pin = Executable::load(&path).unwrap();
    pin.checked().unwrap();
    std::fs::write(&path, b"other").unwrap();
    assert!(pin.checked().is_err());
    let old = dir.path().join("old");
    std::fs::rename(&path, &old).unwrap();
    std::fs::write(&path, b"first").unwrap();
    assert!(pin.checked().is_err());
    #[cfg(unix)]
    {
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let linked = Executable::load(&link).unwrap();
        assert_eq!(linked.checked().unwrap(), path.canonicalize().unwrap());
        let moved = dir.path().join("moved");
        std::fs::rename(&path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &path).unwrap();
        assert!(linked.verify_identity().is_err());
        assert!(linked.checked().is_err());
    }
}
