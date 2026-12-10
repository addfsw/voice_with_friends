//! Профиль пользователя и идентификатор устройства.
//!
//! У одного человека может быть несколько устройств (например, ПК и телефон)
//! с общим `user_id` и разными `device_id`. Перенос профиля через QR копирует
//! `user_id` и список каналов, оставляя каждому устройству свой `device_id`.

use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub user_id: String,
    pub device_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub simple_mode: bool,
    #[serde(default = "yes")]
    pub background_enabled: bool,
    #[serde(default = "default_device_label")]
    pub device_label: String,
}

fn yes() -> bool {
    true
}

fn default_device_label() -> String {
    if cfg!(mobile) { "с телефона".to_string() } else { "с ПК".to_string() }
}

impl Profile {
    fn generate() -> Self {
        Self {
            user_id: format!("u-{}", hex_id()),
            device_id: format!("d-{}", hex_id()),
            name: String::new(),
            simple_mode: false,
            background_enabled: true,
            device_label: default_device_label(),
        }
    }

    /// Переносит профиль с другого устройства, сохраняя собственный `device_id`.
    pub fn adopt_user(&mut self, user_id: String, name: String) {
        let user_id = user_id.trim().to_string();
        if !user_id.is_empty() {
            self.user_id = user_id;
        }
        let cleaned = clean_name(&name);
        if !cleaned.is_empty() {
            self.name = cleaned;
        }
    }
}

pub struct ProfileStore {
    path: PathBuf,
    profile: Profile,
}

impl ProfileStore {
    /// Загружает `<data_dir>/profile.json` или создаёт новый профиль.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("profile.json");
        let profile = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Profile>(&bytes).ok())
            .filter(|p| !p.user_id.trim().is_empty() && !p.device_id.trim().is_empty())
            .unwrap_or_else(|| {
                let fresh = Profile::generate();
                let _ = write_profile(&path, &fresh);
                fresh
            });
        Self { path, profile }
    }

    pub fn get(&self) -> Profile {
        self.profile.clone()
    }

    pub fn update(&mut self, change: impl FnOnce(&mut Profile)) -> anyhow::Result<Profile> {
        let mut next = self.profile.clone();
        change(&mut next);
        next.name = clean_name(&next.name);
        if next.device_label.trim().is_empty() {
            next.device_label = default_device_label();
        }
        write_profile(&self.path, &next)?;
        self.profile = next.clone();
        Ok(next)
    }
}

fn write_profile(path: &Path, profile: &Profile) -> anyhow::Result<()> {
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let data = serde_json::to_vec_pretty(profile)?;
    std::fs::write(path, data).context("не удалось сохранить профиль")
}

fn clean_name(name: &str) -> String {
    name.trim().chars().filter(|c| !c.is_control()).take(32).collect()
}

fn hex_id() -> String {
    let bytes = vwf_nat::random_bytes::<8>();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_persists_and_adopts_user_without_losing_device_id() {
        let dir = std::env::temp_dir().join(format!("vwf-profile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let mut store = ProfileStore::load(&dir);
        let initial = store.get();
        assert!(initial.user_id.starts_with("u-"));
        assert!(initial.device_id.starts_with("d-"));
        assert!(initial.background_enabled);

        let updated = store
            .update(|p| {
                p.name = "  Мама\n ".into();
                p.simple_mode = true;
            })
            .unwrap();
        assert_eq!(updated.name, "Мама");
        assert!(updated.simple_mode);

        let reloaded = ProfileStore::load(&dir);
        assert_eq!(reloaded.get(), updated);

        let adopted = store.update(|p| p.adopt_user("u-shared-1".into(), "Иван".into())).unwrap();
        assert_eq!(adopted.user_id, "u-shared-1");
        assert_eq!(adopted.device_id, initial.device_id);
        assert_eq!(adopted.name, "Иван");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
