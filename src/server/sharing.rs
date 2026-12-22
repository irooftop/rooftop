//! Sharing beyond this device: its status and switches, and links as QR codes.

use super::{ApiError, ApiResult, S, bad};
use crate::sharing::{self, Changes};
use axum::Json;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::time::Duration;

pub(super) async fn get_sharing(State(st): S) -> ApiResult {
    Ok(Json(sharing::status(&st).await))
}

pub(super) async fn put_sharing(State(st): S, Json(mut changes): Json<Changes>) -> ApiResult {
    if !sharing::is_available(&st) {
        return Err(bad("Sharing to the local network or the internet is only available when iRoof.top runs on this computer."));
    }
    if st.is_offline() && (changes.internet == Some(true) || changes.name.is_some()) {
        return Err(bad(sharing::OFFLINE_RELAY));
    }
    if let Some(name) = changes.name.as_mut() {
        *name = name.trim().to_ascii_lowercase();
        crate::relay::protocol::validate_name(name).map_err(|e| bad(e.to_string()))?;
    }
    let connecting = changes.internet == Some(true);
    sharing::update(&st, changes).await?;
    if connecting {
        // So the answer usually shows the fresh connection.
        sharing::settle(&st, Duration::from_secs(3)).await;
    }
    Ok(Json(sharing::status(&st).await))
}

#[derive(Deserialize)]
pub(super) struct QrQuery {
    text: String,
}

/// `GET /api/qr?text=…`: the text as a QR code (SVG), so a phone can open a link by scanning it.
pub(super) async fn qr(Query(q): Query<QrQuery>) -> Result<Response, ApiError> {
    if q.text.is_empty() || q.text.len() > 1000 {
        return Err(bad("text must be 1–1000 bytes"));
    }
    let svg = qr_svg(&q.text).map_err(|e| bad(e.to_string()))?;
    Ok(([(header::CONTENT_TYPE, "image/svg+xml"), (header::CACHE_CONTROL, "private, max-age=3600")], svg).into_response())
}

fn qr_svg(text: &str) -> Result<String, qrcode::types::QrError> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::with_error_correction_level(text.as_bytes(), qrcode::EcLevel::M)?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(256, 256)
        .quiet_zone(true)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_codes_render_as_svg() {
        let svg = qr_svg("http://192.168.1.20:8737/s/joe").unwrap();
        assert!(svg.starts_with("<?xml") || svg.starts_with("<svg"));
        assert!(svg.contains("<svg"));
    }
}
