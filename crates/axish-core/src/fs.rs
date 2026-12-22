use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Writes `contents` to a unique sibling temporary file and atomically renames it to `path`.
///
/// Missing parent directories are created when `path.parent()` is non-empty. If writing or
/// renaming fails, the temporary file is removed before returning the error.
pub fn write_atomic(path: &Path, contents: impl AsRef<[u8]>) -> io::Result<()> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid target path {}", path.display()),
        )
    })?;

    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp.{}.{seq}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);

    if let Err(err) = fs::write(&tmp, contents) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static TEST_SEQ: AtomicU32 = AtomicU32::new(0);
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("axish-fs-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn write_atomic_creates_and_overwrites_without_leaving_temp_files() {
        let dir = temp_dir("create-overwrite");
        let target = dir.join("data.json");

        write_atomic(&target, b"first payload").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"first payload");
        assert_eq!(dir_entries(&dir), vec!["data.json".to_string()]);

        write_atomic(&target, "second payload").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "second payload");
        assert_eq!(dir_entries(&dir), vec!["data.json".to_string()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_creates_missing_parent_directories() {
        let dir = temp_dir("missing-parent");
        let target = dir.join("nested").join("deep").join("settings.json");

        write_atomic(&target, "{\"ok\":true}\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"ok\":true}\n");
        assert_eq!(
            dir_entries(target.parent().unwrap()),
            vec!["settings.json".to_string()]
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_rejects_paths_without_file_name() {
        for invalid in [Path::new(""), Path::new("/"), Path::new("..")] {
            let err = write_atomic(invalid, b"data").unwrap_err();
            assert_eq!(
                err.kind(),
                io::ErrorKind::InvalidInput,
                "expected InvalidInput for {:?}",
                invalid
            );
        }
    }

    #[test]
    fn write_atomic_removes_temp_file_when_rename_fails() {
        let dir = temp_dir("rename-fail");
        let occupied = dir.join("occupied");
        fs::create_dir_all(&occupied).unwrap();

        let err = write_atomic(&occupied, b"cannot replace dir").unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(occupied.is_dir());
        assert_eq!(
            dir_entries(&dir),
            vec!["occupied".to_string()],
            "temporary file should be deleted when rename fails"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
