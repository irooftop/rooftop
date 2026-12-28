//! The home page of a relay hub, one self-contained HTML file per language (`web/landing/`,
//! written by `scripts/landing-i18n.py`). It answers on the hub's own name only.
//!
//! The owner's app lives at the same address: a browser that already sends the password gets
//! the app at `/`, and `/owner` is where it is asked for one.

use axum::extract::Request;
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};

const ENGLISH: &str = include_str!("../../web/landing/index.html");
const LANGUAGES: [(&str, &str); 20] = [
    ("ar", include_str!("../../web/landing/ar/index.html")),
    ("bn", include_str!("../../web/landing/bn/index.html")),
    ("de", include_str!("../../web/landing/de/index.html")),
    ("es", include_str!("../../web/landing/es/index.html")),
    ("fa", include_str!("../../web/landing/fa/index.html")),
    ("fr", include_str!("../../web/landing/fr/index.html")),
    ("hi", include_str!("../../web/landing/hi/index.html")),
    ("id", include_str!("../../web/landing/id/index.html")),
    ("it", include_str!("../../web/landing/it/index.html")),
    ("ja", include_str!("../../web/landing/ja/index.html")),
    ("ko", include_str!("../../web/landing/ko/index.html")),
    ("nl", include_str!("../../web/landing/nl/index.html")),
    ("pl", include_str!("../../web/landing/pl/index.html")),
    ("pt-br", include_str!("../../web/landing/pt-br/index.html")),
    ("ru", include_str!("../../web/landing/ru/index.html")),
    ("tr", include_str!("../../web/landing/tr/index.html")),
    ("uk", include_str!("../../web/landing/uk/index.html")),
    ("ur", include_str!("../../web/landing/ur/index.html")),
    ("vi", include_str!("../../web/landing/vi/index.html")),
    ("zh-hans", include_str!("../../web/landing/zh-hans/index.html")),
];
const SITEMAP: &str = include_str!("../../web/landing/sitemap.xml");
/// The pages carry their styles and images inside, and run no script.
const POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The landing page's answer to this request, or `None` when it belongs to the app.
pub(crate) fn answer(req: &Request) -> Option<Response> {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return None;
    }
    let signed_in = req.headers().contains_key(header::AUTHORIZATION);
    match req.uri().path() {
        "/owner" if signed_in => Some(Redirect::to("/").into_response()),
        "/owner" => {
            let prompt = [(header::WWW_AUTHENTICATE, "Basic realm=\"iRoof.top\"")];
            Some((StatusCode::UNAUTHORIZED, prompt, "Sign in to open the app").into_response())
        }
        "/sitemap.xml" => Some(page(SITEMAP, "application/xml")),
        _ if signed_in => None,
        "/" | "/index.html" => Some(page(ENGLISH, "text/html; charset=utf-8")),
        path => {
            let name = path.strip_prefix('/')?;
            let name = name.strip_suffix("/index.html").or_else(|| name.strip_suffix('/')).unwrap_or(name);
            let (_, html) = LANGUAGES.iter().find(|(language, _)| *language == name)?;
            Some(page(html, "text/html; charset=utf-8"))
        }
    }
}

fn page(body: &'static str, kind: &'static str) -> Response {
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CACHE_CONTROL, "public, max-age=300"),
        // `/` is the app for the owner, so a shared cache must not mix the two.
        (header::VARY, "authorization"),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    (headers, body).into_response()
}
