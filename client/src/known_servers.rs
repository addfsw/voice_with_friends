//! Запомненные отпечатки сертификатов серверов (как `known_hosts` в SSH).
//!
//! Файл текстовый, по строке на сервер: `адрес отпечаток`. Его можно
//! открыть блокнотом и удалить строку, если сервер честно переустановили.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct KnownServers {
    /// `None` — только в памяти (для тестов).
    path: Option<PathBuf>,
    entries: BTreeMap<String, String>,
    /// Файл существует, но не прочитался — перезаписывать его нельзя,
    /// чтобы не потерять сохранённые отпечатки.
    read_only: bool,
}

fn is_valid_token(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('#')
        && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl KnownServers {
    /// Загружает файл; если его ещё нет — пустой список.
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let entries = text
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&text)
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with('#'))
                    .filter_map(|line| line.split_once(char::is_whitespace))
                    .map(|(addr, fp)| (addr.to_string(), fp.trim().to_string()))
                    .collect();
                Self { path: Some(path), entries, read_only: false }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                Self { path: Some(path), entries: BTreeMap::new(), read_only: false }
            }
            Err(_) => Self { path: Some(path), entries: BTreeMap::new(), read_only: true },
        }
    }

    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Запомненный отпечаток сервера по адресу (`192.168.1.10:47777`).
    pub fn get(&self, address: &str) -> Option<&str> {
        self.entries.get(address).map(String::as_str)
    }

    /// Запоминает (или заменяет) отпечаток и сразу сохраняет файл.
    pub fn remember(&mut self, address: &str, fingerprint: &str) -> std::io::Result<()> {
        if self.read_only {
            return Err(std::io::Error::other(
                "файл запомненных серверов не удалось прочитать — изменение запрещено, \
                 чтобы не перезаписать существующие записи",
            ));
        }
        if !is_valid_token(address) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "недопустимый адрес сервера",
            ));
        }
        if !is_valid_token(fingerprint) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "недопустимый отпечаток сертификата",
            ));
        }
        let previous = self.entries.insert(address.to_string(), fingerprint.to_string());
        if let Err(error) = self.save() {
            if let Some(previous) = previous {
                self.entries.insert(address.to_string(), previous);
            } else {
                self.entries.remove(address);
            }
            return Err(error);
        }
        Ok(())
    }

    fn save(&self) -> std::io::Result<()> {
        if self.read_only {
            return Err(std::io::Error::other(
                "файл запомненных серверов открыт только для чтения",
            ));
        }
        let Some(path) = &self.path else { return Ok(()) };
        let dir = parent_directory(path);
        std::fs::create_dir_all(dir)?;
        let mut text = String::from(
            "# Поигрулькины: запомненные сертификаты серверов.\n\
             # Строка: адрес отпечаток. Удалите строку, если сервер переустановили.\n",
        );
        for (address, fingerprint) in &self.entries {
            text.push_str(&format!("{address} {fingerprint}\n"));
        }
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }
}

/// У относительного имени без каталога временный файл должен лежать рядом.
fn parent_directory(path: &Path) -> &Path {
    path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Где консольный клиент хранит файл: `%APPDATA%\poigrulkiny\known_servers.txt`
/// на Windows, `~/.config/poigrulkiny/known_servers.txt` на Linux.
pub fn default_path() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("poigrulkiny").join("known_servers.txt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_known_file_uses_current_directory() {
        assert_eq!(parent_directory(Path::new("bare-known.txt")), Path::new("."));
    }

    #[test]
    fn save_and_load() {
        let dir = std::env::temp_dir().join(format!("vwf-known-{}", std::process::id()));
        let path = dir.join("known.txt");
        let mut known = KnownServers::load(&path);
        assert_eq!(known.get("1.2.3.4:47777"), None);
        known.remember("1.2.3.4:47777", "AA:BB").unwrap();
        known.remember("5.6.7.8:47777", "CC:DD").unwrap();
        known.remember("1.2.3.4:47777", "EE:FF").unwrap();

        let loaded = KnownServers::load(&path);
        assert_eq!(loaded.get("1.2.3.4:47777"), Some("EE:FF"));
        assert_eq!(loaded.get("5.6.7.8:47777"), Some("CC:DD"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn strips_utf8_bom_and_rejects_injection_and_preserves_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("vwf-known-hardening-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let bom_path = dir.join("bom.txt");
        std::fs::write(&bom_path, "\u{feff}# header\n1.2.3.4:47777 aa:bb\n").unwrap();
        let mut known = KnownServers::load(&bom_path);
        assert_eq!(known.get("1.2.3.4:47777"), Some("aa:bb"));
        assert_eq!(known.get("\u{feff}#"), None);

        let bom_entry_path = dir.join("bom-entry.txt");
        std::fs::write(&bom_entry_path, "\u{feff}1.2.3.4:47777 aa:bb\n").unwrap();
        let bom_entry = KnownServers::load(&bom_entry_path);
        assert_eq!(bom_entry.get("1.2.3.4:47777"), Some("aa:bb"));

        assert!(known.remember("host\nevil", "aa").is_err());
        assert!(known.remember("#comment", "aa").is_err());

        let corrupt_path = dir.join("corrupt.txt");
        std::fs::write(&corrupt_path, [0xff, 0xfe]).unwrap();
        let mut corrupt = KnownServers::load(&corrupt_path);
        assert!(corrupt.remember("1.2.3.4:47777", "aa:bb").is_err());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), vec![0xff, 0xfe]);

        std::fs::remove_dir_all(dir).unwrap();
    }
}
