//! Локальная генерация QR-кодов в формате SVG (без сторонних сервисов).

use std::fmt::Write as _;

use qrcode::{Color, QrCode};

/// Генерирует компактный SVG-документ для строки `data` с тихой зоной.
pub fn render_svg(data: &str) -> anyhow::Result<String> {
    let code = QrCode::new(data.as_bytes())
        .map_err(|e| anyhow::anyhow!("не удалось создать QR-код: {e}"))?;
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

    Ok(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" shape-rendering="crispEdges"><rect width="{total}" height="{total}" fill="#ffffff"/><path fill="#000000" d="{path}"/></svg>"##
    ))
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
}
