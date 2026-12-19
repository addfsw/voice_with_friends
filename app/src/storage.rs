//! Атомарная приватная запись файлов состояния.

use std::io::Write;
use std::path::Path;

use anyhow::Context;

/// Записывает `bytes` в `path` атомарно через временный файл в той же папке
/// с `sync_all()` перед подменой и приватными правами (`0o600` на Unix).
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)
        .with_context(|| format!("не удалось создать папку {}", dir.display()))?;

    let mut builder = tempfile::Builder::new();
    builder.prefix(".tmp-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut temp = builder
        .tempfile_in(dir)
        .with_context(|| format!("не удалось создать временный файл в {}", dir.display()))?;
    temp.write_all(bytes).with_context(|| format!("не удалось записать {}", path.display()))?;
    temp.as_file()
        .sync_all()
        .with_context(|| format!("не удалось сбросить на диск {}", path.display()))?;
    temp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("не удалось сохранить {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_without_leaving_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("state.json");
        write_private_atomic(&path, b"first payload").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"first payload");
        write_private_atomic(&path, b"second").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"second");
        let entries: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["state.json"]);
    }
}
