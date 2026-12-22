#![forbid(unsafe_code)]
mod art;
mod listenbrainz;
mod proxy;
mod response;
mod tidal;

use anyhow::{Result, ensure};
use reqwest::Client;
use serde_json::Value;
use std::{env, path::Path, time::Duration};
type Lists = indexmap::IndexMap<String, Value>;
type Shared = std::sync::Arc<std::sync::RwLock<Catalog>>;
#[derive(Default)]
struct Catalog {
    lists: Lists,
    status: String,
    error: Option<String>,
    tidal: String,
}

const LIMIT: usize = 8 * 1024 * 1024;

fn http() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .expect("HTTP client")
}

async fn limited(mut r: reqwest::Response) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = r.chunk().await? {
        ensure!(
            chunk.len() <= LIMIT - data.len(),
            "Metadata response too large"
        );
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

fn save(path: &Path, data: &Value) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    serde_json::to_writer(file.as_file_mut(), data)?;
    file.persist(path)?;
    Ok(())
}

fn endpoint(raw: String) -> Result<String> {
    let msg = "Use an HTTP(S) service URL with no credentials, query or fragment";
    let url = url::Url::parse(&raw).map_err(|_| anyhow::anyhow!(msg))?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && !raw.split_once("://").is_some_and(|(_, s)| s
                .split('/')
                .next()
                .unwrap_or_default()
                .contains('@')),
        "{msg}"
    );
    Ok(raw.trim_end_matches('/').to_owned())
}

fn setting(key: &str) -> String {
    env::var(key).unwrap_or_default().trim().to_owned()
}

#[tokio::main]
async fn main() -> Result<()> {
    if env::args().nth(1).as_deref() == Some("link") {
        return tidal::link().await;
    }
    let mut kinds = Vec::new();
    for kind in env::var("MIXES")
        .unwrap_or_else(|_| "weekly-exploration".into())
        .split(',')
        .map(str::trim)
    {
        ensure!(
            matches!(kind, "weekly-exploration" | "weekly-jams" | "daily-jams"),
            "Invalid MIXES. Choose from weekly-exploration, weekly-jams, daily-jams"
        );
        if !kinds.iter().any(|k| k == kind) {
            kinds.push(kind.to_owned());
        }
    }
    let listener = setting("LISTENBRAINZ_USER");
    let account = setting("NAVIDROME_USER");
    ensure!(
        !matches!(listener.as_str(), "." | "..")
            && [&listener, &account]
                .iter()
                .all(|s| !s.is_empty() && !s.starts_with("replace-")),
        "Set LISTENBRAINZ_USER and NAVIDROME_USER in .env"
    );
    let hifi = endpoint(env::var("HIFI_URL")?)?;
    let target = endpoint(env::var("OCTO_URL")?)?;
    let client = setting("TIDAL_CLIENT_ID");
    let state = Shared::new(std::sync::RwLock::new(Catalog {
        status: "starting".into(),
        tidal: if client.is_empty() {
            "disabled"
        } else {
            "starting"
        }
        .into(),
        ..Default::default()
    }));
    let app = proxy::application(state.clone(), account, target)?;
    let socket = tokio::net::TcpListener::bind(("0.0.0.0", 5280)).await?;
    let folder = std::path::PathBuf::from("/data");
    if !client.is_empty() {
        let owner = setting("TIDAL_USER_ID");
        let sources: indexmap::IndexSet<String> = env::var("TIDAL_SOURCES")
            .unwrap_or_else(|_| "owned,daily,discovery,new-release".into())
            .split(',')
            .map(str::to_owned)
            .collect();
        ensure!(
            !owner.is_empty()
                && owner.bytes().all(|c| c.is_ascii_digit())
                && sources
                    .iter()
                    .all(|s| matches!(s.as_str(), "owned" | "daily" | "discovery" | "new-release")),
            "Check TIDAL_USER_ID and TIDAL_SOURCES"
        );
        tokio::spawn(tidal::run(
            state.clone(),
            hifi.clone(),
            client,
            owner,
            sources.into_iter().collect(),
            folder.clone(),
        ));
    }
    tokio::spawn(listenbrainz::run(
        state,
        listener,
        hifi,
        kinds,
        setting("LISTENBRAINZ_TOKEN"),
        folder,
    ));
    axum::serve(socket, app).await?;
    Ok(())
}
