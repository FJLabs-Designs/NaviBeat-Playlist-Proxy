use crate::{LIMIT, Shared, art, http, limited, response};
#[cfg(test)]
mod tests;
use axum::body::HttpBody;
use axum::{
    Router,
    body::{Body, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode, header::*},
    response::{IntoResponse, Response},
};
use futures_util::future::join_all;
use reqwest::Client;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use url::form_urlencoded;

const ART: &str = "tidal-stream-art-";
const CDN: &str = "https://resources.tidal.com/";
type Failure = (StatusCode, &'static str);
const MISSING: Failure = (StatusCode::NOT_FOUND, "404: Not Found");
const BAD_GATEWAY: Failure = (StatusCode::BAD_GATEWAY, "Upstream connection problem");
const FORMAT: Failure = (StatusCode::BAD_GATEWAY, "Unexpected playlist format");

struct Proxy {
    catalog: Shared,
    user: String,
    target: String,
    relay: Client,
    metadata: Client,
    images: Client,
    cdn: String,
}

impl Proxy {
    fn new(catalog: Shared, user: String, target: String) -> reqwest::Result<Self> {
        let builder = || {
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .read_timeout(Duration::from_secs(180))
        };
        Ok(Self {
            catalog,
            user,
            target,
            relay: builder().no_gzip().no_deflate().no_brotli().build()?,
            metadata: builder().build()?,
            images: http(),
            cdn: CDN.into(),
        })
    }

    fn health(&self) -> Response {
        let c = self.catalog.read().unwrap();
        let count = |prefix: &str| c.lists.keys().filter(|k| k.starts_with(prefix)).count();
        let body = json!({"up":true,"ready":c.lists.len(),"listenbrainz":{"ready":count("lb-stream-"),"status":c.status,"error":c.error},"tidal":{"ready":count("tidal-stream-"),"status":c.tidal}});
        (
            [(CONTENT_TYPE, "application/json; charset=utf-8")],
            response::dumps(&body),
        )
            .into_response()
    }

    async fn image(&self, url: &str) -> Result<(Vec<u8>, String), Failure> {
        if !url.starts_with(&self.cdn) {
            return Err(MISSING);
        }
        let r = self.images.get(url).send().await.map_err(|_| BAD_GATEWAY)?;
        let mime = content_type(r.headers());
        if r.status() != StatusCode::OK
            || !matches!(mime.as_str(), "image/jpeg" | "image/png" | "image/webp")
        {
            return Err((StatusCode::BAD_GATEWAY, "TIDAL artwork unavailable"));
        }
        Ok((limited(r).await.map_err(|_| FORMAT)?, mime))
    }

    async fn cover(&self, id: &str) -> Result<Response, Failure> {
        let art = self
            .catalog
            .read()
            .unwrap()
            .lists
            .values()
            .find(|pl| pl["coverArt"] == id)
            .map(|pl| pl["_art"].clone())
            .ok_or(MISSING)?;
        let (data, mime) = if art.is_object() {
            let urls = art["photos"].as_array().into_iter().flatten().take(4);
            let photos = join_all(urls.map(|v| self.image(v.as_str().unwrap_or_default())))
                .await
                .into_iter()
                .map(|r| r.ok().map(|(data, _)| data))
                .collect();
            let bytes = tokio::task::spawn_blocking(move || art::render(&art, photos))
                .await
                .map_err(|_| BAD_GATEWAY)?
                .map_err(|_| FORMAT)?;
            (bytes, "image/jpeg".to_owned())
        } else {
            self.image(art.as_str().ok_or(MISSING)?).await?
        };
        Ok((
            [
                (CONTENT_TYPE, mime.as_str()),
                (CACHE_CONTROL, "private, max-age=86400"),
            ],
            data,
        )
            .into_response())
    }
}

pub fn application(catalog: Shared, user: String, target: String) -> reqwest::Result<Router> {
    Ok(Router::new()
        .fallback(proxy)
        .with_state(Arc::new(Proxy::new(catalog, user, target)?)))
}

fn content_type(headers: &HeaderMap) -> String {
    headers
        .get(CONTENT_TYPE)
        .and_then(|s| s.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn strip(headers: &mut HeaderMap, omit: &[&str]) {
    let extra: Vec<_> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_owned())
        .collect();
    for key in extra {
        headers.remove(key);
    }
    for key in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "proxy-connection",
    ]
    .iter()
    .chain(omit)
    {
        headers.remove(*key);
    }
}

fn parameters(raw: &[u8], cover: bool, pairs: &mut Vec<(String, String)>) -> Option<String> {
    let start = pairs.len();
    let mut changed = false;
    for (key, mut val) in form_urlencoded::parse(raw) {
        if cover
            && key.eq_ignore_ascii_case("id")
            && (val.starts_with("al-tidal-stream-art-") || val.starts_with("al-ext-tidal-album-"))
        {
            val.to_mut().drain(..3);
            changed = true;
        }
        pairs.push((key.to_ascii_lowercase(), val.into_owned()));
    }
    changed.then(|| {
        let mut out = form_urlencoded::Serializer::new(String::new());
        for ((key, _), (_, value)) in form_urlencoded::parse(raw).zip(&pairs[start..]) {
            out.append_pair(&key, value);
        }
        out.finish().replace("%7E", "~").replace('*', "%2A")
    })
}

async fn proxy(State(p): State<Arc<Proxy>>, req: Request) -> Result<Response, Failure> {
    let (parts, body) = req.into_parts();
    let mut path = parts.uri.path();
    if !path.starts_with('/') {
        return Err((StatusCode::BAD_REQUEST, "400: Bad Request"));
    }
    let decoded = percent_encoding::percent_decode_str(path).decode_utf8_lossy();
    if decoded == "/healthz" {
        return Ok(p.health());
    }
    let lower = decoded.to_lowercase();
    let action = lower
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let action = action.strip_suffix(".view").unwrap_or(action);
    let mut query = parts.uri.query().unwrap_or_default().to_owned();
    let mut headers = parts.headers;
    let has_body = headers.contains_key(TRANSFER_ENCODING)
        || headers.get(CONTENT_LENGTH).is_some_and(|v| v != "0")
        || body.size_hint().exact() != Some(0);
    let mut vid = None;
    let mut change = false;
    let mut buffered = None;
    let mut body = Some(body);
    if lower.starts_with("/rest/")
        && matches!(parts.method, Method::GET | Method::POST)
        && matches!(
            action,
            "getplaylist"
                | "getplaylists"
                | "getcoverart"
                | "updateplaylist"
                | "createplaylist"
                | "deleteplaylist"
                | "star"
                | "unstar"
                | "download"
        )
    {
        let mut pairs = Vec::new();
        let cover = action == "getcoverart";
        if let Some(normal) = parameters(query.as_bytes(), cover, &mut pairs) {
            query = normal;
        }
        if has_body {
            let mut bytes = to_bytes(body.take().unwrap(), LIMIT - 1)
                .await
                .map_err(|_| {
                    (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "Maximum request body size 8388608 exceeded.",
                    )
                })?;
            if content_type(&headers) == "application/x-www-form-urlencoded"
                && let Some(normal) = parameters(&bytes, cover, &mut pairs)
            {
                bytes = normal.into();
            }
            buffered = Some(bytes);
        }
        let eligible = pairs
            .iter()
            .filter(|(k, _)| k == "u")
            .map(|(_, v)| v)
            .eq([&p.user])
            && pairs
                .iter()
                .all(|(k, v)| k != "username" || v.is_empty() || v == &p.user);
        if let Some((_, id)) = pairs.into_iter().find(|(k, v)| {
            matches!(k.as_str(), "id" | "playlistid")
                && (v.starts_with("lb-stream-") || v.starts_with("tidal-stream-"))
        }) {
            if !eligible {
                return Err(MISSING);
            }
            if action != "getplaylist" && !(cover && id.starts_with(ART)) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Recommendation playlists are read-only",
                ));
            }
            vid = Some(id);
            // Authenticate virtual reads against the real playlist listing first.
            path = if lower.ends_with(".view") {
                "/rest/getPlaylists.view"
            } else {
                "/rest/getPlaylists"
            };
        }
        change = eligible && (action == "getplaylists" || vid.is_some());
    }
    strip(
        &mut headers,
        &[
            "host",
            "content-length",
            "forwarded",
            "x-forwarded-for",
            "x-real-ip",
            "x-forwarded-host",
            "x-forwarded-proto",
            "remote-user",
            "x-remote-user",
            "expect",
        ],
    );
    let client = if change {
        headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        for key in [IF_NONE_MATCH, IF_MODIFIED_SINCE, RANGE] {
            headers.remove(key);
        }
        &p.metadata
    } else {
        &p.relay
    };
    let mut url = format!("{}{path}", p.target);
    if !query.is_empty() {
        url.push('?');
        url.push_str(&query);
    }
    let mut request = client.request(parts.method, url).headers(headers);
    if let Some(bytes) = buffered {
        request = request.body(bytes);
    } else if has_body {
        request = request.body(reqwest::Body::wrap_stream(body.unwrap().into_data_stream()));
    }
    let mut upstream = request.send().await.map_err(|_| BAD_GATEWAY)?;
    let status = upstream.status();
    let mut headers = std::mem::take(upstream.headers_mut());
    if !change {
        strip(&mut headers, &[]);
        return Ok((status, headers, Body::from_stream(upstream.bytes_stream())).into_response());
    }
    let mut data = limited(upstream).await.map_err(|_| BAD_GATEWAY)?;
    if status == StatusCode::OK {
        if action == "getcoverart" {
            if response::authenticated(&data).map_err(|_| FORMAT)? {
                return p.cover(vid.as_deref().ok_or(MISSING)?).await;
            }
        } else {
            match response::amend(
                &data,
                &p.catalog.read().unwrap().lists,
                vid.as_deref(),
                &p.user,
            ) {
                Ok(new) => data = new,
                Err(_) if vid.is_some() => return Err(FORMAT),
                Err(_) => (),
            }
        }
    }
    strip(
        &mut headers,
        &[
            "content-length",
            "content-encoding",
            "etag",
            "last-modified",
            "content-md5",
        ],
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Ok((status, headers, Body::from(data)).into_response())
}
