//! Eingebaute statische Dateien. Es gibt keinen Dateisystem-Zugriff: nur die
//! Einträge dieser Tabelle sind abrufbar (ASVS 13.4: nur erlaubte Dateien).

use axum::{
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

/// Eine eingebaute Datei.
struct Asset {
    name: &'static str,
    mime: &'static str,
    body: &'static [u8],
}

const ASSETS: &[Asset] = &[
    Asset {
        name: "app.css",
        mime: "text/css; charset=utf-8",
        body: include_bytes!("../assets/app.css"),
    },
    Asset {
        name: "app.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/app.js"),
    },
    Asset {
        name: "htmx.min.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/htmx-2.0.11.min.js"),
    },
    Asset {
        name: "viewer.mjs",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/viewer.mjs"),
    },
    // pdf.js: Bibliothek, Worker und die Bilddekoder ohne WebAssembly.
    // Die Namen der Dekoder sind von pdf.js fest vorgegeben (`wasmUrl` + Name).
    Asset {
        name: "pdf.min.mjs",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/pdfjs-6.5.438-pdf.min.mjs"),
    },
    Asset {
        name: "pdf.worker.min.mjs",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/pdfjs-6.5.438-pdf.worker.min.mjs"),
    },
    Asset {
        name: "openjpeg_nowasm_fallback.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/pdfjs-6.5.438-openjpeg_nowasm_fallback.js"),
    },
    Asset {
        name: "jbig2_nowasm_fallback.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/pdfjs-6.5.438-jbig2_nowasm_fallback.js"),
    },
];

/// Fester Pfad-Präfix mit Version: Dateien dürfen dauerhaft gecacht werden,
/// ein Update ändert den Pfad.
pub const STATIC_BASE: &str = concat!("/static/", env!("CARGO_PKG_VERSION"));

/// Liefert eine eingebaute Datei aus.
pub async fn serve(Path((version, name)): Path<(String, String)>) -> Response {
    if version != env!("CARGO_PKG_VERSION") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(asset) = ASSETS.iter().find(|a| a.name == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut res = asset.body.into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(asset.mime));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    res
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;

    /// Prüfsummen der Fremd-Bibliotheken, siehe `assets/vendor/README.md`.
    const VENDOR_SHA256: &[(&str, &str)] = &[
        (
            "htmx.min.js",
            "d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717",
        ),
        (
            "pdf.min.mjs",
            "3a88402882cfa3e7e72c2c9b5149f52f0f88baf1c5b62aa11a41abdbc2072440",
        ),
        (
            "pdf.worker.min.mjs",
            "1e64c8240e54735ec5913b37acd5134747799cb8c6bb3777c70adbc01232d2aa",
        ),
        (
            "openjpeg_nowasm_fallback.js",
            "2855f1590e7fd7abbbf204cd13a5c09d30c92fe2c9313fb72b64aa763fe8b4f3",
        ),
        (
            "jbig2_nowasm_fallback.js",
            "70150223396487e1ccfef7eac61fc780074ad7fcc9e843b702a8a3bc23107494",
        ),
    ];

    #[test]
    fn vendored_files_match_pinned_hashes() {
        for (name, want) in VENDOR_SHA256 {
            let asset = ASSETS.iter().find(|a| a.name == *name).unwrap();
            let got: String = Sha256::digest(asset.body)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            assert_eq!(&got, want, "Prüfsumme von {name} passt nicht");
        }
    }
}
