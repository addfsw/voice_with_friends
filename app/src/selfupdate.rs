//! Windows: обновление на месте. Скачиваем новый `Poigrulkiny.exe`,
//! проверяем подпись и подменяем им тот exe, который сейчас запущен, — где бы
//! он ни лежал (рабочий стол, «Загрузки», папка установки). Затем программа
//! запускается заново, уже новая.
//!
//! Подпись — minisign, тот же ключ, что у установщика (`tauri signer`):
//! открытый ключ в `tauri.conf.json` (`plugins.updater.pubkey`), закрытый —
//! в секрете сборки. Подменённый по дороге файл не пройдёт проверку.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;

/// Переменная окружения для нового процесса: номер старого, которого надо
/// дождаться. Иначе новый увидел бы старый ещё живым и закрылся (одна копия
/// программы).
const WAIT_PID: &str = "VWF_WAIT_PID";

const MAX_UPDATE_BYTES: usize = 128 * 1024 * 1024;
const MAX_INITIAL_CAPACITY: usize = 8 * 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

fn check_content_length(actual: u64, expected: Option<u64>) -> anyhow::Result<()> {
    if let Some(expected) = expected {
        anyhow::ensure!(
            actual == expected,
            "файл обновления скачался не полностью ({actual} из {expected} байт)"
        );
    }
    Ok(())
}

/// Скачивает файл, сообщая ход: `(скачано, всего)`.
pub async fn download(
    url: &str,
    custom_source: bool,
    mut progress: impl FnMut(u64, Option<u64>),
) -> anyhow::Result<Vec<u8>> {
    if !custom_source && !url.starts_with("https://") {
        bail!("ссылка на обновление должна использовать HTTPS");
    }
    let mut response = crate::update::http_client(custom_source)?
        .get(url)
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .context("нет связи с GitHub")?
        .error_for_status()?;
    let total = response.content_length();
    anyhow::ensure!(
        total.is_none_or(|n| n <= MAX_UPDATE_BYTES as u64),
        "файл обновления слишком большой"
    );
    let mut data = Vec::with_capacity(total.unwrap_or(0).min(MAX_INITIAL_CAPACITY as u64) as usize);
    let mut last_emit: Option<std::time::Instant> = None;
    let mut last_pct: Option<u64> = None;
    while let Some(chunk) = response.chunk().await.context("скачивание прервалось")?
    {
        anyhow::ensure!(
            chunk.len() <= MAX_UPDATE_BYTES - data.len(),
            "файл обновления слишком большой"
        );
        data.extend_from_slice(&chunk);
        let downloaded = data.len() as u64;
        let pct = total.filter(|&t| t > 0).map(|t| downloaded.saturating_mul(100) / t);
        let finished = total.is_some_and(|t| downloaded >= t);
        let percent_changed = pct.is_some() && pct != last_pct;
        if finished || percent_changed || last_emit.is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL)
        {
            last_emit = Some(std::time::Instant::now());
            last_pct = pct;
            progress(downloaded, total);
        }
    }
    check_content_length(data.len() as u64, total)?;
    Ok(data)
}

/// Проверяет подпись `signature` (как её пишет `tauri signer sign`: base64
/// от текста подписи minisign) открытым ключом `pubkey` (тоже base64).
pub fn verify(data: &[u8], signature: &str, pubkey: &str) -> anyhow::Result<()> {
    let text = |b64: &str| -> anyhow::Result<String> {
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64.trim())?;
        Ok(String::from_utf8(bytes)?)
    };
    let key = minisign_verify::PublicKey::decode(&text(pubkey)?)
        .map_err(|e| anyhow::anyhow!("открытый ключ не читается: {e}"))?;
    let signature = minisign_verify::Signature::decode(&text(signature)?)
        .map_err(|e| anyhow::anyhow!("подпись не читается: {e}"))?;
    key.verify(data, &signature, true)
        .map_err(|_| anyhow::anyhow!("подпись обновления не сходится — файл не наш"))
}

/// Подменяет запущенный exe новым (`data`). Сам запущенный файл Windows
/// удалить не даёт, но переименовать — можно; этим и пользуется `self-replace`.
pub fn replace_self(data: &[u8]) -> anyhow::Result<()> {
    if data.len() < 1024 * 1024 || !data.starts_with(b"MZ") {
        bail!("скачанный файл — не программа");
    }
    let current = std::env::current_exe().context("не знаю, где лежит программа")?;
    // Новый файл — рядом со старым: та же папка, тот же диск, права те же.
    let dir = current.parent().map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let mut staged = tempfile::NamedTempFile::new_in(&dir).with_context(|| {
        format!(
            "нет прав записать в папку {} — переложите программу туда, где можно",
            dir.display()
        )
    })?;
    std::io::Write::write_all(&mut staged, data).context("не удалось записать файл обновления")?;
    staged.as_file().sync_all().context("не удалось сохранить файл обновления")?;
    let staged_path = staged.into_temp_path();
    let result = self_replace::self_replace(&staged_path)
        .context("не удалось заменить программу новой версией");
    let _ = staged_path.close();
    result
}

/// Запускает программу заново (уже новый exe) и выходит.
pub fn restart() -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("не знаю, где лежит программа")?;
    let mut command = std::process::Command::new(exe);
    command.args(std::env::args_os().skip(1)).env(WAIT_PID, std::process::id().to_string());
    command.spawn().context("не удалось запустить обновлённую программу")?;
    std::process::exit(0);
}

/// В начале запуска: если нас запустило обновление — ждём, пока старая
/// копия закроется (не дольше 10 секунд).
pub fn wait_for_previous() {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    let Some(pid) = std::env::var(WAIT_PID).ok().and_then(|v| v.parse::<u32>().ok()) else {
        return;
    };
    // SAFETY: в переменной окружения теперь только наш процесс; дескриптор
    // процесса закрываем сразу после ожидания.
    unsafe {
        std::env::remove_var(WAIT_PID);
        if let Ok(handle) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            WaitForSingleObject(handle, 10_000);
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::verify;

    /// Подписано настоящим ключом обновлений (`tauri signer sign`).
    const DATA: &[u8] = include_bytes!("../tests/update-signature/sample.txt");
    const SIGNATURE: &str = include_str!("../tests/update-signature/sample.txt.sig");

    fn pubkey() -> String {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        conf["plugins"]["updater"]["pubkey"].as_str().unwrap().to_string()
    }

    #[test]
    fn signed_file_passes() {
        verify(DATA, SIGNATURE, &pubkey()).unwrap();
    }

    #[test]
    fn changed_file_fails() {
        let mut changed = DATA.to_vec();
        changed[0] ^= 1;
        assert!(verify(&changed, SIGNATURE, &pubkey()).is_err());
    }

    #[test]
    fn verify_rejects_truncated_length() {
        assert!(super::check_content_length(50, Some(100)).is_err());
        assert!(super::check_content_length(100, Some(100)).is_ok());
        assert!(super::check_content_length(50, None).is_ok());
    }
}
