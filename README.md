# NaviBeat Playlist Proxy

This single-user Docker proxy displays read-only playlists alongside your ordinary Navidrome playlists. It sends audio requests to your existing Octo-Fiesta server. It never writes a TIDAL playlist, creates a Navidrome playlist during sync, or requests audio in the background.

| Source | What appears | Refresh |
|---|---|---|
| Main TIDAL account | Playlists you own, including private ones. Followed playlists are excluded. | Every 30 minutes |
| Main TIDAL account | Individual My Mix playlists, combined Daily, Discovery and New Release | Every 30 minutes |
| ListenBrainz | Weekly Exploration, Weekly Jams and Daily Jams | Every six hours; missing feeds retry after 15 minutes |

The `daily` source shows each playlist TIDAL returns separately (for example, **TIDAL · My Mix 1**) and keeps **TIDAL · Daily** as a combined playlist. Names and counts depend on the account. If TIDAL omits names, the proxy numbers mixes in the order returned.

TIDAL tracks keep their original IDs, order and repeats. Video items are skipped. Unavailable tracks can still fail at playback. The proxy uses the catalogue account through HiFi-API for ListenBrainz searches and missing track metadata. Streaming continues through Octo-Fiesta and your paid HiFi-API account. Leave both account roles unchanged.

**Test status** • Offline tests simulate upstream responses, including TIDAL. Live authorization, actual mix payloads, playback, NaviBeat and Docker still need verification on your installation.

## First installation

Download just [compose.yaml](https://raw.githubusercontent.com/FJLabs-Designs/NaviBeat-Playlist-Proxy/main/compose.yaml). It pulls `ghcr.io/fjlabs-designs/navibeat-playlist-proxy:latest` for Linux AMD64 or ARM64. No source checkout, local build or `.env` is required. NaviBeat connects to `lb-mixes` on port **5280**, which forwards normal requests to Octo-Fiesta. For ListenBrainz alone, skip the TIDAL developer setup and account linking in steps 5 and 8.

Use a terminal on the **Docker host** where you run Octo-Fiesta and HiFi-API. Commands assume a Linux or macOS shell with Docker Compose v2. For a NAS or remote Linux server, SSH into that machine first. You can use a browser on your usual computer for TIDAL sign-in.

### 1. Verify your existing setup


- New ListenBrainz accounts may not have any “Created for you” playlists yet. This does not block TIDAL.
- Confirm you can currently play a TIDAL-only song in NaviBeat through Octo-Fiesta. This assumes a TIDAL-enabled Octo-Fiesta build with external IDs like `ext-tidal-song-77712242`, and a reachable, trusted [HiFi-API](https://github.com/binimum/hifi-api) with the v2 `GET /search/?s=…` metadata endpoint. An Octo-Fiesta setup using native TIDAL login alone still needs that separate search endpoint for this prototype.
- In your **existing Octo-Fiesta** service, verify `STORAGE_MODE=Cache`, `DOWNLOAD_MODE=Track` and `AUTO_UPGRADE_QUALITY=false`. These names are for its supplied Compose project's .env file. Use `Subsonic__StorageMode`, `Subsonic__DownloadMode` and `Subsonic__AutoUpgradeQuality` for direct container environment entries. Keep the temporary cache outside every Navidrome music folder.
- You may leave local track reuse enabled. The new service never checks your local collection when building these lists. Octo-Fiesta may still reuse a match at playback. Disabling `REUSE_LIBRARY_TRACKS` affects all of Octo-Fiesta and can increase network use.
- This prototype targets one trusted user's connection. Use NaviBeat's normal username/password server login, which sends the Subsonic `u` parameter. An API key alone or an SSO-only session will not select a mix. The username is a display filter, not an access control boundary. Keep multi-user and public traffic on your existing endpoint.

Keep the current NaviBeat server address for rollback. Pick one private playlist you created on the paid account and one track you know is missing from Navidrome. You will use both for the final checks.

### 2. Download the Compose file

Use a new directory on the server for first installation. Do not overwrite a personalized Compose file when updating.

```sh
docker compose version
mkdir NaviBeat-Proxy
cd NaviBeat-Proxy
curl -fsSLo compose.yaml https://raw.githubusercontent.com/FJLabs-Designs/NaviBeat-Playlist-Proxy/main/compose.yaml
chmod 600 compose.yaml
```

Run the remaining Compose commands in this directory. Keep your personalized file private.

### 3. Check the published ports

```sh
docker ps --format 'table {{.Names}}\t{{.Ports}}'
```

The supplied Compose file uses `host.docker.internal` to reach services on the Docker host. Use the port **before** the arrow in `docker ps`:

| Service | Example mapping | Default URL |
|---|---|---|
| Octo-Fiesta | `0.0.0.0:5274->8080/tcp` | `http://host.docker.internal:5274` |
| HiFi-API | `0.0.0.0:8000->8000/tcp` | `http://host.docker.internal:8000` |

If a service runs elsewhere or binds only to a specific LAN address, use its reachable private URL instead. A host service bound only to `127.0.0.1` may not be accessible through the host gateway. Do not expose upstream ports to the internet. Use base URLs without `/rest`, `/search/` or credentials. `localhost` inside the proxy refers to the proxy itself.

### 4. Identify your usernames and paid TIDAL user ID

| Setting | Where to find it |
|---|---|
| LISTENBRAINZ_USER | Sign in at [ListenBrainz](https://listenbrainz.org/), open your profile and use the username after `/user/`. Enter just the username. No ListenBrainz token is required. |
| NAVIDROME_USER | Use the exact login name and capitalization from your working NaviBeat server connection. The password stays in NaviBeat. |
| TIDAL_USER_ID | Use the numeric `userID` belonging to the subscription account in HiFi-API. This differs from the developer app's client ID. |

To find the token file, inspect only the HiFi-API mount paths.

```sh
docker inspect --format '{{range .Mounts}}{{println .Source "->" .Destination}}{{end}}' hifi-api
```

Look for a mount ending in `token.json` or a directory containing it. If HiFi-API uses the standard working-directory file, this optional command prints only account roles and IDs. Replace the container name or the file path inside the command if yours differs.

```sh
docker exec hifi-api python -c 'import json; rows=json.load(open("token.json")); rows=rows if isinstance(rows,list) else [rows]; print([(r.get("role","playback"),r.get("userID")) for r in rows])'
```

For example, with `[('playback', '12345678'), ('catalog', '87654321')]`, enter `12345678`. If the image has only `python3`, use that command instead of `python`. If the file is elsewhere, inspect it privately on the host. If there is no ID, check the paid account's original HiFi-API authorization configuration. Never paste the token file into chat, the new project or the developer dashboard. Leave the catalogue account's role unchanged.

### 5. Register the TIDAL application

1. Open the [TIDAL developer portal](https://developer.tidal.com/) in a private browser window and sign in with your subscription account. Complete developer registration if prompted.
2. Open the dashboard, create a new app and give it a recognizable name, such as **NaviBeat personal playlists**. If asked for a description, explain that it reads your own playlists and personalized recommendations for a private home music player.
3. In the app settings, add and save this redirect URI exactly, including the port and path, with no trailing slash.

   ```text
   http://localhost:8765/callback
   ```

4. Enable and save the read permissions `user.read`, `playlists.read` and `recommendations.read`. The first verifies your account, the second reads your playlists and the third reads personalized feeds. No write permissions are needed. If the dashboard does not offer recommendations access, start with `TIDAL_SOURCES=owned`. Link again after gaining access and restoring the full source list.
5. Copy the new app's **Client ID** into TIDAL_CLIENT_ID. The helper uses OAuth with PKCE. Leave the client secret and existing HiFi-API tokens out of this project.

The redirect address belongs to the computer running your browser. Port 8765 should be unused. No port forwarding or Docker mapping is required for it. If you choose a different accepted loopback address, enter exactly the same value in the portal and TIDAL_REDIRECT_URI.

### 6. Personalize compose.yaml

Open `nano compose.yaml`. Under `services.lb-mixes.environment`, replace both usernames, check the URLs from step 3 and enter your TIDAL client and user IDs as quoted strings. Use `$$` for a literal dollar sign. Do not put passwords, client secrets or OAuth tokens in Compose.

- **MIXES** selects ListenBrainz feeds. For all three, use `weekly-exploration,weekly-jams,daily-jams`. Keep at least one. An empty LB_CONTACT uses your public profile URL.
- **LISTENBRAINZ_TOKEN** is optional. For authenticated API requests, put `LISTENBRAINZ_TOKEN=your-user-token` in a private `.env` beside `compose.yaml` (`chmod 600 .env`). Use the raw [ListenBrainz User Token](https://listenbrainz.org/settings/), without the `Token` prefix. Existing installations must also add `LISTENBRAINZ_TOKEN: "${LISTENBRAINZ_TOKEN:-}"` under the proxy's `environment` and run `docker compose up -d` with the updated image. An empty value uses anonymous API requests. Only ListenBrainz receives this header. A token may not resolve a browser verification challenge.
- **TIDAL_SOURCES** selects the TIDAL feeds. Keep the example to include all supported sources. Use comma-separated names without spaces. An empty TIDAL_CLIENT_ID disables all TIDAL playlist imports while allowing ListenBrainz matching through HiFi-API.
- **ports** defaults to `127.0.0.1:5280:5280` for local access. For a trusted LAN, use the server's LAN address, for example `192.168.1.40:5280:5280`. `0.0.0.0:5280:5280` binds all IPv4 interfaces. Prefer HTTPS or a VPN. Keep port 5280 off the public internet.

When migrating, keep the same project directory and volume. Transfer your usernames, IDs, feed selections, contact and redirect URI to `environment`. Use the URLs from step 3 and set the previous bind address in `ports`. No other settings are required. Retire `.env` after checking the configuration.

### 7. Pull the image and check connectivity

```sh
docker compose config --quiet
docker compose pull lb-mixes
```

The first command checks Compose syntax. This optional check runs inside a temporary proxy container and tests both URLs without sending credentials or requesting music.

```sh
docker compose run --rm --no-deps lb-mixes python -c '
import os, socket, urllib.parse
for key in ("OCTO_URL", "HIFI_URL"):
    u = urllib.parse.urlsplit(os.environ[key])
    with socket.create_connection((u.hostname, u.port or (443 if u.scheme == "https" else 80)), timeout=5):
        print(key, "reachable")
'
```

Expect two lines ending in `reachable`. A refused connection usually means the published port or bind address is wrong, or the service is stopped. This check tests TCP connectivity only.

### 8. Link your paid account once

Run the following in an interactive terminal. Keep it open while using the browser.

```sh
docker compose run --rm --no-deps lb-mixes python tidal.py
```

1. Copy the entire authorization link printed by the command into a private browser window. Sign in with the **paid** account and approve the permissions.
2. After approval, the browser should redirect to `http://localhost:8765/callback?...`. A connection-refused page at this point is expected. If you still see a TIDAL login or error page, finish authorization first.
3. Select the address bar and copy the full redirected URL, including all text after the question mark. Paste it into the waiting terminal prompt and press Enter. The prompt hides your input. Keep the URL private.
4. Look for `Main TIDAL account verified and linked.` The helper checks the returned state and account ID. The temporary container exits, and the saved session remains in the named volume.

If you linked the wrong account or the code expired, rerun the command and open the newly generated link. Do not reuse an old redirect. For a later re-link, stop the running proxy first with `docker compose stop lb-mixes`, repeat this step and then start it again.

### 9. Start the proxy and check the first sync

```sh
docker compose up -d
docker compose ps
docker compose logs -f lb-mixes
```

Look for `TIDAL owned ready`, `TIDAL daily ready`, `TIDAL discovery ready`, `TIDAL new-release ready` and `weekly-exploration ready`. Counts depend on your account. A large collection may take several minutes. Press Ctrl+C to leave the log viewer. The service keeps running.

For the loopback example, run the following on the Docker host. If you chose a LAN bind address, replace 127.0.0.1 with that address.

```sh
curl -fsS http://127.0.0.1:5280/healthz
```

`ready` counts all available virtual playlists, including cached ones. `listenbrainz` and `tidal` each report their own `ready` count and refresh `status` (`starting`, `refreshing`, `ok`, `incomplete`, `failed` or `disabled`). Check `listenbrainz.error` and the logs for failures. A failed refresh can coexist with playable cached lists.

### 10. Connect NaviBeat

Keep your existing profile as a fallback if your client allows multiple profiles. Add a Subsonic-compatible connection or change just the server address in the current profile. Use the same Navidrome username and password you use through Octo-Fiesta.

| Connection | Server address to enter |
|---|---|
| NaviBeat on the Docker host with loopback binding | `http://127.0.0.1:5280` |
| Phone or laptop on the trusted LAN with the example LAN binding | `http://192.168.1.40:5280` using your actual server IP |
| Private HTTPS reverse proxy | Your HTTPS URL routing to the host's published port 5280. |

Use the server base address without `/healthz` or `/rest`. Select that connection, go online and refresh **Library → Playlists**. Look for your existing local playlists, **TIDAL ·** entries and **ListenBrainz · Weekly Exploration**. The extra entries appear through this proxy. Opening the original Navidrome web interface or connecting directly to Octo-Fiesta bypasses them.

Open the private playlist you selected in step 1 and compare its first few tracks with TIDAL. Then open a personalized feed and play a track. You can keep editing the original playlists in TIDAL. The next successful sync reflects those changes.


## Verify the listening workflow

- Open a familiar local album and one existing playlist. Check that playback and seeking still work.
- Open the ListenBrainz playlist and play one recommendation you do not own. Check the Octo-Fiesta logs or its temporary cache and confirm no permanent files appeared in the Navidrome music directory.
- Add artists worth keeping manually in Lidarr. Avoid starring external songs, saving them to a normal playlist or favoriting external albums through Octo-Fiesta. Those actions can request permanent copies even in cache mode. The bridge blocks writes to its own virtual playlists. Normal client actions still reach Octo-Fiesta.
- NaviBeat may separately cache played audio on your device. Check its “Keep Streamed Songs” option if storage matters. A cache is temporary audio storage. Streaming here means no automatic permanent server import during ordinary playback.
- Octo-Fiesta can drop server scrobbles for cache-only plays. Check ListenBrainz after a completed remote song. Where available, NaviBeat's direct scrobbling setting can help, but check that local listens do not get counted twice.

## Matching, refresh and troubleshooting

The service reads ListenBrainz “created for you” metadata through the API at startup and every six hours. New playlist versions are resolved in the original order. Title, artist, album and duration guide TIDAL matching. Missing tracks and many alternate versions are skipped. Text matching can still choose the wrong edition. On restart the proxy restores enabled mixes from `/data/listenbrainz.json` for the same ListenBrainz and Navidrome users before refreshing. Outages retain previous lists. An incomplete or failed refresh retries after 15 minutes.

| Symptom | Check |
|---|---|
| Local playback works but the mix is absent | Check the match count, exact username, the active server address and online mode. The app must read OpenSubsonic getPlaylists and getPlaylist. A client view using only Navidrome's native API or a cached list will not see the extra row. |
| No playlists found | Verify that ListenBrainz generated that mix for this username. Daily Jams may require following troi-bot. |
| Search errors or zero matches | Check HIFI_URL from the proxy, its TIDAL session and the metadata endpoint. A working native TIDAL login in Octo-Fiesta alone does not guarantee the separate HiFi-API is ready. |
| Songs appear, playback fails | Confirm the new proxy points at Octo-Fiesta, not directly at Navidrome. Test a normal TIDAL search through the same connection. The two TIDAL accounts should have comparable catalogs. |
| First refresh works but the list looks old | Refresh in NaviBeat. To force a new metadata search run `docker compose restart lb-mixes`. |

## TIDAL troubleshooting and storage

A 403 suggests missing app permissions or an unavailable feed. A 401 after automatic refresh calls for re-linking. An empty mix may be unavailable for your account. A 429 stops the remaining TIDAL sync until the next interval. Failed sources retain their prior snapshot. A successful owned sync removes deleted playlists. If a playlist appears stale, check the logs and refresh NaviBeat. The proxy checks lastModifiedAt to avoid reloading unchanged owned playlists.

The private Docker volume `tidal-data` contains OAuth credentials and playlist metadata in plaintext with restricted filesystem permissions. Protect the Docker host and backups. Cached TIDAL lists can remain visible during outages, including after revocation. Use only a private, single-user endpoint. To clear the saved session and cache, run `docker compose down -v` in this dedicated project only and revoke the app in TIDAL. Ordinary `docker compose down` preserves the volume.

[TIDAL authorization](https://developer.tidal.com/documentation/api-sdk/api-sdk-authorization) · [TIDAL API](https://tidal-music.github.io/tidal-api-reference/)

## Privacy and rollback

The proxy handles your client traffic, including authentication parameters. Use trusted internal hosts. It forwards requests to the configured Octo-Fiesta URL. The ListenBrainz sync sends the public ListenBrainz username and contact header to ListenBrainz and artist/title searches to the configured HiFi-API. It uses no stored client password, no client cookie jar and no request access log. Review your own reverse proxy's logging settings for sensitive query strings. A separate contact address for the ListenBrainz user agent can be provided using LB_CONTACT.

To remove the prototype, switch NaviBeat back to its previous server address and run `docker compose down` in **this project's** folder. The TIDAL volume remains unless removed as described above.

## Updates

In the same project directory, run `docker compose pull` followed by `docker compose up -d`. Keep your personalized Compose file and named volume. To pin a build, replace `latest` with `sha-` followed by the full Git commit ID.

## Development

The proxy and account linker are written in Rust. Personalized cover rendering uses Pillow through PyO3 to preserve the existing JPEG output. For local development on Linux or macOS, install stable Rust and Python 3.12 with development headers and a shared library, then run:

```sh
python3.12 -m venv .venv
.venv/bin/python -m pip install -r requirements.txt
cargo test --locked
cargo build --locked --release
```

Use `cargo run --release` for the proxy or `cargo run --release -- link` for the account linker. Cargo sets the Python paths for the local `.venv`. When running the binary directly outside Docker, set `PYTHONPATH` to the absolute path of `.venv/lib/python3.12/site-packages`. The Docker image includes Pillow and still accepts `python tidal.py` and `python library_mix.py`.

All network test fixtures use loopback. No account or music files are used. `docker build -t navibeat-playlist-proxy:local .` also runs the tests. Pushes to `main` publish tested images to GHCR. The package owner must set the package visibility to public once for anonymous pulls.

[ListenBrainz playlists](https://listenbrainz.readthedocs.io/en/latest/users/api/playlist.html) · [Octo-Fiesta external IDs](https://github.com/V1ck3s/octo-fiesta/wiki/External-ID-Format) · [Octo-Fiesta endpoints](https://github.com/V1ck3s/octo-fiesta/wiki/API-Endpoints) · [OpenSubsonic playlist list](https://opensubsonic.github.io/docs/endpoints/getplaylists/) · [OpenSubsonic playlist contents](https://opensubsonic.github.io/docs/endpoints/getplaylist/)
