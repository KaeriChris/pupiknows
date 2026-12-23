//! Sicherheits-Header für alle Antworten (ASVS 3.4).

use axum::{
    extract::{Request, State},
    http::{HeaderName, HeaderValue, header},
    middleware::Next,
    response::Response,
};

/// Strenge CSP ohne Inline-Skripte und ohne externe Quellen.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
img-src 'self' blob: data:; font-src 'self'; connect-src 'self'; frame-ancestors 'none'; \
form-action 'self'; base-uri 'none'; object-src 'none'";

const PERMISSIONS_POLICY: &str = "accelerometer=(), autoplay=(), camera=(), display-capture=(), \
encrypted-media=(), fullscreen=(self), geolocation=(), gyroscope=(), hid=(), idle-detection=(), \
magnetometer=(), microphone=(), midi=(), payment=(), publickey-credentials-get=(), \
screen-wake-lock=(), serial=(), usb=(), xr-spatial-tracking=()";

/// HSTS: zwei Jahre (Mozilla-Empfehlung). Ohne `includeSubDomains`,
/// weil die App oft unter IP-Adressen oder lokalen Namen läuft.
const HSTS: &str = "max-age=63072000";

/// Ob HSTS gesendet wird (nur, wenn die App selbst HTTPS spricht).
#[derive(Debug, Clone, Copy)]
pub struct HeaderPolicy {
    /// HSTS senden.
    pub hsts: bool,
}

/// Setzt die Header, sofern ein Handler sie nicht bewusst anders gesetzt hat.
pub async fn security_headers(
    State(policy): State<HeaderPolicy>,
    req: Request,
    next: Next,
) -> Response {
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    if policy.hsts {
        h.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static(HSTS),
        );
    }
    let defaults: [(HeaderName, &'static str); 8] = [
        (header::CONTENT_SECURITY_POLICY, CSP),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (
            HeaderName::from_static("cross-origin-opener-policy"),
            "same-origin",
        ),
        (
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
        (
            HeaderName::from_static("permissions-policy"),
            PERMISSIONS_POLICY,
        ),
        (header::CACHE_CONTROL, "no-store"),
    ];
    for (name, value) in defaults {
        h.entry(name).or_insert(HeaderValue::from_static(value));
    }
    // Kein Server-Banner, keine Versionsangaben (ASVS 13.4).
    h.remove(header::SERVER);
    h.remove(HeaderName::from_static("x-powered-by"));
    res
}
