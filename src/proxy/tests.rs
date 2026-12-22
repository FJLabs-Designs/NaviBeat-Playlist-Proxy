use super::*;
use tower::ServiceExt;

const BASE: &str =
    r#"{"subsonic-response":{"status":"ok","playlists":{"playlist":[{"id":"local"}]}}}"#;
const FAILED: &str = r#"{"subsonic-response":{"status":"failed","error":{"code":40}}}"#;
const XML: &str = r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok"><playlists/></subsonic-response>"#;

async fn upstream(req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let h = parts.headers;
    let params = format!(
        "{}&{}",
        parts.uri.query().unwrap_or_default(),
        String::from_utf8(to_bytes(body, LIMIT).await.unwrap().to_vec()).unwrap()
    );
    match parts.uri.path().trim_end_matches(".view") {
        "/rest/getPlaylists" => {
            assert!(!h.contains_key("x-forwarded-for") && !h.contains_key("x-hidden"));
            if params.contains("u=listener") {
                assert!(!h.contains_key(RANGE) && !h.contains_key(IF_NONE_MATCH));
                assert_eq!(h[ACCEPT_ENCODING], "identity");
            }
            let data = if params.contains("t=bad") {
                FAILED
            } else if params.contains("f=xml") {
                XML
            } else if params.contains("f=broken") {
                "<invalid"
            } else {
                BASE
            };
            ([(ETAG, "obsolete")], data).into_response()
        }
        "/rest/stream" => {
            assert_eq!(h[RANGE], "bytes=2-4");
            (
                StatusCode::PARTIAL_CONTENT,
                [
                    (CONTENT_RANGE, "bytes 2-4/10"),
                    (CONTENT_TYPE, "audio/flac"),
                ],
                "cde",
            )
                .into_response()
        }
        "/image.jpg" => {
            assert!(!h.contains_key(AUTHORIZATION) && !h.contains_key(COOKIE));
            assert!(parts.uri.query().is_none());
            ([(CONTENT_TYPE, "image/jpeg")], "cover").into_response()
        }
        _ => params.into_response(),
    }
}

async fn app() -> Router {
    fixture(false).await
}

async fn fixture(with_art: bool) -> Router {
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", socket.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(socket, Router::new().fallback(upstream))
            .await
            .unwrap()
    });
    let mut catalog = crate::Catalog {
        status: "ok".into(),
        tidal: "disabled".into(),
        ..Default::default()
    };
    if with_art {
        catalog.lists.insert("tidal-stream-owned-abc".into(),json!({"id":"tidal-stream-owned-abc","coverArt":"tidal-stream-art-test","_art":format!("{target}/image.jpg"),"entry":[]}));
    }
    catalog.lists.insert("lb-stream-test".into(),json!({"id":"lb-stream-test","name":"Sun & Rain","owner":"ListenBrainz","public":false,"entry":[{"title":"Rain","isDir":false}]}));
    let mut proxy = Proxy::new(
        Arc::new(std::sync::RwLock::new(catalog)),
        "listener".into(),
        target.clone(),
    )
    .unwrap();
    proxy.cdn = format!("{target}/");
    Router::new()
        .fallback(super::proxy)
        .with_state(Arc::new(proxy))
}

#[tokio::test]
async fn private_artwork_is_authenticated_and_isolated() {
    let app = fixture(true).await;
    for fmt in ["json", "xml"] {
        let data = send(
            &app,
            &format!("/rest/getPlaylist?id=tidal-stream-owned-abc&u=listener&f={fmt}"),
            "",
        )
        .await
        .2;
        assert!(data.contains("tidal-stream-art-test") && !data.contains("image.jpg"));
    }
    let url = "/rest/getCoverArt.view?id=al-tidal-stream-art-test";
    assert_eq!(send(&app, url, "u=other").await.0, 404);
    assert_eq!(send(&app, url, "u=listener&t=bad").await.2, FAILED);
    let (status, h, data) = send(&app, url, "u=listener&f=xml").await;
    assert_eq!(status, 200);
    assert_eq!(h[CONTENT_TYPE], "image/jpeg");
    assert_eq!(h[CACHE_CONTROL], "private, max-age=86400");
    assert_eq!(data, "cover");
}

async fn send(app: &Router, url: &str, form: &str) -> (u16, HeaderMap, String) {
    let req = Request::builder()
        .uri(url)
        .method(if form.is_empty() { "GET" } else { "POST" })
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(COOKIE, "session=test")
        .header(AUTHORIZATION, "test")
        .header("x-forwarded-for", "hidden")
        .header(CONNECTION, "X-Hidden")
        .header("x-hidden", "secret")
        .header(RANGE, "bytes=2-4")
        .header(IF_NONE_MATCH, "old")
        .body(Body::from(form.to_owned()))
        .unwrap();
    let (parts, body) = app.clone().oneshot(req).await.unwrap().into_parts();
    (
        parts.status.as_u16(),
        parts.headers,
        String::from_utf8(to_bytes(body, LIMIT).await.unwrap().to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn python_wire_fixtures() {
    let app = app().await;
    let (status, h, data) = send(&app, "/rest/getPlaylists.view?u=listener", "").await;
    assert_eq!(status, 200);
    assert_eq!(h[CACHE_CONTROL], "private, no-store");
    assert!(!h.contains_key(ETAG));
    assert_eq!(
        data,
        r#"{"subsonic-response": {"status": "ok", "playlists": {"playlist": [{"id": "lb-stream-test", "name": "Sun & Rain", "owner": "listener", "public": false}, {"id": "local"}]}}}"#
    );
    assert_eq!(
        send(&app, "/rest/getPlaylist", "u=listener&id=lb-stream-test")
            .await
            .2,
        r#"{"subsonic-response": {"status": "ok", "playlist": {"id": "lb-stream-test", "name": "Sun & Rain", "owner": "listener", "public": false, "entry": [{"title": "Rain", "isDir": false}]}}}"#
    );
    assert_eq!(
        send(
            &app,
            "/rest/getPlaylist?u=listener&id=lb-stream-missing",
            ""
        )
        .await
        .2,
        r#"{"subsonic-response": {"status": "failed", "error": {"code": 70, "message": "Mix not ready"}}}"#
    );
    let prefix = "<?xml version='1.0' encoding='utf-8'?>\n<subsonic-response xmlns=\"http://subsonic.org/restapi\" ";
    for (op, suffix) in [
        (
            "getPlaylists",
            r#"status="ok"><playlists><playlist id="lb-stream-test" name="Sun &amp; Rain" owner="listener" public="false" /></playlists>"#,
        ),
        (
            "getPlaylist.view?id=lb-stream-test",
            r#"status="ok"><playlist id="lb-stream-test" name="Sun &amp; Rain" owner="listener" public="false"><entry title="Rain" isDir="false" /></playlist>"#,
        ),
        (
            "getPlaylist?id=lb-stream-missing",
            r#"status="failed"><error code="70" message="Mix not ready" />"#,
        ),
    ] {
        assert_eq!(
            send(&app, &format!("/rest/{op}"), "u=listener&f=xml")
                .await
                .2,
            format!("{prefix}{suffix}</subsonic-response>")
        );
    }
}

#[tokio::test]
async fn authentication_and_private_writes() {
    let app = app().await;
    for op in [
        "updatePlaylist",
        "deletePlaylist",
        "createPlaylist",
        "star",
        "unstar",
        "download",
    ] {
        let (status, _, text) = send(
            &app,
            &format!("/rest/{op}.view"),
            "u=listener&playlistId=tidal-stream-abc",
        )
        .await;
        assert_eq!(status, 403);
        assert_eq!(text, "Recommendation playlists are read-only");
    }
    for form in [
        "u=other",
        "u=listener&u=listener",
        "u=listener&username=other",
    ] {
        assert_eq!(
            send(&app, "/rest/getPlaylist?id=lb-stream-test", form)
                .await
                .0,
            404
        );
    }
    assert_eq!(send(&app, "/rest/getPlaylists?u=other", "").await.2, BASE);
    assert_eq!(
        send(
            &app,
            "/rest/getPlaylist?id=lb-stream-test&u=listener&t=bad",
            ""
        )
        .await
        .2,
        FAILED
    );
    assert_eq!(
        send(
            &app,
            "/rest/getPlaylist?id=lb-stream-test&u=listener&f=broken",
            ""
        )
        .await
        .0,
        502
    );
    assert_eq!(
        send(&app, "/rest/getPlaylists?u=listener&f=broken", "")
            .await
            .2,
        "<invalid"
    );
}

#[tokio::test]
async fn health_and_passthrough() {
    let app = app().await;
    assert_eq!(
        send(&app, "/healthz", "").await.2,
        r#"{"up": true, "ready": 1, "listenbrainz": {"ready": 1, "status": "ok", "error": null}, "tidal": {"ready": 0, "status": "disabled"}}"#
    );
    let (status, h, data) = send(&app, "/rest/stream.view?id=ext-tidal-song-134", "").await;
    assert_eq!(status, 206);
    assert_eq!(h[CONTENT_RANGE], "bytes 2-4/10");
    assert_eq!(data, "cde");
    assert_eq!(
        send(
            &app,
            "/rest/updatePlaylist",
            "playlistId=normal&songIdToAdd=34"
        )
        .await
        .2,
        "&playlistId=normal&songIdToAdd=34"
    );
    assert_eq!(
        send(&app, "/rest/getCoverArt.view?id=al-ext-tidal-album-47", "")
            .await
            .2,
        "id=ext-tidal-album-47&"
    );
    assert_eq!(
        send(&app, "/rest/getCoverArt", "id=al-ext-tidal-album-47")
            .await
            .2,
        "&id=ext-tidal-album-47"
    );
    assert_eq!(
        send(&app, "/rest/getCoverArt?id=al-local", "").await.2,
        "id=al-local&"
    );
}
