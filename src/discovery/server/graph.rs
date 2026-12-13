use super::Body;
use crate::discovery::prefetch::*;
use futures_util::{stream, StreamExt};
use http_body_util::{BodyExt, Limited, StreamBody};
use hyper::{
    header::{self, HeaderMap},
    Request, Response, StatusCode,
};
use std::{collections::HashSet, time::Duration};

const LIMIT: usize = 512 * 1024;
const EXTENSIONS: [&str; 20] = [
    "js", "mjs", "cjs", "ts", "tsx", "jsx", "mts", "cts", "css", "vue", "svelte", "wasm", "svg",
    "json", "png", "jpg", "jpeg", "webp", "woff", "woff2",
];

fn html(text: &str) -> Vec<&str> {
    let mut paths = Vec::new();
    let mut input = text;
    let mut templates = 0usize;
    while let Some((_, after)) = input.split_once('<') {
        if let Some(comment) = after.strip_prefix("!--") {
            let Some((_, tail)) = comment.split_once("-->") else {
                break;
            };
            input = tail;
            continue;
        }
        let Some((tag, tail)) = after.split_once('>') else {
            break;
        };
        input = tail;
        let (name, mut rest) = tag.split_at(tag.find(char::is_whitespace).unwrap_or(tag.len()));
        if name.eq_ignore_ascii_case("template") {
            templates += 1;
        } else if name.eq_ignore_ascii_case("/template") {
            templates = templates.saturating_sub(1);
            continue;
        }
        if templates != 0 {
            continue;
        }
        let mut href = None;
        let mut linked = false;
        while !rest.trim_start().is_empty() {
            rest = rest.trim_start();
            let end = rest
                .find(|c: char| c == '=' || c.is_whitespace())
                .unwrap_or(rest.len());
            let key = &rest[..end];
            rest = rest[end..].trim_start();
            let Some(value) = rest.strip_prefix('=') else {
                continue;
            };
            rest = value.trim_start();
            let Some(q) = rest.chars().next() else { break };
            let value = if matches!(q, '\'' | '"') {
                let Some((v, tail)) = rest[1..].split_once(q) else {
                    break;
                };
                rest = tail;
                v
            } else {
                let (v, tail) = rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len()));
                rest = tail;
                v
            };
            match key.to_ascii_lowercase().as_str() {
                "rel" => {
                    linked = value
                        .split_ascii_whitespace()
                        .any(|s| s.eq_ignore_ascii_case("modulepreload"))
                }
                "href" => href = Some(value),
                "src" if name.eq_ignore_ascii_case("script") => paths.push(value),
                "component-url" | "renderer-url" => paths.push(value),
                _ => {}
            }
        }
        if linked && name.eq_ignore_ascii_case("link") {
            paths.extend(href)
        }
    }
    paths.retain(|s| safe(s));
    paths
}

fn module_path(path: &str) -> bool {
    let (file, query) = path.split_once('?').unwrap_or((path, ""));
    ["/@", "/node_modules/", "/_astro/", "/_next/"]
        .iter()
        .any(|p| file.starts_with(p))
        || query.split('&').any(|item| match item.split_once('=') {
            Some(("v" | "t" | "import" | "url" | "raw", _)) => true,
            _ => matches!(item, "import" | "url" | "raw"),
        })
        || file
            .rsplit_once('.')
            .is_some_and(|(_, ext)| EXTENSIONS.contains(&&*ext.to_ascii_lowercase()))
}

fn imports(text: &str) -> impl Iterator<Item = &str> {
    text.match_indices(['\'', '"']).filter_map(move |(i, q)| {
        let before = text[..i].trim_end();
        let prefix = before
            .strip_suffix("from")
            .or_else(|| before.strip_suffix("import"))?;
        if prefix.ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$') {
            return None;
        }
        let rest = &text[i + 1..];
        if !rest.starts_with('/') {
            return None;
        }
        let path = rest.split_once(q)?.0;
        (safe(path) && module_path(path)).then_some(path)
    })
}

async fn fetch(
    client: &crate::upstream::LoopbackClient<Body>,
    base: &str,
    h: &HeaderMap,
    path: String,
) -> Option<Vec<String>> {
    let mut req = Request::get(format!("{base}{path}"))
        .header(header::ACCEPT, "*/*")
        .header("sec-fetch-dest", "script")
        .body(Body::default())
        .ok()?;
    for k in [header::HOST, header::COOKIE, header::AUTHORIZATION] {
        for v in h.get_all(&k) {
            req.headers_mut().append(k.clone(), v.clone());
        }
    }
    let r = client.request(req).await.ok()?;
    if r.status() != StatusCode::OK
        || !js(&mime(r.headers()))
        || r.headers().contains_key(header::CONTENT_ENCODING)
        || r.headers().contains_key(header::SET_COOKIE)
    {
        return None;
    }
    let bytes = Limited::new(r.into_body(), LIMIT)
        .collect()
        .await
        .ok()?
        .to_bytes();
    Some(
        imports(std::str::from_utf8(&bytes).ok()?)
            .take(MAX_PATHS)
            .map(String::from)
            .collect(),
    )
}

pub(super) async fn discover(
    response: &mut Response<Body>,
    client: &crate::upstream::LoopbackClient<Body>,
    base: &str,
    h: &HeaderMap,
) {
    let headers = response.headers();
    if response.status() != StatusCode::OK
        || mime(headers) != "text/html"
        || headers.contains_key(header::SET_COOKIE)
        || headers.contains_key(header::CONTENT_ENCODING)
        || length(headers).is_some_and(|n| n > LIMIT)
    {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(25);
    // Preserve every frame on timeout, overflow or a streaming response.
    let mut frames = vec![];
    let mut data = Vec::new();
    let complete = loop {
        let next = tokio::time::timeout_at(deadline, response.body_mut().frame()).await;
        let Ok(Some(frame)) = next else {
            break next.is_ok();
        };
        let chunk = frame.as_ref().ok().and_then(|f| f.data_ref());
        let fits = chunk.filter(|c| c.len() + data.len() <= LIMIT);
        let read = fits.map(|c| data.extend_from_slice(c)).is_some();
        frames.push(frame);
        if !read {
            break false;
        }
    };
    let tail = std::mem::take(response.body_mut());
    *response.body_mut() =
        StreamBody::new(stream::iter(frames).chain(http_body_util::BodyStream::new(tail)))
            .boxed_unsync();
    let text = std::str::from_utf8(&data).unwrap_or_else(|e| {
        // The prefix may end partway through a UTF-8 character.
        std::str::from_utf8(&data[..e.valid_up_to()]).unwrap()
    });
    let mut seen = HashSet::new();
    let mut paths: Vec<_> = html(text)
        .into_iter()
        .filter(|p| seen.insert((*p).to_owned()))
        .take(MAX_PATHS)
        .map(String::from)
        .collect();
    if complete {
        let walk = async {
            // Expand a branch as soon as it responds. A slow stylesheet or
            // unrelated transform should not hold up every deeper import.
            let mut queue: std::collections::VecDeque<_> =
                paths.iter().cloned().map(|p| (p, 0)).collect();
            let mut work = stream::FuturesUnordered::new();
            while paths.len() < MAX_PATHS {
                while work.len() < 16 {
                    let Some((path, depth)) = queue.pop_front() else {
                        break;
                    };
                    work.push(async move { (fetch(client, base, h, path).await, depth) });
                }
                let Some((result, depth)) = work.next().await else {
                    break;
                };
                for path in result.into_iter().flatten() {
                    if seen.insert(path.clone()) {
                        if depth + 1 < 4 {
                            queue.push_back((path.clone(), depth + 1));
                        }
                        paths.push(path);
                        if paths.len() == MAX_PATHS {
                            return;
                        }
                    }
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_millis(100), walk).await;
    }
    let mut hints = String::new();
    for path in paths {
        if hints.len() + path.len() + 1 > MAX_HINTS {
            continue;
        }
        if !hints.is_empty() {
            hints.push(',')
        }
        hints.push_str(&path);
    }
    if !hints.is_empty() {
        response.headers_mut().insert(HINTS, hints.parse().unwrap());
    }
}

#[test]
fn extract() {
    assert_eq!(
        html(
            r#"<script src="/a"></script><link rel='stylesheet' href='/b'><link href='/c' rel="modulepreload"><astro-island component-url="/d" renderer-url='/e'><link href="/no" rel="icon"><script src="//evil.com">"#
        ),
        ["/a", "/c", "/d", "/e"]
    );
    assert_eq!(
        html(
            r#"<!-- <script src="/nope.js"> --><TEMPLATE><template></template><script src="/hidden.js"></TEMPLATE><script src="/ok.js">"#
        ),
        ["/ok.js"]
    );
    assert_eq!(imports(r#"import '/a.js'; export {x} from "/b.ts";import x from '/@vite/client';import '/c?import';import 'http://bad';import '/../bad.js'; "sign out from '/logout'";"#).collect::<Vec<_>>(),["/a.js","/b.ts","/@vite/client","/c?import"]);
}

#[tokio::test]
async fn paused_html_keeps_prefix_tail_and_trailers() {
    use super::BoxError;
    use bytes::Bytes;
    use hyper::body::Frame;
    let head = Bytes::from_static(br#"<script src="/early.js"></script>"#);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let frames = stream::iter([Ok::<_, BoxError>(Frame::data(head.clone()))])
        .chain(stream::once(async move {
            rx.await.unwrap();
            Ok(Frame::data(Bytes::from_static(b"tail")))
        }))
        .chain(stream::iter([Ok(Frame::trailers(HeaderMap::new()))]));
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, "text/html")
        .body(StreamBody::new(frames).boxed_unsync())
        .unwrap();
    let client = crate::upstream::client(crate::upstream::insecure_tls().unwrap());
    tokio::time::timeout(
        Duration::from_secs(2),
        discover(&mut response, &client, "", &HeaderMap::new()),
    )
    .await
    .unwrap();
    assert_eq!(response.headers()[HINTS], "/early.js");
    let body = response.body_mut();
    assert_eq!(
        body.frame().await.unwrap().unwrap().into_data().unwrap(),
        head
    );
    tx.send(()).unwrap();
    assert_eq!(
        body.frame().await.unwrap().unwrap().into_data().unwrap(),
        "tail"
    );
    assert!(body.frame().await.unwrap().unwrap().is_trailers());
    assert!(body.frame().await.is_none());
}
