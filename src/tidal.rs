use crate::{Lists, Shared, listenbrainz::song, save};
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{SecondsFormat, Utc};
use indexmap::{IndexMap, IndexSet};
use rand::{RngCore, rngs::OsRng};
use regex::Regex;
use reqwest::{Client, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::PathBuf,
    sync::LazyLock,
    time::{Duration, SystemTime},
};
use tokio::time::{Instant, sleep, sleep_until};
use url::Url;

const PREFIX: &str = "tidal-stream-";
const CDN: &str = "https://resources.tidal.com/";
const TRACKS: &str = "items.tracks:artists,items.tracks:albums";
const PORTRAITS: &str = "items.tracks:artists.profileArt,items.tracks:albums";

fn feed(source: &str) -> Option<(&'static str, &'static str)> {
    match source {
        "daily" => Some(("userDailyMixes/me", "Daily")),
        "discovery" => Some(("userDiscoveryMixes/me", "Discovery")),
        "new-release" => Some(("userNewReleaseMixes/me", "New Release")),
        _ => None,
    }
}

fn callback(input: &str, redirect: &str, state: &str) -> Result<String> {
    let url = Url::parse(input.trim()).context("Invalid callback URL")?;
    let mut states = url.query_pairs().filter(|(k, _)| k == "state");
    ensure!(
        input.trim().split(['?', '#']).next() == Some(redirect)
            && states.next().is_some_and(|(_, v)| v == state)
            && states.next().is_none(),
        "Wrong redirect or state"
    );
    let mut codes = url.query_pairs().filter(|(k, _)| k == "code");
    let (_, code) = codes.next().context("Missing authorization code")?;
    ensure!(
        !code.is_empty() && codes.next().is_none(),
        "Invalid authorization code"
    );
    Ok(code.into_owned())
}

fn nonce<const N: usize>() -> Result<String> {
    let mut bytes = [0; N];
    OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|_| anyhow!("OS randomness unavailable"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub async fn link() -> Result<()> {
    let client = env::var("TIDAL_CLIENT_ID")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let owner = env::var("TIDAL_USER_ID")
        .unwrap_or_default()
        .trim()
        .to_owned();
    ensure!(
        !client.is_empty() && !owner.is_empty() && owner.bytes().all(|b| b.is_ascii_digit()),
        "Set TIDAL_CLIENT_ID and numeric TIDAL_USER_ID first."
    );
    let redirect =
        env::var("TIDAL_REDIRECT_URI").unwrap_or_else(|_| "http://localhost:8765/callback".into());
    let verifier = nonce::<64>()?;
    let state = nonce::<32>()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let sources = env::var("TIDAL_SOURCES").unwrap_or_else(|_| "daily".into());
    let scope = if sources.split(',').any(|s| feed(s.trim()).is_some()) {
        "user.read playlists.read recommendations.read"
    } else {
        "user.read playlists.read"
    };
    let mut url = Url::parse("https://login.tidal.com/authorize")?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &client),
        ("redirect_uri", &redirect),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("scope", scope),
    ]);
    println!("Sign in with your main account in a private browser window.\n{url}");
    let input = rpassword::prompt_password(
        "Paste full redirected URL here (hidden, connection error expected): ",
    )?;
    let code = callback(&input, &redirect, &state)?;
    let mut tidal = Tidal::new(String::new(), client, owner, "/data".into());
    tidal
        .exchange(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
        ])
        .await?;
    tidal.verify().await?;
    save(&tidal.file, &tidal.auth)?;
    println!("Main TIDAL account verified and linked.");
    Ok(())
}

struct Tidal {
    http: Client,
    api: String,
    token: String,
    hifi: String,
    file: PathBuf,
    cache: PathBuf,
    identity: Value,
    auth: Value,
    verified: bool,
    info: HashMap<String, Value>,
    next_request: Instant,
    next_info: Instant,
}

fn retry_delay(value: &str, retries: u32) -> Duration {
    value
        .parse::<u64>()
        .map(Duration::from_secs)
        .ok()
        .or_else(|| {
            httpdate::parse_http_date(value)
                .ok()
                .map(|date| date.duration_since(SystemTime::now()).unwrap_or_default())
        })
        .unwrap_or(Duration::from_secs(15 << retries))
        .max(Duration::from_secs(1))
}

fn status(err: &anyhow::Error) -> Option<StatusCode> {
    err.downcast_ref::<StatusCode>().copied()
}

async fn decode(response: reqwest::Response, service: &str) -> Result<Value> {
    if response.status() != StatusCode::OK {
        return Err(anyhow!(response.status())
            .context(format!("{service} HTTP {}", response.status().as_u16())));
    }
    let body = crate::limited(response)
        .await
        .map_err(|_| anyhow!("Failed to read {service} response"))?;
    serde_json::from_slice(&body).map_err(|_| anyhow!("Invalid {service} JSON"))
}

impl Tidal {
    fn new(hifi: String, client: String, owner: String, folder: PathBuf) -> Self {
        Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(30))
                .build()
                .expect("TIDAL HTTP client"),
            api: "https://openapi.tidal.com/v2".into(),
            token: "https://auth.tidal.com/v1/oauth2/token".into(),
            hifi: hifi.trim_end_matches('/').to_owned(),
            file: folder.join("oauth.json"),
            cache: folder.join("playlists.json"),
            identity: json!([client, owner, env::var("NAVIDROME_USER").ok()]),
            auth: Value::Null,
            verified: false,
            info: HashMap::new(),
            next_request: Instant::now(),
            next_info: Instant::now(),
        }
    }

    async fn exchange(&mut self, fields: &[(&str, &str)]) -> Result<()> {
        let mut form = fields.to_vec();
        form.push(("client_id", self.identity[0].as_str().unwrap()));
        let response = self
            .http
            .post(&self.token)
            .form(&form)
            .send()
            .await
            .map_err(|_| anyhow!("OAuth request failed"))?;
        let data = decode(response, "OAuth")
            .await
            .map_err(|e| anyhow!(e.to_string()))?;
        let access = text(&data["access_token"]).context("Missing access token")?;
        let refresh = text(&data["refresh_token"])
            .or_else(|| text(&self.auth["refresh"]))
            .context("Missing refresh token")?;
        let lifetime = data["expires_in"]
            .as_i64()
            .or_else(|| data["expires_in"].as_str()?.parse().ok())
            .context("Missing token lifetime")?;
        let expires = Utc::now()
            .timestamp()
            .checked_add(lifetime)
            .context("Invalid token lifetime")?;
        self.auth =
            json!({"access":access,"refresh":refresh,"expires":expires,"identity":self.identity});
        // During interactive linking even a forced refresh must not replace a verified account.
        if self.verified {
            save(&self.file, &self.auth)?;
        }
        Ok(())
    }

    async fn get(&mut self, path: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut refreshed = false;
        let mut retries = 0;
        loop {
            sleep_until(self.next_request).await;
            if self.auth["expires"].as_f64().unwrap_or_default()
                < (Utc::now().timestamp() + 90) as f64
            {
                let refresh = text(&self.auth["refresh"])
                    .context("Missing refresh token")?
                    .to_owned();
                self.exchange(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)])
                    .await?;
                refreshed = true;
            }
            self.next_request = Instant::now() + Duration::from_millis(1100);
            let response = self
                .http
                .get(format!("{}/{path}", self.api))
                .query(params)
                .bearer_auth(text(&self.auth["access"]).context("Missing access token")?)
                .header(header::ACCEPT, "application/vnd.api+json")
                .send()
                .await
                .map_err(|_| anyhow!("TIDAL request failed"))?;
            match response.status() {
                StatusCode::UNAUTHORIZED if !refreshed => self.auth["expires"] = json!(0),
                StatusCode::TOO_MANY_REQUESTS => {
                    let retry = response
                        .headers()
                        .get(header::RETRY_AFTER)
                        .and_then(|h| h.to_str().ok())
                        .unwrap_or_default();
                    let delay = retry_delay(retry, retries);
                    self.next_request = Instant::now()
                        .checked_add(delay)
                        .unwrap_or_else(|| Instant::now() + Duration::from_secs(1800));
                    if retries >= 2 {
                        return decode(response, "TIDAL").await;
                    }
                    retries += 1;
                    eprintln!(
                        "TIDAL rate limited. Retrying in {:.1} seconds.",
                        delay.as_secs_f64()
                    );
                }
                _ => return decode(response, "TIDAL").await,
            }
        }
    }

    async fn verify(&mut self) -> Result<()> {
        let doc = self.get("users/me", &[]).await?;
        ensure!(
            self.identity[1] == identifier(&doc["data"])?,
            "Wrong TIDAL account. Check TIDAL_USER_ID and sign in again."
        );
        self.verified = true;
        Ok(())
    }
}

struct Pages {
    path: String,
    include: Option<&'static str>,
    cursor: Option<String>,
    seen: HashSet<String>,
    done: bool,
}

impl Pages {
    fn new(path: String, include: &'static str) -> Self {
        Self {
            path,
            include: Some(include),
            cursor: None,
            seen: HashSet::new(),
            done: false,
        }
    }

    async fn next(&mut self, tidal: &mut Tidal) -> Result<Option<Value>> {
        if self.done {
            return Ok(None);
        }
        loop {
            let mut params = Vec::new();
            if self.path == "playlists" {
                params.push(("filter[owners.id]", "me"));
            }
            if let Some(include) = self.include {
                params.push(("include", include));
            }
            if let Some(cursor) = &self.cursor {
                params.push(("page[cursor]", cursor));
            }
            let doc = match tidal.get(&self.path, &params).await {
                Err(e) if self.include.is_some() && status(&e) == Some(StatusCode::BAD_REQUEST) => {
                    self.include = match self.include {
                        Some("items.coverArt") => Some("items"),
                        Some(PORTRAITS) => Some(TRACKS),
                        _ => None,
                    };
                    continue;
                }
                result => result?,
            };
            ensure!(doc["data"].is_array(), "Invalid TIDAL page");
            let next = &doc["links"]["next"];
            if next.is_null() || next == "" {
                self.done = true;
            } else {
                // Only copy the cursor. Never send bearer credentials to a supplied link.
                let href = next
                    .as_str()
                    .or_else(|| next["href"].as_str())
                    .context("Invalid next link")?;
                let url = Url::parse(&tidal.api)?.join(href)?;
                let (_, cursor) = url
                    .query_pairs()
                    .find(|(k, v)| k == "page[cursor]" && !v.is_empty())
                    .context("Missing cursor")?;
                ensure!(self.seen.insert(cursor.to_string()), "Repeated cursor");
                self.cursor = Some(cursor.into_owned());
            }
            return Ok(Some(doc));
        }
    }
}

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn identifier(row: &Value) -> Result<String> {
    let id = match &row["id"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => bail!("Missing TIDAL ID"),
    };
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "Unexpected TIDAL ID"
    );
    Ok(id)
}

#[derive(Default)]
struct Included<'a>(HashMap<&'a str, HashMap<String, &'a Value>>);

impl<'a> Included<'a> {
    fn new(doc: &'a Value) -> Self {
        let mut index = Self::default();
        if let Some(rows) = doc["included"].as_array() {
            for row in rows {
                if let (Some(kind), Ok(id)) = (text(&row["type"]), identifier(row)) {
                    index.0.entry(kind).or_default().insert(id, row);
                }
            }
        }
        index
    }

    fn get(&self, kind: &str, id: &str) -> Option<&'a Value> {
        self.0.get(kind)?.get(id).copied()
    }

    fn artwork(&self, row: &Value, relation: &str) -> Option<String> {
        let refs = &row["relationships"][relation]["data"];
        for r in refs
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(refs))
        {
            let Some(art) = identifier(r).ok().and_then(|id| self.get("artworks", &id)) else {
                continue;
            };
            let attrs = &art["attributes"];
            if attrs.get("mediaType").is_some_and(|t| t != "IMAGE") {
                continue;
            }
            let Some(files) = attrs["files"].as_array() else {
                continue;
            };
            if let Some(best) = files
                .iter()
                .filter(|f| text(&f["href"]).is_some_and(|url| url.starts_with(CDN)))
                .min_by_key(|f| {
                    f["meta"]["width"]
                        .as_u64()
                        .unwrap_or_default()
                        .abs_diff(640)
                })
            {
                return text(&best["href"]).map(str::to_owned);
            }
        }
        None
    }

    fn metadata(&self, id: &str) -> Option<Value> {
        let row = self.get("tracks", id)?;
        let related = |name: &str| {
            let refs = &row["relationships"][name]["data"];
            if refs.is_null() || refs.as_array().is_some_and(Vec::is_empty) {
                return Some(json!({}));
            }
            let r = refs.get(0).unwrap_or(refs);
            let id = identifier(r).ok()?;
            let mut attrs = self.get(text(&r["type"])?, &id)?["attributes"]
                .as_object()?
                .clone();
            attrs.insert("id".into(), json!(id));
            Some(Value::Object(attrs))
        };
        let artist = related("artists")?;
        text(&artist["name"])?;
        let attrs = &row["attributes"];
        let duration = &attrs["duration"];
        let seconds = if let Some(s) = duration.as_str().filter(|s| s.starts_with("PT")) {
            static UNITS: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"([0-9.]+)([HMS])").unwrap());
            UNITS
                .captures_iter(s)
                .map(|c| {
                    c[1].parse::<f64>().unwrap_or_default()
                        * match &c[2] {
                            "H" => 3600.,
                            "M" => 60.,
                            _ => 1.,
                        }
                })
                .sum()
        } else {
            duration
                .as_f64()
                .or_else(|| duration.as_str()?.parse().ok())
                .unwrap_or_default()
        };
        Some(
            json!({"id":id,"title":attrs["title"].as_str()?,"artist":artist,"album":related("albums")?,"duration":seconds as i64}),
        )
    }

    fn portrait(&self, item: &Value) -> Option<String> {
        let artist = &item["artist"];
        identifier(artist)
            .ok()
            .and_then(|id| self.get("artists", &id))
            .and_then(|row| self.artwork(row, "profileArt"))
            .or_else(|| {
                let pic = text(&artist["picture"])?;
                (pic.len() == 36 && pic.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
                    .then(|| format!("{CDN}images/{}/750x750.jpg", pic.replace('-', "/")))
            })
    }
}

struct Mix {
    attrs: Value,
    range: std::ops::Range<usize>,
    missing: bool,
    cover: Option<String>,
}

#[derive(Default)]
struct Collection {
    tracks: Vec<Value>,
    mixes: IndexMap<String, Mix>,
    missing: usize,
}

impl Tidal {
    async fn lookup(&mut self, id: &str) -> Result<Option<Value>> {
        if let Some(item) = self.info.get(id) {
            return Ok(Some(item.clone()));
        }
        sleep_until(self.next_info).await;
        self.next_info = Instant::now() + Duration::from_millis(500);
        let response = self
            .http
            .get(format!("{}/info/", self.hifi))
            .query(&[("id", id)])
            .send()
            .await
            .map_err(|_| anyhow!("HiFi request failed"))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let doc = decode(response, "HiFi").await?;
        let item = &doc["data"];
        ensure!(identifier(item)? == id, "Track mismatch");
        ensure!(
            item["title"].is_string() && item["artist"]["name"].is_string(),
            "Incomplete HiFi metadata"
        );
        self.info.insert(id.to_owned(), item.clone());
        Ok(Some(item.clone()))
    }

    async fn tracks(
        &mut self,
        resource: &str,
        depth: usize,
        portraits: bool,
        out: &mut Collection,
    ) -> Result<()> {
        ensure!(depth <= 2, "Nested collection");
        let include = if resource.starts_with("playlists/") {
            if portraits { PORTRAITS } else { TRACKS }
        } else {
            "items.coverArt"
        };
        let mut pages = Pages::new(format!("{resource}/relationships/items"), include);
        while let Some(doc) = pages.next(self).await? {
            let index = Included::new(&doc);
            for row in doc["data"].as_array().unwrap() {
                let id = identifier(row)?;
                match text(&row["type"]) {
                    Some("videos") => continue,
                    Some(kind @ ("playlists" | "mixes")) => {
                        let mix = index.get(kind, &id).unwrap_or(row);
                        let cover = index.artwork(mix, "coverArt");
                        let photos = cover.is_none() && resource == "userDailyMixes/me";
                        let start = out.tracks.len();
                        let before = out.missing;
                        Box::pin(self.tracks(&format!("{kind}/{id}"), depth + 1, photos, out))
                            .await?;
                        if depth == 0 {
                            out.mixes.insert(
                                id,
                                Mix {
                                    attrs: mix["attributes"].clone(),
                                    range: start..out.tracks.len(),
                                    missing: out.missing > before,
                                    cover,
                                },
                            );
                        }
                    }
                    Some("tracks") if id.bytes().all(|b| b.is_ascii_digit()) => {
                        let mut item = if let Some(item) = index.metadata(&id) {
                            item
                        } else if let Some(item) = self.lookup(&id).await? {
                            item
                        } else {
                            out.missing += 1;
                            continue;
                        };
                        if portraits && let Some(pic) = index.portrait(&item) {
                            item["portrait"] = json!(pic);
                        }
                        out.tracks.push(item);
                    }
                    _ => bail!("Unsupported mix item"),
                }
            }
        }
        if depth == 0 && out.missing > 0 {
            eprintln!(
                "Skipping {} unavailable tracks (HiFi HTTP 404).",
                out.missing
            );
        }
        Ok(())
    }
}

fn mix_art(name: &str, position: usize, tracks: &[Value]) -> Value {
    static NUMBER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\bMix\s*([0-9]{1,2})\b").unwrap());
    let number = NUMBER
        .captures(name)
        .and_then(|c| c[1].parse().ok())
        .unwrap_or(position);
    let mut photos = IndexSet::new();
    for url in tracks.iter().filter_map(|t| text(&t["portrait"])) {
        photos.insert(url);
        if photos.len() == 4 {
            break;
        }
    }
    json!({"kind":"mix","number":number,"photos":photos})
}

fn art_id(art: &Value) -> String {
    // Match Python's json.dumps([mix_art.SIZE, art], sort_keys=True), including spaces.
    let size = crate::art::SIZE;
    let key = if let Some(url) = art.as_str() {
        url.to_owned()
    } else if let Some(photos) = art["photos"].as_array() {
        let photos = photos
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            r#"[{size}, {{"kind": "mix", "number": {}, "photos": [{photos}]}}]"#,
            art["number"]
        )
    } else {
        format!(r#"[{size}, {{"kind": {}}}]"#, art["kind"])
    };
    format!(
        "{PREFIX}art-{}",
        &format!("{:x}", Sha256::digest(key.as_bytes()))[..24]
    )
}

fn details(mut pl: Value, art: Value, description: &Value) -> Value {
    let description = description.as_str().unwrap_or_default().trim();
    let comment = if !description.is_empty() {
        description.to_owned()
    } else if pl["id"] == "tidal-stream-discovery-me" {
        "Songs by new and familiar artists inspired by your listening history.".into()
    } else {
        let mut artists = IndexSet::new();
        for entry in pl["entry"].as_array().into_iter().flatten() {
            if let Some(artist) = text(&entry["artist"]) {
                artists.insert(artist);
            }
            if artists.len() > 3 {
                break;
            }
        }
        let suffix = if artists.len() > 3 { " and more" } else { "" };
        artists.into_iter().take(3).collect::<Vec<_>>().join(", ") + suffix
    };
    pl["comment"] = json!(comment);
    if !art.is_null() {
        pl["coverArt"] = json!(art_id(&art));
        pl["_art"] = art;
    } else {
        let fallback = pl["entry"][0].get("coverArt").cloned();
        let obj = pl.as_object_mut().unwrap();
        obj.remove("_art");
        obj.remove("coverArt");
        if let Some(cover) = fallback {
            obj.insert("coverArt".into(), cover);
        }
    }
    pl
}

fn playlist(old: &Value, key: &str, name: &str, tracks: &[Value], revision: Option<&str>) -> Value {
    let entries: Vec<_> = tracks
        .iter()
        .enumerate()
        .map(|(i, t)| song(t, i + 1))
        .collect();
    let duration = entries
        .iter()
        .filter_map(|s| s["duration"].as_i64())
        .fold(0i64, i64::saturating_add);
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let changed = revision
        .or_else(|| {
            if old["entry"].as_array() == Some(&entries) {
                text(&old["changed"])
            } else {
                None
            }
        })
        .unwrap_or(&now);
    let pl = json!({"id":key,"name":format!("TIDAL \u{b7} {name}"),"public":false,"owner":"TIDAL",
        "created":text(&old["created"]).unwrap_or(&now),"changed":changed,"entry":entries,"songCount":entries.len(),"duration":duration});
    pl
}

fn previous(state: &Shared, key: &str) -> Value {
    state
        .read()
        .unwrap()
        .lists
        .get(key)
        .cloned()
        .unwrap_or_default()
}

impl Tidal {
    async fn owned_playlist(
        &mut self,
        old: Value,
        key: &str,
        id: &str,
        attrs: &Value,
    ) -> Result<Value> {
        let name = attrs["name"].as_str().context("Missing playlist name")?;
        let revision = text(&attrs["lastModifiedAt"]);
        if revision.is_some()
            && revision == text(&old["changed"])
            && old["name"] == format!("TIDAL \u{b7} {name}")
        {
            return Ok(old);
        }
        let mut out = Collection::default();
        self.tracks(&format!("playlists/{id}"), 0, false, &mut out)
            .await?;
        if out.missing > 0 && out.tracks.is_empty() && old.is_object() {
            return Ok(old);
        }
        let mut pl = playlist(
            &old,
            key,
            name,
            &out.tracks,
            revision.filter(|_| out.missing == 0),
        );
        if out.missing > 0 && text(&pl["changed"]) == revision {
            pl["changed"] = json!(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
        }
        Ok(pl)
    }

    async fn owned(&mut self, state: &Shared, prefix: &str) -> Result<bool> {
        let mut pages = Pages::new("playlists".into(), "coverArt");
        let mut seen = HashSet::new();
        let mut complete = true;
        while let Some(doc) = pages.next(self).await? {
            let index = Included::new(&doc);
            for row in doc["data"].as_array().unwrap() {
                let id = identifier(row)?;
                let key = format!("{prefix}{id}");
                seen.insert(key.clone());
                let attrs = &row["attributes"];
                match self
                    .owned_playlist(previous(state, &key), &key, &id, attrs)
                    .await
                {
                    Ok(pl) => {
                        let pl = details(
                            pl,
                            json!(index.artwork(row, "coverArt")),
                            &attrs["description"],
                        );
                        // Publish as we go, but only prune after the final page succeeds.
                        state.write().unwrap().lists.insert(key, pl);
                    }
                    Err(e) if status(&e) == Some(StatusCode::TOO_MANY_REQUESTS) => return Err(e),
                    Err(e) => {
                        complete = false;
                        eprintln!("TIDAL owned playlist failed ({e}). Keeping prior copy.");
                    }
                }
            }
        }
        state
            .write()
            .unwrap()
            .lists
            .retain(|k, _| !k.starts_with(prefix) || seen.contains(k));
        Ok(complete)
    }

    async fn sync(&mut self, state: &Shared, source: &str) -> Result<bool> {
        let prefix = format!("{PREFIX}{source}-");
        if source == "owned" {
            return self.owned(state, &prefix).await;
        }
        let (resource, label) = feed(source).context("Unknown TIDAL source")?;
        let mut out = Collection::default();
        self.tracks(resource, 0, false, &mut out).await?;
        let mut new = Lists::new();
        let key = format!("{prefix}me");
        if !out.tracks.is_empty() || out.missing > 0 {
            let old = previous(state, &key);
            if !out.tracks.is_empty() || old["entry"].as_array().is_some_and(|e| !e.is_empty()) {
                let pl = if out.tracks.is_empty() {
                    old
                } else {
                    playlist(&old, &key, label, &out.tracks, None)
                };
                let cover = out
                    .mixes
                    .values()
                    .find_map(|m| m.cover.as_ref())
                    .map_or_else(|| json!({"kind":source}), |url| json!(url));
                let description = if out.mixes.len() == 1 {
                    &out.mixes[0].attrs["description"]
                } else {
                    &Value::Null
                };
                new.insert(key, details(pl, cover, description));
            }
        }
        if source == "daily" {
            for (i, (id, mix)) in out.mixes.into_iter().enumerate() {
                let key = format!("{prefix}mix-{id}");
                let old = previous(state, &key);
                let tracks = &out.tracks[mix.range];
                if tracks.is_empty() {
                    if mix.missing && old.is_object() {
                        new.insert(key, old);
                    }
                    continue;
                }
                let fallback = format!("My Mix {}", i + 1);
                let name = text(&mix.attrs["name"]).unwrap_or(&fallback);
                let cover = mix
                    .cover
                    .map_or_else(|| mix_art(name, i + 1, tracks), Value::String);
                let pl = playlist(&old, &key, name, tracks, None);
                new.insert(key, details(pl, cover, &mix.attrs["description"]));
            }
        }
        let mut catalog = state.write().unwrap();
        catalog
            .lists
            .retain(|k, _| !k.starts_with(&prefix) || new.contains_key(k));
        catalog.lists.extend(new);
        Ok(true)
    }

    fn restore(&mut self, state: &Shared, sources: &[String]) -> Result<()> {
        let auth: Value = serde_json::from_slice(&fs::read(&self.file)?)
            .map_err(|_| anyhow!("Invalid OAuth file"))?;
        ensure!(
            auth["identity"] == self.identity,
            "Account configuration changed. Link TIDAL again."
        );
        self.auth = auth;
        self.verified = true;
        if self.cache.try_exists()? {
            let data: Value = serde_json::from_slice(&fs::read(&self.cache)?)?;
            if data["identity"] == self.identity {
                let lists = data["lists"].as_object().context("Invalid TIDAL cache")?;
                let prefixes: Vec<_> = sources.iter().map(|s| format!("{PREFIX}{s}-")).collect();
                let mut catalog = state.write().unwrap();
                for (key, pl) in lists {
                    if pl.is_object() && prefixes.iter().any(|p| key.starts_with(p)) {
                        catalog.lists.insert(key.clone(), pl.clone());
                    }
                }
            }
        }
        Ok(())
    }

    async fn refresh(&mut self, state: &Shared, sources: &[String]) -> Result<bool> {
        if self.auth.is_null() {
            self.restore(state, sources)?;
        }
        self.verify().await?;
        self.info.clear();
        let mut complete = true;
        for source in sources {
            match self.sync(state, source).await {
                Ok(ok) => complete &= ok,
                Err(e) => {
                    complete = false;
                    eprintln!("TIDAL {source} failed ({e}). Keeping prior lists.");
                    if status(&e) == Some(StatusCode::TOO_MANY_REQUESTS) {
                        break;
                    }
                }
            }
        }
        let mut cache = json!({"identity":self.identity,"lists":{}});
        for (key, pl) in &state.read().unwrap().lists {
            if key.starts_with(PREFIX) {
                cache["lists"][key] = pl.clone();
            }
        }
        save(&self.cache, &cache)?;
        Ok(complete)
    }
}

pub async fn run(
    state: Shared,
    hifi: String,
    client: String,
    owner: String,
    sources: Vec<String>,
    folder: PathBuf,
) {
    let mut tidal = Tidal::new(hifi, client, owner, folder);
    loop {
        state.write().unwrap().tidal = "refreshing".into();
        let status = match tidal.refresh(&state, &sources).await {
            Ok(true) => "ok",
            Ok(false) => "incomplete",
            Err(e) => {
                eprintln!("TIDAL unavailable ({e}). Check account linking.");
                "failed"
            }
        };
        state.write().unwrap().tidal = status.into();
        sleep(Duration::from_secs(1800)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        Json, Router,
        http::{HeaderMap, Uri},
    };
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tempfile::TempDir;

    struct Request {
        uri: Uri,
        headers: HeaderMap,
        body: String,
    }

    struct Mock {
        tidal: Tidal,
        state: Shared,
        requests: Arc<Mutex<Vec<Request>>>,
        _dir: TempDir,
    }

    async fn mock(responses: Vec<(u16, Value)>) -> Mock {
        let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        let app = Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: String| {
            log.lock().unwrap().push(Request { uri, headers, body });
            let (status, data) = responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or((500, Value::Null));
            async move {
                (
                    StatusCode::from_u16(status).unwrap(),
                    [("retry-after", "1")],
                    Json(data),
                )
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let mut tidal = Tidal::new(
            url.clone(),
            "client".into(),
            "123".into(),
            dir.path().into(),
        );
        tidal.api = url.clone();
        tidal.token = format!("{url}/token");
        tidal.auth = json!({"access":"test","refresh":"old","expires":Utc::now().timestamp()+3600,"identity":tidal.identity});
        Mock {
            tidal,
            state: Shared::default(),
            requests,
            _dir: dir,
        }
    }

    fn owned() -> Value {
        json!({"type":"playlists","id":"abc","attributes":{"name":"Home","lastModifiedAt":"2026-01-01T00:00:00Z"}})
    }

    fn track() -> Value {
        json!({"type":"tracks","id":"134"})
    }

    fn info(id: u64) -> Value {
        json!({"data":{"id":id,"title":"Sea","artist":{"name":"Sun"},"album":{"id":47},"duration":185}})
    }

    #[test]
    fn validates_callback_and_ids() {
        let redirect = "http://localhost:8765/callback";
        assert_eq!(
            callback(
                &format!("{redirect}?code=a%2Bb&state=test"),
                redirect,
                "test"
            )
            .unwrap(),
            "a+b"
        );
        for suffix in [
            "?code=a&state=wrong",
            "?code=a&state=test&state=test",
            "?state=test",
            "?code=&state=test",
            "/more?state=test&code=a",
        ] {
            assert!(callback(&format!("{redirect}{suffix}"), redirect, "test").is_err());
        }
        assert_eq!(nonce::<64>().unwrap().len(), 86);
        for id in ["", "../tracks", "7?x", "x%2F", "a\nb"] {
            assert!(identifier(&json!({"id":id})).is_err());
        }
    }

    #[test]
    fn retry_headers() {
        assert_eq!(retry_delay("12", 0), Duration::from_secs(12));
        assert_eq!(retry_delay("0", 1), Duration::from_secs(1));
        assert_eq!(retry_delay("bad", 2), Duration::from_secs(60));
        assert_eq!(
            retry_delay("Sun, 06 Nov 1994 08:49:37 GMT", 1),
            Duration::from_secs(1)
        );
    }

    #[tokio::test]
    async fn refresh_rotation_and_identity_bound_cache() {
        let Mock {
            mut tidal,
            state,
            requests,
            _dir,
        } = mock(vec![
            (401, json!({})),
            (
                200,
                json!({"access_token":"new","refresh_token":"rotated","expires_in":3600}),
            ),
            (200, json!({"data":{"id":123}})),
            (200, json!({"data":[]})),
        ])
        .await;
        save(&tidal.file, &tidal.auth).unwrap();
        tidal.auth = Value::Null;
        let sources = ["daily".to_owned()];
        save(&tidal.cache,&json!({"identity":tidal.identity,"lists":{"tidal-stream-daily-me":{},"tidal-stream-owned-abc":{}}})).unwrap();
        tidal.restore(&state, &sources).unwrap();
        assert_eq!(state.read().unwrap().lists.len(), 1);
        state
            .write()
            .unwrap()
            .lists
            .insert("local".into(), json!({}));
        assert!(tidal.refresh(&state, &sources).await.unwrap());
        let req = requests.lock().unwrap();
        assert_eq!(req[1].uri.path(), "/token");
        assert!(req[1].body.contains("refresh_token=old"));
        assert_eq!(req[2].headers[header::AUTHORIZATION], "Bearer new");
        tidal.restore(&state, &sources).unwrap();
        assert_eq!(tidal.auth["refresh"], "rotated");
        let cache: Value = serde_json::from_slice(&fs::read(&tidal.cache).unwrap()).unwrap();
        assert_eq!(cache["lists"], json!({}));
        assert!(state.read().unwrap().lists.contains_key("local"));
        tidal.identity[1] = json!("456");
        assert!(tidal.restore(&state, &sources).is_err());
    }

    #[tokio::test]
    async fn wrong_account_cannot_replace_link() {
        let Mock {
            mut tidal, _dir, ..
        } = mock(vec![
            (
                200,
                json!({"access_token":"new","refresh_token":"new-refresh","expires_in":3600}),
            ),
            (200, json!({"data":{"id":"456"}})),
        ])
        .await;
        tidal.auth = Value::Null;
        tidal
            .exchange(&[("grant_type", "authorization_code"), ("code", "abc")])
            .await
            .unwrap();
        assert!(
            tidal
                .verify()
                .await
                .unwrap_err()
                .to_string()
                .contains("Wrong TIDAL")
        );
        assert!(!tidal.file.exists());
    }

    #[tokio::test]
    async fn rate_limits_do_not_refresh_oauth() {
        let Mock {
            mut tidal,
            requests,
            ..
        } = mock(vec![(429, Value::Null), (200, json!({"data":[]}))]).await;
        let start = Instant::now();
        tidal.get("playlists", &[]).await.unwrap();
        assert!(start.elapsed() >= Duration::from_secs(1));
        let req = requests.lock().unwrap();
        assert_eq!(req.len(), 2);
        assert!(req.iter().all(|r| r.uri.path() == "/playlists"));
    }

    #[tokio::test]
    async fn owned_paging_repeats_and_art_refresh() {
        let mut updated = owned();
        updated["attributes"]["description"] = json!(" Sunday mornings ");
        updated["relationships"] = json!({"coverArt":{"data":[{"id":"cover"}]}});
        let Mock {mut tidal,state,requests,..} = mock(vec![
            (200,json!({"data":[owned()]})),
            (200,json!({"data":[track(),{"type":"videos","id":9}],"links":{"next":{"href":"https://example.org/?page%5Bcursor%5D=n%2B1"}}})),
            (200,info(134)),(200,json!({"data":[track()]})),
            (200,json!({"data":[updated],"included":[artwork()]})),
            (200,json!({"data":[owned()]})),(200,json!({"data":[]})),
        ]).await;
        let key = "tidal-stream-owned-abc";
        assert!(tidal.sync(&state, "owned").await.unwrap());
        let pl = previous(&state, key);
        assert_eq!(pl["songCount"], 2);
        assert_eq!(pl["entry"][1]["id"], "ext-tidal-song-134");
        assert_eq!(pl["entry"][1]["track"], 2);
        assert_eq!(pl["coverArt"], "ext-tidal-album-47");
        assert!(tidal.sync(&state, "owned").await.unwrap());
        assert_eq!(previous(&state, key)["comment"], "Sunday mornings");
        assert_eq!(previous(&state, key)["_art"], format!("{CDN}large.jpg"));
        tidal.sync(&state, "owned").await.unwrap();
        assert_eq!(previous(&state, key), pl);
        tidal.sync(&state, "owned").await.unwrap();
        assert!(state.read().unwrap().lists.is_empty());
        let req = requests.lock().unwrap();
        assert!(
            req[0]
                .uri
                .query()
                .unwrap()
                .contains("filter%5Bowners.id%5D=me")
        );
        assert_eq!(req[2].uri, "/info/?id=134");
        assert!(!req[2].headers.contains_key(header::AUTHORIZATION));
        assert!(
            req[3]
                .uri
                .query()
                .unwrap()
                .contains("page%5Bcursor%5D=n%2B1")
        );
        assert_eq!(req.len(), 7);
    }

    fn artwork() -> Value {
        json!({"type":"artworks","id":"cover","attributes":{"files":[
            {"href":"https://other.example/","meta":{"width":640}},
            {"href":format!("{CDN}small.jpg"),"meta":{"width":80}},
            {"href":format!("{CDN}large.jpg"),"meta":{"width":650}}]}})
    }

    #[tokio::test]
    async fn daily_portraits_include_fallback_and_atomic_failure() {
        let mix = json!({"type":"playlists","id":"abc","attributes":{"name":"My Mix 5 - Rock","description":"Rock favorites"}});
        let artist = json!({"type":"artists","id":"7","attributes":{"name":"Sun"},"relationships":{"profileArt":{"data":[{"id":"cover"}]}}});
        let row = json!({"type":"tracks","id":"134","attributes":{"title":"Sea","duration":"PT3M5.5S"},"relationships":{"artists":{"data":[artist]}}});
        let Mock {
            mut tidal,
            state,
            requests,
            ..
        } = mock(vec![
            (400, Value::Null),
            (200, json!({"data":[mix]})),
            (
                200,
                json!({"data":[track(),track()],"included":[row,artist,artwork()]}),
            ),
            (200, json!({"data":[mix]})),
            (503, Value::Null),
        ])
        .await;
        tidal.sync(&state, "daily").await.unwrap();
        let before = state.read().unwrap().lists.clone();
        assert_eq!(before.len(), 2);
        assert_eq!(before["tidal-stream-daily-me"]["duration"], 370);
        let pl = &before["tidal-stream-daily-mix-abc"];
        assert_eq!(pl["comment"], "Rock favorites");
        assert_eq!(
            pl["_art"],
            json!({"kind":"mix","number":5,"photos":[format!("{CDN}large.jpg")]})
        );
        assert_eq!(pl["coverArt"], "tidal-stream-art-923b9f3bb1f8d318d7fe4f7a");
        assert!(tidal.sync(&state, "daily").await.is_err());
        assert_eq!(state.read().unwrap().lists, before);
        let req = requests.lock().unwrap();
        assert_eq!(req[1].uri.query(), Some("include=items"));
        assert!(req[2].uri.query().unwrap().contains("profileArt"));
    }

    #[tokio::test]
    async fn missing_tracks_retry_and_owned_failures_are_isolated() {
        let rows = json!({"data":[owned()]});
        let items = json!({"data":[track(),{"type":"tracks","id":999}]});
        let Mock {
            mut tidal, state, ..
        } = mock(vec![
            (200, rows.clone()),
            (200, items.clone()),
            (200, info(134)),
            (404, Value::Null),
            (200, rows),
            (200, items),
            (200, info(999)),
            (
                200,
                json!({"data":[{"id":"b","attributes":{"name":"Other"}},owned()]}),
            ),
            (503, Value::Null),
        ])
        .await;
        let key = "tidal-stream-owned-abc";
        tidal.sync(&state, "owned").await.unwrap();
        assert_eq!(previous(&state, key)["songCount"], 1);
        tidal.sync(&state, "owned").await.unwrap();
        assert_eq!(previous(&state, key)["songCount"], 2);
        state
            .write()
            .unwrap()
            .lists
            .insert("tidal-stream-owned-b".into(), json!({"name":"old"}));
        assert!(!tidal.sync(&state, "owned").await.unwrap());
        assert_eq!(previous(&state, "tidal-stream-owned-b")["name"], "old");
        assert_eq!(previous(&state, key)["songCount"], 2);
    }

    #[test]
    fn feed_comments_and_timestamp_reuse() {
        let items: Vec<_> = ["A", "A", "B", "C", "D"]
            .iter()
            .map(|name| json!({"id":1,"artist":{"name":name},"title":"Track"}))
            .collect();
        let mut old = playlist(
            &Value::Null,
            "tidal-stream-new-release-me",
            "New Release",
            &items,
            Some("prior"),
        );
        old["created"] = json!("created");
        let pl = playlist(
            &old,
            "tidal-stream-new-release-me",
            "New Release",
            &items,
            None,
        );
        assert_eq!(pl, old);
        assert_eq!(
            details(pl, Value::Null, &Value::Null)["comment"],
            "A, B, C and more"
        );
        old["id"] = json!("tidal-stream-discovery-me");
        assert!(
            details(old, Value::Null, &Value::Null)["comment"]
                .as_str()
                .unwrap()
                .contains("new and familiar artists")
        );
    }
}
