//! Bild-Uploads (Profilbild, Logo) und Auslieferung der gespeicherten Bilder.
//!
//! Ablauf: Formular (multipart) lesen, CSRF prüfen, Größe begrenzen, im Hilfsprozess
//! neu kodieren, nur das Ergebnis speichern. Das Original wird nie gespeichert
//! und nie an den Browser zurückgegeben.

use std::sync::Arc;

use axum::{
    Extension,
    extract::{Multipart, Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use tokio::sync::Semaphore;

use crate::{
    app::AppState,
    extract::{Crop, ExtractError, ImageShape},
    images,
    session::Current,
};

/// Höchstgröße einer hochgeladenen Bilddatei.
pub const MAX_UPLOAD: usize = 10 * 1024 * 1024;
/// Gleichzeitige Bildverarbeitungen.
static SLOTS: Semaphore = Semaphore::const_new(2);

/// Ergebnis des Formulars.
#[derive(Debug)]
pub struct ImageForm {
    /// CSRF-Token.
    pub csrf: String,
    /// Dateiinhalt.
    pub file: Vec<u8>,
    /// Selbst gewählter Ausschnitt (nur wenn erlaubt und mitgeschickt).
    pub crop: Option<Crop>,
}

/// Liest eine Ausschnitt-Koordinate: nur Dezimalziffern, höchstens 5 Stellen
/// (die Bildgröße ist im Hilfsprozess ohnehin auf 8192 Pixel begrenzt).
fn crop_number(v: &str) -> Result<u32, UploadError> {
    let v = v.trim();
    if v.is_empty() || v.len() > 5 || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(UploadError::BadForm);
    }
    v.parse().map_err(|_| UploadError::BadForm)
}

/// Fehler beim Hochladen, Texte für die Oberfläche.
#[derive(Debug)]
pub enum UploadError {
    /// Formular kaputt oder unvollständig.
    BadForm,
    /// Keine Datei gewählt.
    Empty,
    /// Datei zu groß.
    TooLarge,
    /// Kein unterstütztes Bild.
    NotAnImage,
    /// Ausschnitt passt nicht zum Bild.
    BadCrop,
    /// Interner Fehler.
    Internal,
}

impl UploadError {
    /// Meldung für das Formular.
    pub fn message(&self) -> &'static str {
        match self {
            Self::BadForm => "Das Formular war unvollständig. Bitte erneut versuchen.",
            Self::Empty => "Bitte eine Bilddatei auswählen.",
            Self::TooLarge => "Die Datei ist zu groß (höchstens 10 MB).",
            Self::NotAnImage => "Das Bild ließ sich nicht lesen. Erlaubt sind PNG, JPG und WebP.",
            Self::BadCrop => {
                "Der gewählte Ausschnitt passt nicht zum Bild. Bitte neu wählen oder ohne eigenen Ausschnitt hochladen."
            }
            Self::Internal => "Das Bild konnte nicht verarbeitet werden.",
        }
    }
}

/// Liest `csrf` und `file` aus einem multipart-Formular, bei `allow_crop`
/// zusätzlich optional `crop_x`, `crop_y`, `crop_size`, `crop_width` und
/// `crop_height` (alle fünf oder keins).
pub async fn read_form(mut mp: Multipart, allow_crop: bool) -> Result<ImageForm, UploadError> {
    let mut csrf = None;
    let mut file = None;
    let (mut cx, mut cy, mut cs, mut cw, mut ch) = (None, None, None, None, None);
    while let Some(mut field) = mp.next_field().await.map_err(|_| UploadError::BadForm)? {
        let slot = match field.name() {
            Some("crop_x") => Some(&mut cx),
            Some("crop_y") => Some(&mut cy),
            Some("crop_size") => Some(&mut cs),
            Some("crop_width") => Some(&mut cw),
            Some("crop_height") => Some(&mut ch),
            _ => None,
        };
        if let Some(slot) = slot {
            if !allow_crop || slot.is_some() {
                return Err(UploadError::BadForm);
            }
            let v = field.text().await.map_err(|_| UploadError::BadForm)?;
            *slot = Some(crop_number(&v)?);
            continue;
        }
        match field.name() {
            Some("csrf") => {
                let v = field.text().await.map_err(|_| UploadError::BadForm)?;
                csrf = Some(v.chars().take(128).collect::<String>());
            }
            Some("file") => {
                let mut buf = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(|_| UploadError::TooLarge)? {
                    if buf.len() + chunk.len() > MAX_UPLOAD {
                        return Err(UploadError::TooLarge);
                    }
                    buf.extend_from_slice(&chunk);
                }
                file = Some(buf);
            }
            _ => return Err(UploadError::BadForm),
        }
    }
    let csrf = csrf.ok_or(UploadError::BadForm)?;
    let file = file.ok_or(UploadError::Empty)?;
    if file.is_empty() {
        return Err(UploadError::Empty);
    }
    let crop = match (cx, cy, cs, cw, ch) {
        (Some(x), Some(y), Some(size), Some(width), Some(height)) => Some(Crop {
            x,
            y,
            size,
            width,
            height,
        }),
        (None, None, None, None, None) => None,
        _ => return Err(UploadError::BadForm),
    };
    Ok(ImageForm { csrf, file, crop })
}

/// Kodiert ein Bild im Hilfsprozess neu.
pub async fn process(
    state: &AppState,
    shape: ImageShape,
    file: Vec<u8>,
) -> Result<Vec<u8>, UploadError> {
    let _slot = SLOTS.acquire().await.map_err(|_| UploadError::Internal)?;
    state
        .extractor
        .reencode_image(shape, file)
        .await
        .map_err(|e| match e {
            ExtractError::BadCrop => UploadError::BadCrop,
            ExtractError::Failed(reason) => {
                tracing::info!(%reason, "Bild abgelehnt");
                UploadError::NotAnImage
            }
            other => {
                tracing::error!(error = %other, "Bildverarbeitung fehlgeschlagen");
                UploadError::Internal
            }
        })
}

fn png_response(png: Vec<u8>, cache: &'static str) -> Response {
    let mut res = png.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline; filename=\"bild.png\""),
    );
    res
}

/// Profilbild eines Kontos (nur für Angemeldete).
pub async fn avatar(
    State(state): State<Arc<AppState>>,
    Extension(_current): Extension<Current>,
    Path(id): Path<i64>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match db.call(move |c| images::avatar(c, id)).await {
        // Die URL trägt die Version, daher darf der Browser lange cachen.
        Ok(Some((png, _))) => png_response(png, "private, max-age=86400"),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Profilbild: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Logo (öffentlich, auch auf der Anmeldeseite und als Tab-Symbol).
pub async fn logo(State(state): State<Arc<AppState>>) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match db.call(|c| images::logo(c)).await {
        Ok(Some((png, _))) => png_response(png, "public, max-age=86400"),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "Logo: DB-Fehler");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_numbers_are_strict() {
        assert_eq!(crop_number("0").unwrap(), 0);
        assert_eq!(crop_number(" 8191 ").unwrap(), 8191);
        for bad in ["", "-1", "+3", "1.5", "1e3", "123456", "0x10", "١٢"] {
            assert!(crop_number(bad).is_err(), "{bad}");
        }
    }
}
