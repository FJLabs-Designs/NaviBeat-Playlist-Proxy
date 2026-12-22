use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use regex::Regex;
use reqwest::{Client, RequestBuilder, header};
use serde_json::{Value, json};
use std::{collections::HashMap, env, path::PathBuf, sync::LazyLock, time::Duration};
use tokio::time::{Instant, sleep, sleep_until};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const JSPF: &str = "https://musicbrainz.org/doc/jspf#playlist";
const PREFIX: &str = "lb-stream-";
const LB: &str = "https://api.listenbrainz.org/1";
type Revision = (DateTime<Utc>, Uuid);
// Only sanitized messages may reach the health endpoint or logs.
type Result<T> = std::result::Result<T, String>;

fn norm(s: &str) -> String {
    s.nfkd()
        .case_fold()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn primary(s: &str) -> &str {
    static SEP: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)\s+(?:ft\.?|feat\.?|featuring|with|&|×|x)\s+|,\s+").unwrap()
    });
    SEP.find(s).map_or(s, |m| &s[..m.start()])
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn id(v: &Value) -> String {
    if v.is_number() {
        v.to_string()
    } else {
        text(v).to_owned()
    }
}

fn integer(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_f64().map(|n| n as i64))
        .or_else(|| text(v).trim().parse().ok())
        .unwrap_or_default()
}

fn track_info(track: &Value) -> Result<(&str, &str, f64)> {
    let artist = match text(&track["creator"]) {
        "" => text(&track["artist"]),
        s => s,
    };
    let mut seconds = match &track["duration"] {
        Value::Null => 0.,
        Value::String(s) if s.is_empty() => 0.,
        v => v
            .as_f64()
            .or_else(|| text(v).trim().parse().ok())
            .filter(|n| n.is_finite())
            .ok_or("ValueError")?,
    };
    if seconds > 4000. {
        seconds /= 1000.;
    }
    Ok((artist.trim(), text(&track["title"]).trim(), seconds))
}

fn best_match<'a>(
    artist: &str,
    title: &str,
    seconds: f64,
    album: &str,
    items: &'a [Value],
) -> Option<&'a Value> {
    static FEAT: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\s*[(\[]?(?:feat\.?|ft\.?|featuring)\s+.*$").unwrap());
    let artists = [norm(artist), norm(primary(artist))];
    let titles = [norm(title), norm(&FEAT.replace(title, ""))];
    let wanted = |name: &String| !name.is_empty() && titles.contains(name);
    let album = norm(album);
    let mut best = None;
    for item in items {
        let key = id(&item["id"]);
        if key.is_empty()
            || !key.bytes().all(|c| c.is_ascii_digit())
            || item["allowStreaming"] == false
            || item["streamReady"] == false
        {
            continue;
        }
        let singer = norm(text(&item["artist"]["name"]));
        let name = text(&item["title"]);
        if singer.is_empty() || !artists.contains(&singer) || name.is_empty() {
            continue;
        }
        let name = norm(name);
        let version = norm(text(&item["version"]));
        if !wanted(&format!("{name}{version}")) && !(wanted(&name) && name.contains(&version)) {
            continue;
        }
        let delta = if seconds == 0. {
            0.
        } else {
            (integer(&item["duration"]) as f64 - seconds).abs()
        };
        if delta > 6. {
            continue;
        }
        let same_album = !album.is_empty() && album == norm(text(&item["album"]["title"]));
        let rank = (same_album, singer == artists[0], -delta);
        if best.is_none_or(|(old, _)| rank > old) {
            best = Some((rank, item));
        }
    }
    best.map(|(_, item)| item)
}

pub fn song(item: &Value, position: usize) -> Value {
    let artist = &item["artist"];
    let album = &item["album"];
    let track = integer(&item["trackNumber"]);
    let disc = integer(&item["volumeNumber"]);
    let mut obj = json!({
        "id": format!("ext-tidal-song-{}", id(&item["id"])), "title": item["title"],
        "artist": artist["name"], "album": text(&album["title"]), "duration": integer(&item["duration"]),
        "isDir": false, "isVideo": false, "type": "music", "mediaType": "song",
        "track": if track == 0 { position as i64 } else { track },
        "discNumber": if disc == 0 { 1 } else { disc }
    });
    let album_id = id(&album["id"]);
    if !album_id.is_empty() && album["id"] != 0 {
        for key in ["albumId", "parent", "coverArt"] {
            obj[key] = json!(format!("ext-tidal-album-{album_id}"));
        }
    }
    let artist_id = id(&artist["id"]);
    if !artist_id.is_empty() && artist["id"] != 0 {
        obj["artistId"] = json!(format!("ext-tidal-artist-{artist_id}"));
    }
    obj
}

fn label(kind: &str) -> &'static str {
    match kind {
        "weekly-exploration" => "Weekly Exploration",
        "weekly-jams" => "Weekly Jams",
        "daily-jams" => "Daily Jams",
        _ => "",
    }
}

fn find_latest(rows: &[Value], kind: &str) -> Option<Revision> {
    let prefix = label(kind).to_lowercase();
    rows.iter()
        .filter_map(|row| {
            let rec = row.get("playlist").unwrap_or(row);
            let meta = &rec["extension"][JSPF];
            let source = text(&meta["additional_metadata"]["algorithm_metadata"]["source_patch"])
                .to_lowercase()
                .replace('_', "-");
            if source != kind
                && (!source.is_empty()
                    || prefix.is_empty()
                    || !text(&rec["title"]).to_lowercase().starts_with(&prefix))
            {
                return None;
            }
            let pid = Uuid::parse_str(
                text(&rec["identifier"])
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()?,
            )
            .ok()?;
            let raw = [&meta["last_modified_at"], &rec["date"]]
                .into_iter()
                .find(|v| !v.is_null() && **v != "");
            let stamp = match raw {
                None => DateTime::UNIX_EPOCH,
                Some(v) => {
                    let s = v.as_str()?;
                    DateTime::parse_from_rfc3339(s)
                        .map(|d| d.to_utc())
                        .or_else(|_| s.parse::<NaiveDateTime>().map(|d| d.and_utc()))
                        .or_else(|_| {
                            s.parse::<NaiveDate>()
                                .map(|d| d.and_time(Default::default()).and_utc())
                        })
                        .ok()?
                }
            };
            Some((stamp, pid))
        })
        .max()
}

struct Refresh {
    state: crate::Shared,
    client: Client,
    lb: String,
    user: String,
    hifi: String,
    token: String,
    kinds: Vec<String>,
    cache: PathBuf,
    identity: Value,
    last: HashMap<String, Revision>,
    next_lb: Instant,
    next_search: Instant,
}

impl Refresh {
    fn new(
        state: crate::Shared,
        user: String,
        hifi: String,
        kinds: Vec<String>,
        token: String,
        folder: PathBuf,
    ) -> Self {
        let identity = json!([user, env::var("NAVIDROME_USER").ok()]);
        const ESCAPE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
            .remove(b'-')
            .remove(b'_')
            .remove(b'.')
            .remove(b'~');
        Self {
            state,
            client: crate::http(),
            lb: LB.into(),
            user: percent_encoding::utf8_percent_encode(&user, ESCAPE).to_string(),
            hifi: hifi.trim_end_matches('/').into(),
            kinds,
            token: token.trim().into(),
            cache: folder.join("listenbrainz.json"),
            identity,
            last: HashMap::new(),
            next_lb: Instant::now(),
            next_search: Instant::now(),
        }
    }

    async fn restore(&self) {
        let bytes = match tokio::fs::read(&self.cache).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                eprintln!("Ignoring unreadable ListenBrainz cache");
                return;
            }
        };
        let Ok(data) = serde_json::from_slice::<Value>(&bytes) else {
            eprintln!("Ignoring invalid ListenBrainz cache");
            return;
        };
        if data["identity"] != self.identity {
            return;
        }
        let mut state = self.state.write().unwrap();
        for kind in &self.kinds {
            let key = format!("{PREFIX}{kind}");
            let pl = &data["lists"][&key];
            if pl["id"] == key
                && !text(&pl["created"]).is_empty()
                && pl["entry"].as_array().is_some_and(|a| !a.is_empty())
            {
                state.lists.insert(key, pl.clone());
            }
        }
    }

    async fn fetch(&mut self, mut request: RequestBuilder, lb: bool) -> Result<Value> {
        if lb {
            let contact = env::var("LB_CONTACT")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("https://listenbrainz.org/user/{}", self.user));
            request = request.header(
                header::USER_AGENT,
                format!("NaviBeatLibraryMix/0.1 ({contact})"),
            );
            if !self.token.is_empty() {
                request = request.header(header::AUTHORIZATION, format!("Token {}", self.token));
            }
            sleep_until(self.next_lb).await;
            self.next_lb = Instant::now() + Duration::from_millis(1100);
        } else {
            sleep_until(self.next_search).await;
            self.next_search = Instant::now() + Duration::from_millis(500);
        }
        let response = request.send().await.map_err(|e| {
            if e.is_timeout() {
                "TimeoutError"
            } else {
                "ClientError"
            }
        })?;
        let status = response.status().as_u16();
        let headers = response.headers();
        if lb
            && (status == 429
                || headers
                    .get("X-RateLimit-Remaining")
                    .is_some_and(|v| v == "0"))
        {
            let reset = headers
                .get("X-RateLimit-Reset-In")
                .and_then(|v| v.to_str().ok()?.parse().ok())
                .and_then(|s| Duration::try_from_secs_f64(s).ok())
                .and_then(|d| Instant::now().checked_add(d))
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(60));
            self.next_lb = self.next_lb.max(reset);
        }
        if status != 200 {
            return Err(format!("HTTP {status}"));
        }
        let html = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("text/html")
            });
        let body = crate::limited(response).await.map_err(|_| "ValueError")?;
        if lb && (html || body.trim_ascii_start().starts_with(b"<")) {
            let message = if String::from_utf8_lossy(&body[..body.len().min(4096)])
                .to_ascii_lowercase()
                .contains("verifying your browser")
            {
                "Browser verification required instead of JSON"
            } else {
                "Received HTML instead of JSON"
            };
            return Err(message.into());
        }
        serde_json::from_slice(&body).map_err(|_| "JSONDecodeError".into())
    }

    async fn search(
        &mut self,
        artist: &str,
        title: &str,
        seconds: f64,
        album: &str,
        pos: usize,
    ) -> Result<Option<Value>> {
        let query: String = format!("{} {title}", primary(artist))
            .chars()
            .take(350)
            .collect();
        let request = self
            .client
            .get(format!("{}/search/", self.hifi))
            .query(&[("s", query)]);
        let answer = self.fetch(request, false).await?;
        let data = answer.get("data").unwrap_or(&answer);
        let items = if data.is_object() {
            let tracks = data.get("tracks").unwrap_or(data);
            if !tracks.is_object() {
                return Err("ValueError".into());
            }
            let Some(items) = tracks.get("items") else {
                return Ok(None);
            };
            items
        } else {
            data
        };
        let items = items.as_array().ok_or("ValueError")?;
        Ok(best_match(artist, title, seconds, album, items).map(|item| song(item, pos)))
    }

    async fn build(&mut self, kind: &str, (stamp, pid): Revision) -> Result<bool> {
        let request = self
            .client
            .get(format!("{}/playlist/{pid}", self.lb))
            .query(&[("fetch_metadata", "true")]);
        let data = self.fetch(request, true).await?;
        let originals = data["playlist"]["track"]
            .as_array()
            .filter(|a| (1..=500).contains(&a.len()))
            .ok_or("ValueError")?;
        let mut found = Vec::new();
        let mut errors = 0;
        for (index, track) in originals.iter().enumerate() {
            let pos = index + 1;
            let (artist, title, seconds) = track_info(track)?;
            if artist.is_empty() || title.is_empty() {
                continue;
            }
            match self
                .search(artist, title, seconds, text(&track["album"]), pos)
                .await
            {
                Ok(Some(entry)) => found.push(entry),
                Ok(None) => (),
                Err(e) => {
                    errors += 1;
                    eprintln!("HiFi-API search error at position {pos} ({e})");
                    if errors >= 3 || matches!(e.as_str(), "HTTP 429" | "HTTP 401" | "HTTP 403") {
                        return Err(e);
                    }
                }
            }
        }
        let key = format!("{PREFIX}{kind}");
        let mut state = self.state.write().unwrap();
        let previous = state.lists.get(&key);
        if found.is_empty() || (previous.is_some() && errors > 0) {
            eprintln!("{kind} search incomplete. Keeping any previous list.");
            return Ok(false);
        }
        let precision = if stamp.timestamp_subsec_micros() == 0 {
            SecondsFormat::Secs
        } else {
            SecondsFormat::Micros
        };
        let created = stamp.to_rfc3339_opts(precision, true);
        let count = found.len();
        let duration = found.iter().fold(0i64, |total, item| {
            total.saturating_add(integer(&item["duration"]))
        });
        let entries = Value::Array(found);
        let changed = previous
            .filter(|p| p["entry"] == entries && p["created"] == created)
            .and_then(|p| p["changed"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true));
        let mut playlist = json!({
            "id": key, "name": format!("ListenBrainz · {}", label(kind)), "public": false,
            "owner": "ListenBrainz", "created": created, "changed": changed, "entry": entries, "songCount": count,
            "duration": duration, "comment": format!("Read-only • TIDAL • {count}/{} • {}", originals.len(), stamp.date_naive())
        });
        if let Some(cover) = entries[0].get("coverArt") {
            playlist["coverArt"] = cover.clone();
        }
        state.lists.insert(key, playlist);
        Ok(errors == 0)
    }

    async fn refresh(&mut self) -> Result<()> {
        let path = format!("{}/user/{}/playlists/createdfor", self.lb, self.user);
        let mut rows = Vec::new();
        for _ in 0..10 {
            let request = self
                .client
                .get(&path)
                .query(&[("count", 100), ("offset", rows.len())]);
            let mut result = self.fetch(request, true).await?;
            let page = result
                .get_mut("playlists")
                .and_then(Value::as_array_mut)
                .ok_or("ValueError")?;
            if page.is_empty() {
                break;
            }
            rows.append(page);
            if result
                .get("playlist_count")
                .is_none_or(|n| rows.len() as i64 >= integer(n))
            {
                break;
            }
        }
        for kind in self.kinds.clone() {
            let Some(latest) = find_latest(&rows, &kind) else {
                self.last.remove(&kind);
                eprintln!("No {kind} found on ListenBrainz. Keeping any previous list.");
                continue;
            };
            if self.last.get(&kind) == Some(&latest) {
                continue;
            }
            self.last.remove(&kind);
            match self.build(&kind, latest).await {
                Ok(true) => {
                    self.last.insert(kind, latest);
                }
                Ok(false) => (),
                Err(e) => {
                    eprintln!("{kind} refresh failed ({e}). Retaining prior list.");
                    self.state.write().unwrap().error = Some(e);
                }
            }
        }
        Ok(())
    }

    async fn refresh_once(&mut self) -> bool {
        {
            let mut state = self.state.write().unwrap();
            state.status = "refreshing".into();
            state.error = None;
        }
        if let Err(e) = self.refresh().await {
            eprintln!("ListenBrainz refresh failed ({e}). Keeping prior lists.");
            let mut state = self.state.write().unwrap();
            state.status = "failed".into();
            state.error = Some(e);
            return false;
        }
        let complete = self.kinds.iter().all(|kind| self.last.contains_key(kind));
        let lists: crate::Lists = {
            let mut state = self.state.write().unwrap();
            state.status = if complete { "ok" } else { "incomplete" }.into();
            state
                .lists
                .iter()
                .filter(|(k, _)| k.starts_with(PREFIX))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };
        if !lists.is_empty() {
            let path = self.cache.clone();
            let identity = self.identity.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || crate::save(
                    &path,
                    &json!({"identity": identity, "lists": lists})
                ))
                .await,
                Ok(Ok(()))
            ) {
                eprintln!("Cannot save ListenBrainz cache");
            }
        }
        complete
    }
}

pub async fn run(
    state: crate::Shared,
    user: String,
    hifi: String,
    kinds: Vec<String>,
    token: String,
    folder: PathBuf,
) {
    let mut service = Refresh::new(state, user, hifi, kinds, token, folder);
    service.restore().await;
    loop {
        let delay = if service.refresh_once().await {
            21600
        } else {
            900
        };
        sleep(Duration::from_secs(delay)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, StatusCode, Uri},
        response::IntoResponse,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    const KIND: &str = "weekly-exploration";
    const KEY: &str = "lb-stream-weekly-exploration";
    const PID: &str = "11111111-2222-3333-4444-555555555555";

    fn sample() -> Value {
        json!({"id":134,"title":"Sea","artist":{"name":"Sun","id":7},"album":{"title":"Ocean","id":"47"},"duration":180})
    }

    #[test]
    fn song_links_and_fallbacks() {
        let entry = song(&sample(), 4);
        assert_eq!(entry["id"], "ext-tidal-song-134");
        assert_eq!(entry["artistId"], "ext-tidal-artist-7");
        for key in ["parent", "albumId", "coverArt"] {
            assert_eq!(entry[key], "ext-tidal-album-47");
        }
        assert_eq!(entry["track"], 4);
        assert_eq!(entry["discNumber"], 1);
        assert_eq!(
            song(
                &json!({"id":"23","title":"Day","artist":{"name":"Rain"},"trackNumber":"8","volumeNumber":2}),
                3
            ),
            json!({"id":"ext-tidal-song-23","title":"Day","artist":"Rain","album":"","duration":0,"track":8,"discNumber":2,"type":"music","mediaType":"song","isDir":false,"isVideo":false})
        );
    }

    #[test]
    fn strict_matching_and_ranking() {
        assert_eq!(norm("Straße"), "strasse");
        let source =
            json!({"creator":" Sún feat. Rain ","title":"Sea (ft. Rain)","duration":"180000"});
        let (artist, title, seconds) = track_info(&source).unwrap();
        assert_eq!(primary(artist), "Sún");
        assert_eq!(seconds, 180.);
        for (field, value) in [
            ("id", json!("x")),
            ("version", json!("Live")),
            ("allowStreaming", json!(false)),
            ("streamReady", json!(false)),
            ("duration", json!(187)),
            ("artist", json!({"name":"Cover"})),
            ("title", json!("Sea Remix")),
        ] {
            let mut bad = sample();
            bad[field] = value;
            assert!(
                best_match(artist, title, seconds, "Ocean", &[bad]).is_none(),
                "{field}"
            );
        }
        let mut exact = sample();
        exact["artist"]["name"] = json!(artist);
        exact["album"]["title"] = json!("Hits");
        let mut same = sample();
        same["duration"] = json!(186);
        let items = [exact, same];
        assert_eq!(
            best_match(artist, title, seconds, "Ocean", &items),
            Some(&items[1])
        );
        assert_eq!(
            best_match(artist, title, seconds, "", &items),
            Some(&items[0])
        );
        assert!(
            best_match(
                "Sun",
                "Sea (Live)",
                0.,
                "",
                &[json!({"id":"1","artist":{"name":"Sun"},"title":"Sea","version":"Live"})]
            )
            .is_some()
        );
    }

    #[test]
    fn discovery_prefers_metadata_and_newest_valid_date() {
        let mut rows = [
            json!({"playlist":{"identifier":format!("https://listenbrainz.org/playlist/{PID}/"),"extension":{(JSPF):{"last_modified_at":"2026-12-14T01:00:00+01:00","additional_metadata":{"algorithm_metadata":{"source_patch":"Weekly_Exploration"}}}}}}),
            json!({"identifier":Uuid::nil().to_string(),"title":"Weekly Exploration for user","date":"2025-01-01"}),
            json!({"identifier":PID,"title":"Daily Jams","date":"bad"}),
            json!({"identifier":"bad","title":"Daily Jams"}),
            json!({"identifier":PID,"title":"Daily Jams","extension":{(JSPF):{"additional_metadata":{"algorithm_metadata":{"source_patch":"other"}}}}}),
        ];
        for _ in 0..2 {
            let (stamp, pid) = find_latest(&rows, KIND).unwrap();
            assert_eq!(pid.to_string(), PID);
            assert_eq!(stamp.to_rfc3339(), "2026-12-14T00:00:00+00:00");
            assert!(find_latest(&rows, "daily-jams").is_none());
            rows.reverse();
        }
    }

    #[tokio::test]
    async fn partial_search_retries_without_replacing_previous_entries() {
        let app = Router::new().fallback(|uri: Uri| async move {
            if uri.path() == "/search/" {
                if uri.query() == Some("s=Sun+Sea") {
                    return Json(json!({"items": [sample()]})).into_response();
                }
                return StatusCode::BAD_GATEWAY.into_response();
            }
            if uri.path().starts_with("/playlist/") {
                return Json(json!({"playlist":{"track":[
                    {"artist":"Sun","title":"Sea"}, {"artist":"Rain","title":"Day"}
                ]}}))
                .into_response();
            }
            Json(json!({"playlists":[{"title":"Weekly Exploration","identifier":PID}]}))
                .into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let folder = tempfile::tempdir().unwrap();
        let mut service = Refresh::new(
            Default::default(),
            "user".into(),
            base.clone(),
            vec![KIND.into()],
            String::new(),
            folder.path().into(),
        );
        service.lb = base;
        assert!(!service.refresh_once().await);
        assert!(service.last.is_empty());
        let previous = {
            let mut state = service.state.write().unwrap();
            assert_eq!(state.status, "incomplete");
            let list = &mut state.lists[KEY];
            assert_eq!(list["songCount"], 1);
            list["entry"][0]["title"] = json!("Previous");
            list.clone()
        };
        assert!(!service.refresh_once().await);
        assert_eq!(service.state.read().unwrap().lists[KEY], previous);
        server.abort();
    }

    #[tokio::test]
    async fn authenticated_refresh_cache_and_outage() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                let auth = headers.get(header::AUTHORIZATION).map(|v| v.to_str().unwrap());
                if uri.path() == "/search/" {
                    assert_eq!(auth,None);
                    assert_eq!(uri.query(), Some("s=Sun+Sea"));
                    return Json(json!({"data":{"tracks":{"items":[sample()]}}})).into_response();
                }
                assert_eq!(auth,Some("Token test-token"));
                if n == 3 { return " <title>Verifying your browser</title>".into_response(); }
                if n == 4 { return (StatusCode::TOO_MANY_REQUESTS, [("X-RateLimit-Reset-In", "120")]).into_response(); }
                if uri.path() == format!("/1/playlist/{PID}") {
                    assert_eq!(uri.query(),Some("fetch_metadata=true"));
                    return Json(json!({"playlist":{"track":[{}, {"creator":"Sun & Rain","title":"Sea","duration":180000}]}})).into_response();
                }
                assert_eq!(uri.path(),"/1/user/a%2Fb/playlists/createdfor");
                assert_eq!(uri.query(),Some("count=100&offset=0"));
                Json(json!({"playlists":[{"title":"Weekly Exploration","identifier":PID}]})).into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let folder = tempfile::tempdir().unwrap();
        let make = |user: &str, kind: &str| {
            let mut service = Refresh::new(
                Default::default(),
                user.into(),
                base.clone(),
                vec![kind.into()],
                " test-token ".into(),
                folder.path().into(),
            );
            service.lb = format!("{base}/1");
            service
        };
        let mut first = make("a/b", KIND);
        first
            .state
            .write()
            .unwrap()
            .lists
            .insert("tidal-stream-owned-abc".into(), sample());
        assert!(first.refresh_once().await);
        let snapshot = tokio::fs::read_to_string(&first.cache).await.unwrap();
        assert!(!snapshot.contains("test-token") && !snapshot.contains("tidal-stream-owned"));
        let list = first.state.read().unwrap().lists[KEY].clone();
        assert_eq!(list["entry"][0], song(&sample(), 2));
        assert_eq!(list["comment"], "Read-only • TIDAL • 1/2 • 1970-01-01");
        assert_eq!(list["duration"], 180);
        for other in [make("other", KIND), make("a/b", "daily-jams")] {
            other.restore().await;
            assert!(other.state.read().unwrap().lists.is_empty());
        }
        let mut restored = make("a/b", KIND);
        restored.restore().await;
        assert!(!restored.refresh_once().await);
        {
            let state = restored.state.read().unwrap();
            assert_eq!(state.status, "failed");
            assert_eq!(
                state.error.as_deref(),
                Some("Browser verification required instead of JSON")
            );
            assert_eq!(state.lists[KEY], list);
        }
        assert_eq!(
            tokio::fs::read_to_string(&first.cache).await.unwrap(),
            snapshot
        );
        first.next_lb = Instant::now();
        assert!(!first.refresh_once().await);
        assert_eq!(
            first.state.read().unwrap().error.as_deref(),
            Some("HTTP 429")
        );
        assert!(first.next_lb > Instant::now() + Duration::from_secs(110));
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        server.abort();
    }
}
