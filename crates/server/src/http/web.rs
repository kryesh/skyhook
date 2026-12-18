//! The web client: the page every path outside the server's own answers, and the files it
//! loads, all of them the server's, under the build they make.

use std::{borrow::Cow, collections::HashMap, sync::Arc};

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{
        HeaderMap, HeaderName, Method, Uri,
        header::{
            CACHE_CONTROL, CONTENT_ENCODING, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
            REFERRER_POLICY, VARY, X_CONTENT_TYPE_OPTIONS,
        },
    },
    response::{IntoResponse, Response},
    routing::get,
};
use sha2::Digest as _;
use skyhook_display::wire::Build;

use crate::{Error, settings::PublicUrl};

/// The paths that are the server's own, below each of which a path no route serves is
/// refused as one, never answered with the page. `/favicon.ico` is what a browser asks for
/// of a page that names no icon, which ours does.
const RESERVED: [&str; 8] = [
    "/api",
    "/link",
    "/display",
    "/download",
    "/sign-in/oidc",
    "/healthz",
    "/assets",
    "/favicon.ico",
];

/// The file the page is made from, which names its base and its build by these.
const PAGE: &str = "index.html";
const BASE: &str = "%skyhook.base%";
const BUILD: &str = "%skyhook.build%";

/// A file's brotli copy is staged beside it under this suffix.
const BROTLI: &str = ".br";

/// What the page and every file it loads are served with. The browser loads nothing that
/// is not the server's own, and runs no script but the client's.
const GUARDED: [(HeaderName, &str); 4] = [
    (
        CONTENT_SECURITY_POLICY,
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; \
         img-src 'self' blob: data:; font-src 'self'; connect-src 'self'; \
         manifest-src 'self'; object-src 'none'; base-uri 'self'; form-action 'self'",
    ),
    (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (REFERRER_POLICY, "no-referrer"),
    (
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    ),
];

/// The client's files as a build of it staged them, which make its build.
pub struct WebClient {
    build: Build,
    page: Option<Bytes>,
    assets: HashMap<String, Asset>,
}

struct Asset {
    kind: &'static str,
    plain: Bytes,
    brotli: Option<Bytes>,
}

impl WebClient {
    /// The client made of the files `names` lists, each of which `load` reads: the page
    /// from `index.html`, and every other file as an asset, served compressed where a
    /// copy of it under `.br` is among them.
    pub fn from_embedded_assets<N: AsRef<str>>(
        names: impl IntoIterator<Item = N>,
        load: impl Fn(&str) -> Option<Cow<'static, [u8]>>,
    ) -> Self {
        let mut files: Vec<(String, Bytes)> = (names.into_iter())
            .filter_map(|name| {
                let name = name.as_ref();
                let bytes = match load(name)? {
                    Cow::Borrowed(bytes) => Bytes::from_static(bytes),
                    Cow::Owned(bytes) => Bytes::from(bytes),
                };
                Some((name.to_owned(), bytes))
            })
            .collect();
        files.sort_by(|(one, _), (other, _)| one.cmp(other));
        let mut digest = sha2::Sha256::new();
        for (name, bytes) in &files {
            for part in [name.as_bytes(), bytes] {
                digest.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
                digest.update(part);
            }
        }
        let digest: [u8; 32] = digest.finalize().into();
        let build = Build::from_bytes(*digest.first_chunk().expect("a digest has 32 bytes"));
        let (mut page, mut assets, mut compressed) = (None, HashMap::new(), Vec::new());
        for (name, bytes) in files {
            match name.strip_suffix(BROTLI) {
                Some(of) => compressed.push((of.to_owned(), bytes)),
                None if name == PAGE => page = Some(bytes),
                None => {
                    let (kind, plain, brotli) = (kind(&name), bytes, None);
                    assets.insert(
                        name,
                        Asset {
                            kind,
                            plain,
                            brotli,
                        },
                    );
                }
            }
        }
        for (of, bytes) in compressed {
            if let Some(asset) = assets.get_mut(&of) {
                asset.brotli = Some(bytes);
            }
        }
        Self {
            build,
            page,
            assets,
        }
    }
}

/// A server whose client was not built: it has no page, and its build is that of no files.
impl Default for WebClient {
    fn default() -> Self {
        Self::from_embedded_assets([""; 0], |_| None)
    }
}

/// The client as a deployment serves it, its page given the base and the build.
#[derive(Clone)]
pub(crate) struct Site(Arc<WebClient>);

impl Site {
    /// `client` under `url`, its public URL, whose path is the page's base.
    pub(crate) fn new(mut client: WebClient, url: &PublicUrl) -> Self {
        let (base, build) = (url.base().replace('&', "&amp;"), client.build.to_string());
        client.page = client.page.map(|page| {
            let page = String::from_utf8_lossy(&page);
            Bytes::from(page.replace(BASE, &base).replace(BUILD, &build))
        });
        Self(Arc::new(client))
    }

    pub(crate) fn build(&self) -> Build {
        self.0.build
    }

    /// Whether there is a page to serve: a debug server started before the client was
    /// staged has none.
    pub(crate) fn has_page(&self) -> bool {
        self.0.page.is_some()
    }
}

pub(super) fn routes<S: Clone + Send + Sync + 'static>(site: Site) -> Router<S> {
    Router::new()
        .route("/assets/{build}/{*path}", get(asset))
        .fallback(page)
        .with_state(site)
}

/// The page, for a `GET` of any path that is not the server's own; anything else is
/// refused as no route.
async fn page(State(site): State<Site>, method: Method, uri: Uri) -> Result<Response, Error> {
    let path = uri.path();
    let reserved = RESERVED.iter().any(|reserved| {
        (path.strip_prefix(reserved)).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    });
    let page = match (&method, reserved, &site.0.page) {
        (&Method::GET | &Method::HEAD, false, Some(page)) => page.clone(),
        _ => return Err(Error::NoRoute),
    };
    let headers = [
        (CONTENT_TYPE, kind(PAGE)),
        // Every load asks again, so a tab opened after an upgrade loads the new build.
        (CACHE_CONTROL, "no-cache"),
    ];
    Ok((GUARDED, headers, page).into_response())
}

/// A file of this build, compressed where the browser takes brotli and a copy is staged.
/// One of another build is not served: the page that asks for it is of another build.
async fn asset(
    State(site): State<Site>,
    Path((build, path)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, Error> {
    let served = &site.0;
    let asset = match build.parse::<Build>() {
        Ok(build) if build == served.build => served.assets.get(&path),
        _ => None,
    };
    let asset = asset.ok_or(Error::NoRoute)?;
    let kept = [
        (CONTENT_TYPE, asset.kind),
        (CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];
    let response = match &asset.brotli {
        Some(brotli) if super::accepts_encoding(&headers, "br") => {
            let encoded = [(CONTENT_ENCODING, "br"), (VARY, "accept-encoding")];
            (GUARDED, kept, encoded, brotli.clone()).into_response()
        }
        Some(_) => (
            GUARDED,
            kept,
            [(VARY, "accept-encoding")],
            asset.plain.clone(),
        )
            .into_response(),
        None => (GUARDED, kept, asset.plain.clone()).into_response(),
    };
    Ok(response)
}

/// The media type a file is served as, by its extension.
fn kind(name: &str) -> &'static str {
    match name.rsplit_once('.').map_or("", |(_, extension)| extension) {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "wasm" => "application/wasm",
        "woff2" => "font/woff2",
        "svg" => "image/svg+xml",
        "txt" => "text/plain; charset=utf-8",
        "json" => "application/json",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode, header::ACCEPT_ENCODING},
    };
    use tower::ServiceExt as _;

    use super::*;

    /// A client of a page, a script staged with its brotli copy, and the wasm without one.
    fn client() -> WebClient {
        let files: [(&str, &[u8]); 4] = [
            (
                PAGE,
                b"<base href=\"%skyhook.base%\"><script src=\"assets/%skyhook.build%/boot.js\">",
            ),
            ("boot.js", b"import init from \"./skyhook-web.js\";"),
            ("boot.js.br", b"brotli"),
            ("skyhook-web_bg.wasm", b"\0asm"),
        ];
        let load = |name: &str| (files.iter()).find(|(file, _)| *file == name);
        let load = |name: &str| load(name).map(|(_, bytes)| Cow::Borrowed(*bytes));
        WebClient::from_embedded_assets(files.map(|(name, _)| name), load)
    }

    async fn get(
        site: &Site,
        path: &str,
        encodings: Option<&str>,
    ) -> (StatusCode, HeaderMap, Bytes) {
        let mut request = Request::get(path);
        if let Some(encodings) = encodings {
            request = request.header(ACCEPT_ENCODING, encodings);
        }
        let routes = routes::<()>(site.clone());
        let response = routes.oneshot(request.body(Body::empty()).unwrap());
        let (parts, body) = response.await.unwrap().into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (parts.status, parts.headers, body)
    }

    /// Any path not the server's own answers the page, under the public URL's path and with
    /// the build its assets are fetched under; the server's own paths keep their refusal.
    /// An asset of the build is kept for good, brotli where it is accepted and staged, and
    /// one of another build is not found.
    #[tokio::test]
    async fn the_page_and_its_assets_are_served_under_the_build() {
        let site = Site::new(client(), &"https://skyhook.example/hosted".parse().unwrap());
        let build = site.build();
        for path in ["/", "/sessions/0123", "/docs/guide"] {
            let (status, headers, page) = get(&site, path, None).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(headers[CACHE_CONTROL], "no-cache");
            assert_eq!(headers[CONTENT_SECURITY_POLICY], GUARDED[0].1);
            let expected =
                format!("<base href=\"/hosted/\"><script src=\"assets/{build}/boot.js\">");
            assert_eq!(page, expected.as_bytes(), "{path}");
        }
        for path in [
            "/api",
            "/api/v2/server",
            "/display/more",
            "/healthz",
            "/assets/x",
            "/favicon.ico",
        ] {
            let (status, _, body) = get(&site, path, None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body["error"], "no_route", "{path}");
        }

        let script = format!("/assets/{build}/boot.js");
        for (encodings, encoded) in [
            (None, false),
            (Some("gzip, deflate"), false),
            (Some("gzip, br;q=0"), false),
            (Some("gzip, deflate, br, zstd"), true),
        ] {
            let (status, headers, body) = get(&site, &script, encodings).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(
                headers[CACHE_CONTROL],
                "public, max-age=31536000, immutable"
            );
            assert_eq!(headers[CONTENT_TYPE], "text/javascript; charset=utf-8");
            assert_eq!(
                headers.contains_key(CONTENT_ENCODING),
                encoded,
                "{encodings:?}"
            );
            let expected: &[u8] = match encoded {
                true => b"brotli",
                false => b"import init from \"./skyhook-web.js\";",
            };
            assert_eq!(body, expected, "{encodings:?}");
        }
        let wasm = format!("/assets/{build}/skyhook-web_bg.wasm");
        let (_, headers, _) = get(&site, &wasm, Some("br")).await;
        assert_eq!(headers[CONTENT_TYPE], "application/wasm");
        assert!(!headers.contains_key(CONTENT_ENCODING));

        let other = Build::from_bytes([7; 8]);
        for path in [
            format!("/assets/{other}/boot.js"),
            format!("/assets/{build}/page.js"),
        ] {
            assert_eq!(
                get(&site, &path, None).await.0,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }
}
