//! Embedded static assets of the Legion web interface (`apps/ui`), served at `/`.

use std::io::Read;

use axum::body::Body;
use axum::http::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, HeaderValue,
    IF_NONE_MATCH, VARY,
};
use axum::http::{HeaderMap, Response, StatusCode};
use flate2::read::GzDecoder;

/// One file of the interface. `packed` ones are stored as gzip.
pub(crate) struct Asset {
    bytes: &'static [u8],
    content_type: &'static str,
    packed: bool,
}

include!(concat!(env!("OUT_DIR"), "/ui_assets.rs"));

/// Strict content security policy applied to every HTTP door response.
pub(crate) const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; media-src 'self'; connect-src 'self'; manifest-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Serves one embedded asset. Returns `None` for any path outside the embedded set.
///
/// The page and every plain path are asked for anew each time and answered `304 Not Modified`
/// while the build is the same. The page names its scripts and styles under `/ui-<build>/`, which a
/// browser keeps: another build has another folder. That of an earlier build is gone, so a page
/// left open over an update never mixes the two.
pub(crate) fn serve(path: &str, headers: &HeaderMap, head_only: bool) -> Option<Response<Body>> {
    let (path, keep) = match path.strip_prefix("/ui-") {
        None => (path, false),
        Some(rest) => match rest.strip_prefix(BUILD) {
            Some(inner) if !matches!(inner, "/" | "/index.html") => (inner, true),
            _ => return Some(gone()),
        },
    };
    let asset = match get(path) {
        Some(asset) => asset,
        None if keep => return Some(gone()),
        None => return None,
    };
    let gzip = asset.packed && accepts_gzip(headers);
    let etag = format!("\"{BUILD}{}\"", if gzip { "-gz" } else { "" });

    let mut response = if matches_etag(headers, &etag) {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        let body = if head_only {
            Body::empty()
        } else if asset.packed && !gzip {
            let mut plain = Vec::new();
            if let Err(error) = GzDecoder::new(asset.bytes).read_to_end(&mut plain) {
                unreachable!("an embedded file does not unpack: {error}");
            }
            Body::from(plain)
        } else {
            Body::from(asset.bytes)
        };
        let mut response = Response::new(body);
        let out = response.headers_mut();
        out.insert(CONTENT_TYPE, HeaderValue::from_static(asset.content_type));
        if gzip {
            out.insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        response
    };
    let out = response.headers_mut();
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        out.insert(ETAG, etag);
    }
    if asset.packed {
        out.insert(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    out.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(if keep {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        }),
    );
    Some(response)
}

fn gone() -> Response<Body> {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NOT_FOUND;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The comma-separated entries of every `name` header.
fn listed(headers: &HeaderMap, name: axum::http::HeaderName) -> impl Iterator<Item = &str> {
    headers
        .get_all(name)
        .into_iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    listed(headers, ACCEPT_ENCODING).any(|entry| {
        let (name, weight) = entry.split_once(';').unwrap_or((entry, ""));
        let refused = weight
            .trim()
            .strip_prefix("q=")
            .and_then(|q| q.parse::<f32>().ok())
            == Some(0.0);
        name.trim().eq_ignore_ascii_case("gzip") && !refused
    })
}

fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    listed(headers, IF_NONE_MATCH)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn embedded_set_contains_ui_and_excludes_design_and_tests() {
        assert!(get("/").is_some());
        assert!(get("/index.html").is_some());
        assert!(get("/styles.css").is_some());
        assert!(get("/app.js").is_some());
        assert!(get("/css/files.css").is_some());
        assert!(get("/fonts/instrument-sans.woff2").is_some());
        assert!(get("/manifest.webmanifest").is_some());
        assert!(get("/icons/legion.svg").is_some());
        assert!(get("/design/prototype.html").is_none());
        assert!(get("/lib/test/format.test.mjs").is_none());
        assert!(get("/vendor/README.md").is_none());
        assert!(get("/../node.toml").is_none());
        assert!(get("/lib/").is_none());
    }

    fn asked(name: axum::http::HeaderName, value: &str) -> HeaderMap {
        HeaderMap::from_iter([(name, HeaderValue::from_str(value).unwrap())])
    }

    async fn text(response: Response<Body>) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[test]
    fn conditional_get_returns_not_modified_for_matching_etag() {
        for encoding in ["gzip", "identity"] {
            let mut headers = asked(ACCEPT_ENCODING, encoding);
            let etag = serve("/", &headers, false).unwrap().headers()[ETAG].clone();
            headers.insert(IF_NONE_MATCH, etag.clone());
            let reply = serve("/", &headers, false).unwrap();
            assert_eq!(reply.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(reply.headers()[ETAG], etag);
            assert_eq!(reply.headers()[CACHE_CONTROL], "no-cache");
        }
        // What was kept in one encoding does not stand for the other.
        let mut headers = asked(ACCEPT_ENCODING, "gzip");
        headers.insert(IF_NONE_MATCH, format!("\"{BUILD}\"").parse().unwrap());
        assert_eq!(
            serve("/", &headers, false).unwrap().status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn text_is_sent_compressed_only_to_who_accepts_it() {
        let source = include_str!("../../../../apps/ui/app.js");
        for accepted in ["gzip, deflate, br", "br;q=1, GZIP;q=0.5"] {
            let reply = serve("/app.js", &asked(ACCEPT_ENCODING, accepted), false).unwrap();
            assert_eq!(reply.headers()[CONTENT_ENCODING], "gzip");
            assert_eq!(reply.headers()[VARY], "Accept-Encoding");
            let sent = axum::body::to_bytes(reply.into_body(), usize::MAX)
                .await
                .unwrap();
            assert!(sent.len() * 3 < source.len(), "{} bytes", sent.len());
            let mut plain = String::new();
            GzDecoder::new(&sent[..])
                .read_to_string(&mut plain)
                .unwrap();
            assert_eq!(plain, source);
        }
        for accepted in ["identity", "gzip;q=0", "br"] {
            let reply = serve("/app.js", &asked(ACCEPT_ENCODING, accepted), false).unwrap();
            assert!(!reply.headers().contains_key(CONTENT_ENCODING));
            assert_eq!(text(reply).await, source);
        }
        let font = serve(
            "/fonts/instrument-sans.woff2",
            &asked(ACCEPT_ENCODING, "gzip"),
            false,
        );
        assert!(!font.unwrap().headers().contains_key(CONTENT_ENCODING));
    }

    #[tokio::test]
    async fn the_worker_lists_only_files_of_its_own_build() {
        let none = HeaderMap::new();
        let reply = serve("/sw.js", &none, false).unwrap();
        // Kept by the browser it could never notice another build.
        assert_eq!(reply.headers()[CACHE_CONTROL], "no-cache");
        let worker = text(reply).await;
        let head = worker.lines().next().unwrap();
        assert!(head.contains(&format!("id: {BUILD:?}")), "{head}");
        let (_, files) = head.split_once("files: [").unwrap();
        let files: Vec<&str> = files.split('"').filter(|p| p.starts_with('/')).collect();
        assert!(files.contains(&"/") && files.contains(&"/manifest.webmanifest"));
        assert!(files.len() > 50 && !files.contains(&"/sw.js"));
        assert!(!files.iter().any(|file| file.contains("/link/mock")));
        for file in files {
            let reply = serve(file, &none, false).unwrap();
            assert_eq!(reply.status(), StatusCode::OK, "{file}");
            assert!(reply.headers()[ETAG].to_str().unwrap().contains(BUILD));
        }
    }

    #[tokio::test]
    async fn the_page_names_its_files_in_this_builds_folder_where_they_may_be_kept() {
        let none = HeaderMap::new();
        let page = text(serve("/", &none, false).unwrap()).await;
        let mut kept = 0;
        for link in page.split('"').filter(|part| part.starts_with('/')) {
            let reply = serve(link, &none, false).unwrap();
            assert_eq!(reply.status(), StatusCode::OK, "{link}");
            if [".js", ".css", ".woff2"]
                .iter()
                .any(|end| link.ends_with(end))
            {
                assert_eq!(
                    reply.headers()[CACHE_CONTROL],
                    "public, max-age=31536000, immutable",
                    "{link}"
                );
                kept += 1;
            } else {
                assert_eq!(reply.headers()[CACHE_CONTROL], "no-cache", "{link}");
            }
        }
        assert!(kept > 2, "{page}");

        for path in [
            "/ui-0123456789abcdef0123456789abcdef/app.js".to_owned(),
            format!("/ui-{BUILD}/"),
            format!("/ui-{BUILD}/index.html"),
            format!("/ui-{BUILD}/nothing.js"),
            format!("/ui-{BUILD}"),
        ] {
            let reply = serve(&path, &none, false).unwrap();
            assert_eq!(reply.status(), StatusCode::NOT_FOUND, "{path}");
            assert_eq!(reply.headers()[CACHE_CONTROL], "no-store", "{path}");
        }
    }
}
