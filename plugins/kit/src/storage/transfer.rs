//! Downloads that resume: a file copied from a location into a file on this
//! machine (a format that seeks, such as Parquet, needs one), going on from
//! what an earlier, interrupted attempt left, as long as the file is still
//! the same version. Uploads that resume are [`Location::put_file_resumable`].

use super::{ErrorKind, Location, Result, StorageError};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;

/// The file beside `dest` noting which version its bytes are of.
fn version_file(dest: &Path) -> PathBuf {
    let mut name = dest.as_os_str().to_owned();
    name.push(".version");
    PathBuf::from(name)
}

/// An I/O error from a location's reader: the [`StorageError`] inside it,
/// else one made from it.
pub fn reader_error(what: &str, e: std::io::Error) -> StorageError {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<StorageError>())
    {
        Some(inner) => inner.clone(),
        None => StorageError::io(what, &e),
    }
}

/// Copies `key` into `dest` (its folder must exist) and opens it for
/// reading. Where the location has [`super::Capabilities::ranged_reads`] and
/// the file a version (an ETag), what an interrupted call left in `dest` is
/// kept and the rest read from there on; a file that changed meanwhile is
/// read again from the start. `dest` stays until [`discard`].
pub async fn download(location: &dyn Location, key: &str, dest: &Path) -> Result<std::fs::File> {
    let io = |e: std::io::Error| StorageError::io(&dest.display().to_string(), &e);
    let tag_file = version_file(dest);
    for attempt in 0..3 {
        let entry = location
            .stat(key)
            .await?
            .ok_or_else(|| StorageError::new(ErrorKind::NotFound, format!("{key}: not found")))?;
        let version = entry
            .etag
            .clone()
            .filter(|_| location.capabilities().ranged_reads);
        let had = match (&version, std::fs::read_to_string(&tag_file)) {
            (Some(v), Ok(kept)) if &kept == v => std::fs::metadata(dest).map(|m| m.len()).ok(),
            _ => None,
        };
        let offset = had.filter(|&n| n <= entry.size).unwrap_or(0);
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dest)
            .await
            .map_err(io)?;
        file.set_len(offset).await.map_err(io)?;
        match &version {
            Some(v) => std::fs::write(&tag_file, v).map_err(io)?,
            None => {
                let _ = std::fs::remove_file(&tag_file);
            }
        }
        if offset > 0 {
            log::debug!("{key}: download resumed at byte {offset} of {}", entry.size);
        }
        let mut file = tokio::io::BufWriter::new(file);
        tokio::io::AsyncSeekExt::seek(&mut file, std::io::SeekFrom::Start(offset))
            .await
            .map_err(io)?;
        let copied = match location.read_version(key, offset, version.as_deref()).await {
            Err(e) if e.kind == ErrorKind::Changed && attempt < 2 => {
                let _ = std::fs::remove_file(&tag_file);
                continue;
            }
            Err(e) => return Err(e),
            Ok(mut reader) => tokio::io::copy(&mut reader, &mut file).await,
        };
        // What arrived stays for the next attempt, also after an error.
        file.flush().await.map_err(io)?;
        file.get_ref().sync_data().await.map_err(io)?;
        match copied {
            Err(e) => {
                let e = reader_error(key, e);
                if e.kind == ErrorKind::Changed && attempt < 2 {
                    let _ = std::fs::remove_file(&tag_file);
                    continue;
                }
                return Err(e);
            }
            Ok(n) if offset + n != entry.size => {
                // Replaced meanwhile by a file of another size (no version).
                let _ = std::fs::remove_file(&tag_file);
                if attempt < 2 {
                    continue;
                }
                return Err(StorageError::new(
                    ErrorKind::Retryable,
                    format!("{key}: changed while it was read"),
                ));
            }
            Ok(_) => {}
        }
        return std::fs::File::open(dest).map_err(io);
    }
    Err(StorageError::new(
        ErrorKind::Retryable,
        format!("{key}: changed while it was read"),
    ))
}

/// Removes a download's file and its note.
pub fn discard(dest: &Path) {
    let _ = std::fs::remove_file(dest);
    let _ = std::fs::remove_file(version_file(dest));
}
