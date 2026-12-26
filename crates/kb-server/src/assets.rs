//! Eingebaute statische Dateien. Es gibt keinen Dateisystem-Zugriff: nur die
//! Einträge dieser Tabelle sind abrufbar (ASVS 13.4: nur erlaubte Dateien).

use std::sync::LazyLock;

use axum::{
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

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
    Asset {
        name: "board.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/board.js"),
    },
    Asset {
        name: "live.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/live.js"),
    },
    Asset {
        name: "similar.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/similar.js"),
    },
    Asset {
        name: "katze.svg",
        mime: "image/svg+xml",
        body: include_bytes!("../assets/katze.svg"),
    },
    Asset {
        name: "sortable.min.js",
        mime: "text/javascript; charset=utf-8",
        body: include_bytes!("../assets/vendor/sortable-1.15.7.min.js"),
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

/// Prüfsumme über alle Dateien, gekürzt auf 16 Zeichen.
static CONTENT_HASH: LazyLock<String> = LazyLock::new(|| content_hash(ASSETS));

/// Pfad-Präfix aus der Prüfsumme: Dateien dürfen dauerhaft gecacht werden,
/// jede Änderung ergibt einen neuen Pfad, auch bei gleicher Versionsnummer.
pub static STATIC_BASE: LazyLock<String> = LazyLock::new(|| format!("/static/{}", *CONTENT_HASH));

fn content_hash(assets: &[Asset]) -> String {
    let mut all = Sha256::new();
    for a in assets {
        // Länge mit in die Summe, sonst wären Grenzen zwischen Dateien egal.
        for part in [a.name.as_bytes(), a.mime.as_bytes(), a.body] {
            all.update((part.len() as u64).to_le_bytes());
            all.update(part);
        }
    }
    all.finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Liefert eine eingebaute Datei aus.
pub async fn serve(Path((hash, name)): Path<(String, String)>) -> Response {
    if hash != *CONTENT_HASH {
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
    use super::*;

    #[test]
    fn path_follows_the_content() {
        let one = |body| {
            content_hash(&[Asset {
                name: "app.css",
                mime: "text/css",
                body,
            }])
        };
        assert_eq!(one(b"a"), one(b"a"));
        assert_ne!(one(b"a"), one(b"b"));
        assert_eq!(STATIC_BASE.len(), "/static/".len() + 16);
    }

    #[tokio::test]
    async fn only_the_current_path_is_served() {
        let get = |hash: &str, name: &str| serve(Path((hash.to_owned(), name.to_owned())));
        assert_eq!(get(&CONTENT_HASH, "app.css").await.status(), StatusCode::OK);
        assert_eq!(
            get("0123456789abcdef", "app.css").await.status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&CONTENT_HASH, "nichts.css").await.status(),
            StatusCode::NOT_FOUND
        );
    }

    /// Prüfsummen der Fremd-Bibliotheken, siehe `assets/vendor/README.md`.
    const VENDOR_SHA256: &[(&str, &str)] = &[
        (
            "htmx.min.js",
            "d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717",
        ),
        (
            "sortable.min.js",
            "bf4241bc73fef7f11c59a283a69fe8051cdd31c6d8ff5a2b9ba219e7831fcf76",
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
