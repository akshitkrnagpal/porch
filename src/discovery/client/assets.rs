use super::{strip_hop_headers, Body, RelayClient};
use crate::discovery::prefetch::*;
use bytes::Bytes;
use http_body_util::{BodyExt, Limited};
use hyper::{
    header::{self, HeaderMap},
    Request, Response, StatusCode,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, Semaphore};

const TTL: Duration = Duration::from_secs(10);
const MAX: usize = 1024 * 1024;

#[derive(Hash, PartialEq, Eq, Clone)]
pub(super) struct Key {
    app: String,
    path: String,
    scope: [u8; 32],
    variant: [u8; 32],
}
impl Key {
    pub(super) fn new(app: &str, path: &str, h: &HeaderMap) -> Self {
        Self {
            app: app.into(),
            path: path.into(),
            scope: digest(h, &["cookie", "authorization", "accept-encoding"]),
            variant: digest(h, &["accept", "sec-fetch-dest"]),
        }
    }
    pub(super) fn module(app: &str, h: &HeaderMap) -> Self {
        let mut headers = h.clone();
        headers.insert(header::ACCEPT, "*/*".parse().unwrap());
        headers.insert("sec-fetch-dest", "script".parse().unwrap());
        Self::new(app, "", &headers)
    }
}
fn digest(h: &HeaderMap, names: &[&str]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for name in names {
        hash.update(name);
        for v in h.get_all(*name) {
            hash.update(v.as_bytes().len().to_be_bytes());
            hash.update(v.as_bytes());
        }
    }
    hash.finalize().into()
}
pub(super) fn navigation(h: &HeaderMap) -> bool {
    h.get_all("sec-fetch-mode").iter().all(|v| v == "navigate")
        && h.get_all("sec-fetch-dest").iter().all(|v| v == "document")
}
pub(super) fn eligible(h: &HeaderMap) -> bool {
    !h.keys().any(|k| {
        k.as_str().starts_with("if-")
            || matches!(
                k.as_str(),
                "origin" | "range" | "content-length" | "transfer-encoding"
            )
    })
}
type Asset = Response<Bytes>;
/// A reserved entry: when it was reserved, and where a waiting request listens.
type Slot = (Instant, oneshot::Sender<Option<Asset>>);
enum Entry {
    Pending(oneshot::Receiver<Option<Asset>>),
    Ready(Asset),
}
impl Entry {
    fn size(&self) -> Option<usize> {
        match self {
            Entry::Ready(r) => Some(r.body().len()),
            Entry::Pending(_) => None,
        }
    }
}
type Cache = HashMap<Key, (Instant, Entry)>;
fn prune(cache: &mut Cache) {
    cache.retain(|_, (at, _)| at.elapsed() < TTL);
    let mut bytes: usize = cache.values().filter_map(|(_, e)| e.size()).sum();
    while bytes > 16 * MAX {
        let ready = cache.iter().filter(|(_, (_, e))| e.size().is_some());
        let Some(key) = ready.min_by_key(|(_, (at, _))| at).map(|(k, _)| k.clone()) else {
            break;
        };
        bytes -= cache.remove(&key).and_then(|(_, e)| e.size()).unwrap_or(0);
    }
}
#[derive(Clone)]
pub(super) struct Store {
    cache: Arc<Mutex<Cache>>,
    slots: Arc<Semaphore>,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            cache: Default::default(),
            slots: Arc::new(Semaphore::new(24)),
        }
    }
}
impl Store {
    pub(super) async fn take(&self, key: &Key) -> Option<Response<Body>> {
        let (at, entry) = self.cache.lock().unwrap().remove(key)?;
        let left = TTL.checked_sub(at.elapsed())?;
        let asset = match entry {
            Entry::Ready(r) => r,
            Entry::Pending(rx) => tokio::time::timeout(left, rx).await.ok()?.ok()??,
        };
        Some(asset.map(Body::from))
    }
    fn reserve(&self, key: Key) -> Option<Slot> {
        let mut cache = self.cache.lock().unwrap();
        prune(&mut cache);
        if cache.len() >= 256 || cache.contains_key(&key) {
            return None;
        }
        let (tx, rx) = oneshot::channel();
        let at = Instant::now();
        cache.insert(key, (at, Entry::Pending(rx)));
        Some((at, tx))
    }
    fn finish(&self, key: Key, (at, tx): Slot, asset: Option<Asset>) {
        let mut cache = self.cache.lock().unwrap();
        if cache.get(&key).is_some_and(|(t, _)| *t == at) {
            cache.remove(&key);
            if let Some(r) = asset {
                cache.insert(key, (Instant::now(), Entry::Ready(r)));
                prune(&mut cache);
            }
        } else {
            let _ = tx.send(asset);
        }
    }
    pub(super) fn clear(&self, key: &Key) {
        // An unused asset from an earlier navigation must not survive a reload.
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|k, _| k.app != key.app || k.scope != key.scope);
    }
    pub(super) fn schedule(
        &self,
        client: &RelayClient,
        base: &str,
        key: Key,
        h: &HeaderMap,
        response: &HeaderMap,
    ) {
        let mut remaining = MAX_HINTS;
        for path in response
            .get_all(HINTS)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|s| s.split(','))
            .take(MAX_PATHS)
        {
            if !safe(path) || path.len() > remaining {
                continue;
            }
            remaining -= path.len();
            let key = Key {
                path: path.into(),
                ..key.clone()
            };
            let Ok(mut req) = Request::get(format!("{base}{path}"))
                .header(header::ACCEPT, "*/*")
                .header("sec-fetch-dest", "script")
                .body(Body::empty())
            else {
                continue;
            };
            for name in [
                "host",
                "authorization",
                "cookie",
                "accept-encoding",
                "x-porch-app-host",
                "x-porch-app-proto",
                "x-porch-app-authorization",
            ] {
                for v in h.get_all(name) {
                    req.headers_mut().append(name, v.clone());
                }
            }
            let Some(slot) = self.reserve(key.clone()) else {
                continue;
            };
            let client = client.clone();
            tokio::spawn(async move {
                let store = &client.assets;
                let work = async {
                    let _permit = store.slots.acquire().await.ok()?;
                    let response = client.send(req).await.ok()?;
                    let (mut parts, body) = response.into_parts();
                    if !cacheable(parts.status, &parts.headers) {
                        return None;
                    }
                    strip_hop_headers(&mut parts.headers);
                    strip(&mut parts.headers);
                    parts.headers.remove(header::AUTHORIZATION);
                    let data = Limited::new(body, MAX).collect().await.ok()?.to_bytes();
                    Some(Response::from_parts(parts, data))
                };
                let result = tokio::time::timeout(TTL, work).await.ok().flatten();
                store.finish(key, slot, result);
            });
        }
    }
}
fn cacheable(status: StatusCode, h: &HeaderMap) -> bool {
    let m = mime(h);
    status == StatusCode::OK
        && length(h).is_none_or(|n| n <= MAX)
        && h.get_all(header::VARY).iter().all(|v| {
            v.to_str().is_ok_and(|s| {
                s.split(',')
                    .all(|name| name.trim().eq_ignore_ascii_case("accept-encoding"))
            })
        })
        && !h.contains_key(header::SET_COOKIE)
        && !h.contains_key(header::LOCATION)
        && !tokens(h, header::CACHE_CONTROL).any(|s| s.eq_ignore_ascii_case("no-store"))
        && (js(&m)
            || matches!(m.as_str(), "text/css" | "application/wasm")
            || m.starts_with("font/")
            || m.starts_with("image/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(i: usize) -> Key {
        Key::new("app", &format!("/{i}"), &HeaderMap::new())
    }
    #[tokio::test]
    async fn single_use_and_coalescing() {
        let s = Store::default();
        let k = key(0);
        let slot = s.reserve(k.clone()).unwrap();
        assert!(s.reserve(k.clone()).is_none());
        let mut waiting = Box::pin(s.take(&k));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        s.finish(k.clone(), slot, Some(Response::new(Bytes::new())));
        assert!(waiting.await.is_some());
        assert!(s.take(&k).await.is_none());
        let slot = s.reserve(k.clone()).unwrap();
        s.finish(k.clone(), slot, Some(Response::new(Bytes::new())));
        for name in [
            header::COOKIE,
            header::AUTHORIZATION,
            header::ACCEPT_ENCODING,
        ] {
            let mut h = HeaderMap::new();
            h.insert(name, "gzip".parse().unwrap());
            assert!(s.take(&Key::new("app", "/0", &h)).await.is_none());
        }
        assert!(s.take(&k).await.is_some());
        assert!(s.take(&k).await.is_none());
    }
    #[tokio::test]
    async fn eviction_and_expiry() {
        let s = Store::default();
        let bytes = Bytes::from(vec![0; MAX]);
        for i in 0..17 {
            let slot = s.reserve(key(i)).unwrap();
            s.finish(key(i), slot, Some(Response::new(bytes.clone())));
        }
        assert_eq!(s.cache.lock().unwrap().len(), 16);
        assert!(s.take(&key(0)).await.is_none());
        s.cache.lock().unwrap().get_mut(&key(1)).unwrap().0 -= TTL;
        assert!(s.take(&key(1)).await.is_none());
    }
    #[tokio::test]
    async fn vite_css_isolated() {
        let s = Store::default();
        let mut h = HeaderMap::new();
        let mut module = Key::module("app", &h);
        module.path = "/style.css".into();
        let slot = s.reserve(module.clone()).unwrap();
        s.finish(module, slot, Some(Response::new(Bytes::new())));
        for (accept, dest) in [
            ("text/css,*/*;q=0.1", "style"),
            ("*/*", "style"),
            ("text/css", "script"),
            ("*/*", "script"),
        ] {
            h.insert(header::ACCEPT, accept.parse().unwrap());
            h.insert("sec-fetch-dest", dest.parse().unwrap());
            assert!(!navigation(&h));
            assert_eq!(
                s.take(&Key::new("app", "/style.css", &h)).await.is_some(),
                accept == "*/*" && dest == "script"
            );
        }
        h.insert(header::ORIGIN, "https://app.test".parse().unwrap());
        assert!(!eligible(&h));
    }
    #[test]
    fn document_only() {
        let mut h = HeaderMap::new();
        assert!(navigation(&h));
        h.insert("sec-fetch-mode", "navigate".parse().unwrap());
        assert!(navigation(&h));
        h.insert("sec-fetch-dest", "iframe".parse().unwrap());
        assert!(!navigation(&h));
        h.insert("sec-fetch-dest", "document".parse().unwrap());
        assert!(navigation(&h));
        h.insert("sec-fetch-mode", "cors".parse().unwrap());
        assert!(!navigation(&h));
    }
    #[test]
    fn only_safe_assets() {
        let mut h = HeaderMap::new();
        for m in ["text/html", "application/json"] {
            h.insert(header::CONTENT_TYPE, m.parse().unwrap());
            assert!(!cacheable(StatusCode::OK, &h));
        }
        h.insert(header::CONTENT_TYPE, "text/javascript".parse().unwrap());
        assert!(cacheable(StatusCode::OK, &h));
        h.insert(header::VARY, "Accept-Encoding".parse().unwrap());
        assert!(cacheable(StatusCode::OK, &h));
        h.append(header::VARY, "Origin".parse().unwrap());
        assert!(!cacheable(StatusCode::OK, &h));
        h.remove(header::VARY);
        h.insert(header::CONTENT_LENGTH, (MAX + 1).into());
        assert!(!cacheable(StatusCode::OK, &h));
        h.remove(header::CONTENT_LENGTH);
        assert!(!cacheable(StatusCode::NOT_FOUND, &h));
        h.insert(header::SET_COOKIE, "a=b".parse().unwrap());
        assert!(!cacheable(StatusCode::OK, &h));
    }
}
