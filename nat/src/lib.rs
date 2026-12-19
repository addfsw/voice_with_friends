//! Пробивка NAT для подключения через интернет без Tailscale и белого IP.
//! Подробности — в `rendezvous`, открытие порта на роутере — в `upnp`.

pub mod channel;
pub mod invite;
pub mod mailbox;
pub mod rendezvous;
pub mod socket;
pub mod stun;
pub mod upnp;

/// Режим при создании защищает новый файл; проверка дескриптора исправляет права старых версий.
pub fn open_private_file(
    path: &std::path::Path,
    options: &mut std::fs::OpenOptions,
) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = options.mode(0o600).open(path)?;
        if file.metadata()?.permissions().mode() & 0o7777 != 0o600 {
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

/// Идентификаторы комнаты и транзакций должны быть непредсказуемыми.
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut out)
        .expect("системный источник случайных чисел недоступен");
    out
}

/// HTTPS-клиенту почтового ящика нужен криптопровайдер rustls по умолчанию.
/// Ставим тот же ring, что используем для QUIC.
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn build_http_client(https_only: bool, pooled: bool) -> anyhow::Result<reqwest::Client> {
    install_crypto_provider();
    let builder = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10));
    let builder = if pooled { builder } else { builder.pool_max_idle_per_host(0) };
    let builder = if https_only {
        builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("перенаправление на небезопасный HTTP отклонено")
            } else if attempt.previous().len() >= 10 {
                attempt.error("слишком много перенаправлений")
            } else {
                attempt.follow()
            }
        }))
    } else {
        builder
    };
    // На Android reqwest по умолчанию проверяет сертификат через Java
    // (rustls-platform-verifier), а её без инициализации из JNI нет: TLS-
    // рукопожатие с ntfy.sh паниковало, и вход по коду приглашения с
    // телефона зависал. Проверяем по встроенному списку корневых сертификатов.
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(
        webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .filter_map(|der| reqwest::Certificate::from_der(der).ok()),
    );
    anyhow::Context::context(builder.build(), "не удалось создать HTTP-клиент")
}

/// HTTPS-клиент для почтового ящика и проверки обновлений программы.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = build_http_client(false, true)?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// HTTPS-клиент, отклоняющий перенаправления с HTTPS на небезопасный HTTP.
pub fn http_client_https_only() -> anyhow::Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let client = build_http_client(true, true)?;
    Ok(CLIENT.get_or_init(|| client).clone())
}

/// Непулируемый HTTPS-клиент для разовых вызовов на временном Tokio-рантайме,
/// чтобы не оставлять мёртвые соединения в общем пуле `http_client()`.
pub fn http_client_ephemeral() -> anyhow::Result<reqwest::Client> {
    build_http_client(false, false)
}

/// Новый случайный идентификатор комнаты для кода приглашения.
pub fn new_room_id() -> [u8; 16] {
    random_bytes()
}
