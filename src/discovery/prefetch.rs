//! Shared limits and wire format for speculative asset requests.
use hyper::header::{self, HeaderMap};
pub(super) const HINTS: &str = "x-porch-prefetch-hints";
pub(super) const MAX_PATHS: usize = 128;
pub(super) const MAX_HINTS: usize = 12 * 1024;

pub(super) fn safe(s: &str) -> bool {
    s.len() <= 512
        && s.starts_with('/')
        && !s.starts_with("//")
        && !s.contains("..")
        && !s.to_ascii_lowercase().contains("%2e")
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b',' | b'#' | b'\\' | b'"' | b'<' | b'>'))
        && s.parse::<axum::http::uri::PathAndQuery>().is_ok()
}
/// The comma-separated items of every `name` header.
pub(super) fn tokens(h: &HeaderMap, name: impl header::AsHeaderName) -> impl Iterator<Item = &str> {
    h.get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
}
pub(super) fn length(h: &HeaderMap) -> Option<usize> {
    h.get(header::CONTENT_LENGTH)?.to_str().ok()?.parse().ok()
}
pub(super) fn mime(h: &HeaderMap) -> String {
    h.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap()
        .trim()
        .to_ascii_lowercase()
}
pub(super) fn js(m: &str) -> bool {
    matches!(
        m,
        "text/javascript" | "application/javascript" | "application/ecmascript"
    )
}
pub(super) fn strip(h: &mut HeaderMap) {
    let names: Vec<_> = h
        .keys()
        .filter(|k| k.as_str().starts_with("x-porch-prefetch"))
        .cloned()
        .collect();
    for n in names {
        h.remove(n);
    }
}
