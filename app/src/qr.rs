//! Локальная генерация QR-кодов в формате SVG (без сторонних сервисов).

use std::fmt::Write as _;

use qrcode::{Color, EcLevel, QrCode};

/// Генерирует компактный SVG-документ для строки `data` с тихой зоной.
/// При нехватке ёмкости на стандартном уровне коррекции ошибок (`M`) пробует `L`.
pub fn render_svg(data: &str) -> anyhow::Result<String> {
    let bytes = data.as_bytes();
    let code = QrCode::new(bytes)
        .or_else(|_| QrCode::with_error_correction_level(bytes, EcLevel::L))
        .map_err(|e| anyhow::anyhow!("не удалось создать QR-код: {e}"))?;
    Ok(render_code(&code))
}

/// Как [`render_svg`], но возвращает `None`, если строка превышает предел QR V40 даже с `EcLevel::L`.
pub fn render_svg_optional(data: &str) -> Option<String> {
    render_svg(data).ok()
}

fn render_code(code: &QrCode) -> String {
    let width = code.width();
    let quiet = 2usize;
    let total = width + quiet * 2;

    let mut path = String::new();
    for y in 0..width {
        let mut x = 0;
        while x < width {
            if code[(x, y)] == Color::Dark {
                let start = x;
                while x < width && code[(x, y)] == Color::Dark {
                    x += 1;
                }
                let run = x - start;
                let _ = write!(path, "M{},{}h{run}v1h-{run}z", start + quiet, y + quiet);
            } else {
                x += 1;
            }
        }
    }

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="{total}" height="{total}" fill="#ffffff"/><path fill="#000000" d="{path}"/></svg>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_svg() {
        let svg = render_svg("poich-test-invite-12345").unwrap();
        assert!(svg.starts_with("<svg "));
        assert!(svg.contains("viewBox=\"0 0 "));
        assert!(svg.contains("fill=\"#ffffff\""));
        assert!(svg.contains("fill=\"#000000\""));
        assert!(svg.ends_with("</svg>"));
    }

    #[test]
    fn large_device_sync_falls_back_to_low_ec_or_none() {
        // V40-M вмещает до 2331 байта (byte mode), V40-L — до 2953 байт.
        // Смешанный регистр заставляет кодировщик использовать byte mode, как в base64url.
        let medium_b64 = "aB".repeat(1250);
        assert!(
            QrCode::new(medium_b64.as_bytes()).is_err(),
            "средний код должен превышать EcLevel::M"
        );
        let svg =
            render_svg_optional(&medium_b64).expect("должен сработать fallback на EcLevel::L");
        assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));

        let huge_b64 = "aB".repeat(1600);
        assert!(
            render_svg_optional(&huge_b64).is_none(),
            "за пределом V40 должен возвращаться None"
        );
    }
}
