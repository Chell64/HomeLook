use serde::Serialize;
use sha2::{Digest, Sha256};
use std::io;
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

pub const MAX_UPLOAD_BYTES: usize = 512 * 1024 * 1024;

pub fn sanitize_filename(raw: &str) -> String {
    // Treat both separators as paths on every platform, including Unix.
    let leaf = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut name: String = leaf
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        .collect();
    name = name.replace("..", "").trim().trim_matches([' ', '.']).to_owned();
    if name.is_empty() {
        return "download".into();
    }

    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let numbered = stem.strip_prefix("COM").or_else(|| stem.strip_prefix("LPT"));
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || numbered.is_some_and(|s| {
        matches!(
            s,
            "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
        )
    }) {
        name.insert(0, '_');
    }
    // Leave room for collision suffixes and preserve ordinary file extensions.
    const LIMIT: usize = 200;
    if name.len() > LIMIT {
        let ext = name
            .rfind('.')
            .map(|i| &name[i..])
            .filter(|s| s.len() <= 32)
            .unwrap_or("");
        let end = name.floor_char_boundary(LIMIT - ext.len());
        name = format!("{}{ext}", name[..end].trim_end_matches([' ', '.']));
    }
    name
}

pub fn resolve_unique_download_path(dir: &Path, safe_name: &str) -> PathBuf {
    let name = sanitize_filename(safe_name);
    let (stem, ext) = name.rfind('.').map_or((name.as_str(), ""), |i| name.split_at(i));
    let mut path = dir.join(&name);
    let mut n = 0u64;
    // A dangling symlink also occupies a name. Let publication report other I/O errors.
    while path.symlink_metadata().is_ok() {
        n += 1;
        path = dir.join(format!("{stem} ({n}){ext}"));
    }
    path
}

#[derive(Debug, Serialize)]
pub struct SavedFile {
    pub saved_name: String,
    pub saved_path: PathBuf,
    pub bytes: usize,
    pub sha256: String,
}

struct PartialFile(PathBuf);

impl PartialFile {
    fn create(path: PathBuf) -> io::Result<(std::fs::File, Self)> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        Ok((file, Self(path)))
    }

    fn publish(self, dir: &Path, name: &str) -> io::Result<PathBuf> {
        loop {
            let candidate = resolve_unique_download_path(dir, name);
            match rename_exclusive(&self.0, &candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }
}

impl Drop for PartialFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// std::fs::rename can replace a file created between choosing and publishing a name.
#[cfg(windows)]
fn rename_exclusive(source: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileW(existing: *const u16, new: *const u16) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (source, target) = (wide(source), wide(target));
    // SAFETY: both paths are NUL-terminated and valid for the duration of the call.
    if unsafe { MoveFileW(source.as_ptr(), target.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn rename_exclusive(source: &Path, target: &Path) -> io::Result<()> {
    // Publish the complete inode in one operation, then PartialFile unlinks the temp name.
    std::fs::hard_link(source, target)
}

pub async fn save_uploaded_file(
    dir: &Path,
    name: &str,
    mut body: impl AsyncRead + Unpin,
    bytes: usize,
    expected_sha256: Option<&str>,
) -> io::Result<SavedFile> {
    if bytes > MAX_UPLOAD_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "upload too large"));
    }
    if let Some(hash) = expected_sha256 {
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid SHA-256"));
        }
    }
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join(format!(".{:032x}.hlpart", rand::random::<u128>()));
    let (file, partial) = tokio::task::spawn_blocking(move || PartialFile::create(path)).await??;
    let mut file = tokio::fs::File::from_std(file);
    let mut hash = Sha256::new();
    let mut buf = vec![0; 64 * 1024];
    let mut remaining = bytes;
    while remaining > 0 {
        let n = remaining.min(buf.len());
        body.read_exact(&mut buf[..n]).await?;
        hash.update(&buf[..n]);
        file.write_all(&buf[..n]).await?;
        remaining -= n;
    }
    file.flush().await?;
    let sha256 = hex::encode(hash.finalize());
    if expected_sha256.is_some_and(|expected| !expected.eq_ignore_ascii_case(&sha256)) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "SHA-256 mismatch"));
    }
    file.sync_all().await?;
    drop(file);

    let (dir, name) = (dir.to_owned(), name.to_owned());
    let saved_path = tokio::task::spawn_blocking(move || partial.publish(&dir, &name)).await??;
    Ok(SavedFile {
        saved_name: saved_path.file_name().unwrap().to_string_lossy().into_owned(),
        saved_path,
        bytes,
        sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_reserved_names_controls_and_long_unicode() {
        for name in ["con", "PRN.txt", "nul .csv", "CoM1", "aux", "LPT².bin"] {
            assert!(sanitize_filename(name).starts_with('_'));
        }
        assert_eq!(sanitize_filename("  he\0l:lo..?.txt. "), "hello.txt");
        let name = sanitize_filename(&format!("{}.png", "图".repeat(100)));
        assert!(name.len() <= 200 && name.ends_with(".png"));
    }

    #[test]
    fn traversal_never_leaves_the_download_directory() {
        let dir = Path::new("downloads");
        for input in [
            "",
            ".",
            "..",
            ".././../",
            r"C:\temp\..\a.txt",
            "/tmp/x",
            r"..\..\..",
        ] {
            let name = sanitize_filename(input);
            assert!(!name.is_empty() && !name.contains(".."));
            assert_eq!(resolve_unique_download_path(dir, input).parent(), Some(dir));
        }
        assert_eq!(sanitize_filename(r"../../..\ok.txt"), "ok.txt");
    }

    #[tokio::test]
    async fn checks_sha256_and_never_replaces_a_download() {
        let dir = std::env::temp_dir().join(format!("hl-upload-{:x}", rand::random::<u128>()));
        let hash = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let save = |bytes| save_uploaded_file(&dir, "../test.txt", bytes, 3, Some(hash));
        let (a, b) = tokio::join!(save(&b"abc"[..]), save(&b"abc"[..]));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_ne!(a.saved_path, b.saved_path);
        assert_eq!(a.sha256, hash);
        assert_eq!(std::fs::read(dir.join("test.txt")).unwrap(), b"abc");
        assert_eq!(std::fs::read(dir.join("test (1).txt")).unwrap(), b"abc");
        assert_eq!(
            resolve_unique_download_path(&dir, "test.txt"),
            dir.join("test (2).txt")
        );
        assert_eq!(save(b"bad").await.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(save(b"x").await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        assert!(
            save_uploaded_file(&dir, "test", &b""[..], MAX_UPLOAD_BYTES + 1, None)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
