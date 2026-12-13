//! Negotiate gzip on the agent so uncompressed dev assets cross the peer link once.
use super::{Body, BoxError};
use crate::discovery::prefetch::{js, length, mime, tokens};
use bytes::Bytes;
use flate2::{write::GzEncoder, Compression};
use futures_util::{stream, FutureExt};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    body::Frame,
    header::{self, HeaderMap, HeaderValue},
    Response, StatusCode,
};
use std::io::Write;

pub(in crate::discovery) fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut wildcard = false;
    for token in tokens(headers, header::ACCEPT_ENCODING) {
        let mut parts = token.split(';');
        let coding = parts.next().unwrap().trim();
        let allowed = parts.next().is_none_or(|param| {
            param.split_once('=').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case("q")
                    && value
                        .trim()
                        .parse::<f32>()
                        .is_ok_and(|q| q > 0.0 && q <= 1.0)
            })
        }) && parts.next().is_none();
        if coding.eq_ignore_ascii_case("gzip") {
            return allowed;
        }
        if coding == "*" {
            wildcard = allowed;
        }
    }
    wildcard
}

fn compressible(headers: &HeaderMap) -> bool {
    let mime = mime(headers);
    mime != "text/event-stream"
        && (mime.starts_with("text/")
            || js(&mime)
            || matches!(
                &*mime,
                "application/json" | "application/xml" | "application/wasm"
            )
            || mime.ends_with("+json")
            || mime.ends_with("+xml"))
}

pub(super) fn encode(mut response: Response<Body>) -> Response<Body> {
    let status = response.status();
    let headers = response.headers_mut();
    if status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT
                | StatusCode::RESET_CONTENT
                | StatusCode::NOT_MODIFIED
                | StatusCode::PARTIAL_CONTENT
        )
        || headers.contains_key(header::CONTENT_ENCODING)
        || headers.contains_key(header::CONTENT_RANGE)
        || length(headers).is_some_and(|len| len < 512)
        || tokens(headers, header::CACHE_CONTROL).any(|t| t.eq_ignore_ascii_case("no-transform"))
        || !compressible(headers)
    {
        return response;
    }
    headers.remove(header::CONTENT_LENGTH);
    headers.remove(header::ACCEPT_RANGES);
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    if !tokens(headers, header::VARY).any(|t| t == "*" || t.eq_ignore_ascii_case("accept-encoding"))
    {
        headers.append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    if let Some(tag) = headers.get_mut(header::ETAG) {
        if tag.as_bytes().starts_with(b"\"") {
            let weak = [b"W/".as_slice(), tag.as_bytes()].concat();
            *tag = HeaderValue::from_bytes(&weak).expect("prefixing a valid header");
        }
    }
    response.map(gzip)
}

// Batch ready chunks, but flush immediately when a streaming app pauses.
fn gzip(body: Body) -> Body {
    let encoder = GzEncoder::new(Vec::new(), Compression::new(4));
    let frames = stream::try_unfold((body, Some(encoder)), |(mut body, encoder)| async move {
        let Some(mut encoder) = encoder else {
            return Ok::<_, BoxError>(None);
        };
        let mut next = body.frame().await;
        let mut remaining = 64 * 1024usize;
        loop {
            let Some(data) = next.transpose()?.and_then(|frame| frame.into_data().ok()) else {
                // The relay strips Trailer and ends the representation here.
                return Ok(Some((
                    Frame::data(Bytes::from(encoder.finish()?)),
                    (body, None),
                )));
            };
            encoder.write_all(&data)?;
            // Charge even empty chunks so a producer cannot monopolize a poll.
            remaining = remaining.saturating_sub(data.len().max(1));
            if remaining == 0 {
                break;
            }
            let Some(ready) = body.frame().now_or_never() else {
                break;
            };
            next = ready;
        }
        encoder.flush()?;
        let bytes = Bytes::from(std::mem::take(encoder.get_mut()));
        Ok(Some((Frame::data(bytes), (body, Some(encoder)))))
    });
    StreamBody::new(frames).boxed_unsync()
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;

    fn asset() -> Response<Body> {
        Response::builder()
            .header("content-type", "application/javascript")
            .header("content-length", "512")
            .header("accept-ranges", "bytes")
            .header("etag", r#""asset""#)
            .header("vary", "Origin")
            .body(
                Full::new(Bytes::from(vec![b'x'; 512]))
                    .map_err(BoxError::from)
                    .boxed_unsync(),
            )
            .unwrap()
    }

    #[test]
    fn negotiation() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));
        for (value, accepted) in [
            ("br, GZIP; Q=0.2", true),
            ("*", true),
            ("gzip;q=0, *", false),
            ("br", false),
            ("*;q=0", false),
            ("gzip;q=invalid", false),
            ("gzip;q=1.1", false),
            ("gzip;q=0.000", false),
        ] {
            headers.insert("accept-encoding", HeaderValue::from_static(value));
            assert_eq!(accepts_gzip(&headers), accepted, "{value}");
        }
        headers.insert("accept-encoding", HeaderValue::from_static("*"));
        headers.append("accept-encoding", HeaderValue::from_static("gzip;q=0"));
        assert!(!accepts_gzip(&headers));
    }

    #[test]
    fn mime_types() {
        let compressible = |mime: &'static str| {
            compressible(&HeaderMap::from_iter([(
                header::CONTENT_TYPE,
                HeaderValue::from_static(mime),
            )]))
        };
        for mime in [
            "Text/HTML; charset=utf-8",
            "text/css",
            "text/x-component",
            "application/javascript",
            "application/ecmascript",
            "application/json",
            "application/problem+json",
            "application/xml",
            "image/svg+xml",
            "application/wasm",
        ] {
            assert!(compressible(mime), "{mime}");
        }
        for mime in [
            "text/event-stream; charset=utf-8",
            "image/png",
            "application/octet-stream",
        ] {
            assert!(!compressible(mime), "{mime}");
        }
    }

    #[test]
    fn excluded_responses_keep_headers() {
        for code in [101, 204, 205, 206, 304] {
            let mut r = asset();
            *r.status_mut() = StatusCode::from_u16(code).unwrap();
            assert!(!encode(r).headers().contains_key("content-encoding"));
        }
        for (name, value) in [
            ("content-type", "text/event-stream"),
            ("content-length", "511"),
            ("content-encoding", "br"),
            ("content-range", "bytes 0-511/900"),
            ("cache-control", "public, no-transform"),
        ] {
            let mut r = asset();
            r.headers_mut()
                .insert(name, HeaderValue::from_static(value));
            let original = r.headers().clone();
            assert_eq!(encode(r).headers(), &original);
        }
    }

    #[test]
    fn headers_preserve_variants_and_validators() {
        let r = encode(asset());
        assert_eq!(r.headers()["content-encoding"], "gzip");
        assert!(!r.headers().contains_key("content-length"));
        assert!(!r.headers().contains_key("accept-ranges"));
        assert_eq!(r.headers()["etag"], r#"W/"asset""#);
        assert_eq!(
            tokens(r.headers(), header::VARY).collect::<Vec<_>>(),
            ["Origin", "Accept-Encoding"]
        );
        for vary in ["Origin, ACCEPT-Encoding", "*"] {
            let mut r = asset();
            r.headers_mut()
                .insert("vary", HeaderValue::from_static(vary));
            r.headers_mut()
                .insert("etag", HeaderValue::from_static(r#"W/"weak""#));
            let r = encode(r);
            assert_eq!(r.headers().get_all("vary").iter().count(), 1);
            assert_eq!(r.headers()["etag"], r#"W/"weak""#);
        }
    }

    #[tokio::test]
    async fn ready_chunks_share_one_gzip_frame() {
        let frames = stream::iter(
            (0..100).map(|_| Ok::<_, BoxError>(Frame::data(Bytes::from_static(b"abc")))),
        );
        let mut body = gzip(StreamBody::new(frames).boxed_unsync());
        let data = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert!(body.frame().await.is_none());
        let mut decoder = flate2::write::GzDecoder::new(Vec::new());
        decoder.write_all(&data).unwrap();
        assert_eq!(decoder.finish().unwrap(), b"abc".repeat(100));
    }

    #[tokio::test]
    async fn first_frame_decodes_while_upstream_is_pending() {
        use futures_util::StreamExt;
        let frames = stream::iter([Ok::<_, BoxError>(Frame::data(Bytes::from_static(b"first")))])
            .chain(stream::pending());
        let mut body = gzip(StreamBody::new(frames).boxed_unsync());
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let mut decoder = flate2::write::GzDecoder::new(Vec::new());
        decoder.write_all(frame.data_ref().unwrap()).unwrap();
        decoder.flush().unwrap();
        assert_eq!(decoder.get_ref(), b"first");
    }
}
