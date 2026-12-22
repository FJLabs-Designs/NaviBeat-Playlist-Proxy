"""Read-only ListenBrainz playlists for a single-user Octo-Fiesta endpoint."""
import asyncio
import mix_art
import tidal
from contextlib import suppress
from datetime import datetime, timezone
import json
import logging
import os
import re
import time
import unicodedata
from urllib.parse import parse_qsl, quote, urlencode, urlsplit
from uuid import UUID
from xml.etree import ElementTree as ET

from aiohttp import ClientSession, ClientTimeout, DummyCookieJar, web
from multidict import CIMultiDict
from yarl import URL

LOG = logging.getLogger('mixes')
KINDS = {'weekly-exploration': 'Weekly Exploration', 'weekly-jams': 'Weekly Jams',
         'daily-jams': 'Daily Jams'}
PREFIX = 'lb-stream-'
JSPF = 'https://musicbrainz.org/doc/jspf#playlist'
LB = 'https://api.listenbrainz.org/1'
HOP = {'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization',
       'te', 'trailer', 'transfer-encoding', 'upgrade', 'proxy-connection'}
LIMIT = 8 * 1024 * 1024
NS = 'http://subsonic.org/restapi'
ET.register_namespace('', NS)


def endpoint(raw):
    parsed = urlsplit(raw)
    if (parsed.scheme not in ('http', 'https') or not parsed.hostname
            or parsed.username is not None or parsed.query or parsed.fragment):
        raise ValueError('Use an HTTP(S) service URL with no credentials, query or fragment')
    return raw.rstrip('/')


def norm(value):
    s = unicodedata.normalize('NFKD', str(value or '')).casefold()
    return ''.join(ch for ch in s if ch.isalnum())


def primary(s):
    return re.split(r'\s+(?:ft\.?|feat\.?|featuring|with|&|×|x)\s+|,\s+', s, 1, re.I)[0]


def track_info(source):
    title = str(source.get('title') or '').strip()
    artist = str(source.get('creator') or source.get('artist') or '').strip()
    seconds = float(source.get('duration') or 0)
    if seconds > 4000:  # JSPF durations in milliseconds
        seconds /= 1000
    return artist, title, seconds


def match(source, items):
    """Reject different versions and weak matches. Prefer same album / closest duration."""
    artist, title, seconds = track_info(source)
    artists = {norm(artist), norm(primary(artist))} - {''}
    clean = re.sub(r'\s*[(\[]?(?:feat\.?|ft\.?|featuring)\s+.*$', '', title, flags=re.I)
    want = {norm(title), norm(clean)} - {''}
    ranked = []
    for item in items:
        if not isinstance(item, dict) or not str(item.get('id', '')).isdigit():
            continue
        if item.get('allowStreaming') is False or item.get('streamReady') is False:
            continue
        singer = (item.get('artist') or {}).get('name')
        name = item.get('title') or ''
        version = item.get('version') or ''
        if norm(singer) not in artists or not name:
            continue
        full = norm(name + ' ' + version)
        if version and norm(version) not in norm(name) and full not in want:
            continue
        if norm(name) not in want and full not in want:
            continue
        delta = abs(int(item.get('duration') or 0) - seconds) if seconds else 0
        if delta > 6:
            continue
        album = norm((item.get('album') or {}).get('title'))
        same = bool(album) and album == norm(source.get('album'))
        ranked.append(((same, norm(artist) == norm(singer), -delta), item))
    return max(ranked, key=lambda x: x[0])[1] if ranked else None


def song(item, position):
    artist = item.get('artist') or {}
    album = item.get('album') or {}
    obj = dict(id=f"ext-tidal-song-{item['id']}", title=item['title'], artist=artist['name'],
               album=album.get('title') or '', duration=int(item.get('duration') or 0),
               isDir=False, isVideo=False, type='music', mediaType='song',
               track=int(item.get('trackNumber') or position), discNumber=int(item.get('volumeNumber') or 1))
    if album.get('id'):
        obj['albumId'] = obj['parent'] = obj['coverArt'] = f"ext-tidal-album-{album['id']}"
    if artist.get('id'):
        obj['artistId'] = f"ext-tidal-artist-{artist['id']}"
    return obj


def find_latest(records, kind):
    choices = []
    for row in records:
        rec = row.get('playlist', row)
        meta = (rec.get('extension') or {}).get(JSPF) or {}
        algo = (meta.get('additional_metadata') or {}).get('algorithm_metadata') or {}
        source = str(algo.get('source_patch') or '').lower().replace('_', '-')
        if source != kind and (source or not str(rec.get('title', '')).lower().startswith(KINDS[kind].lower())):
            continue
        try:
            pid = str(UUID(str(rec['identifier']).rstrip('/').split('/')[-1]))
            date = meta.get('last_modified_at') or rec.get('date') or '1970-01-01T00:00:00Z'
            ts = datetime.fromisoformat(date.replace('Z', '+00:00')).timestamp()
        except (ValueError, KeyError, TypeError, AttributeError, OverflowError):
            continue
        choices.append((ts, pid))
    return max(choices) if choices else None


async def read_limited(response):
    data = bytearray()
    async for chunk in response.content.iter_chunked(65536):
        data.extend(chunk)
        if len(data) > LIMIT:
            raise ValueError('Metadata response too large')
    return bytes(data)


class ListenBrainzResponseError(ValueError):
    pass


class Catalog:
    def __init__(self, user, hifi, kinds, lb=LB, pause=0.5, folder=tidal.STATE, token=''):
        self.user, self.hifi, self.kinds = user, endpoint(hifi), kinds
        self.lb, self.pause = endpoint(lb), pause
        self.token = token.strip()
        self.lists = {}
        self.last = {}
        self.next_lb = 0
        self.next_search = 0
        self.cache = folder / 'listenbrainz.json'
        self.identity = [user, os.getenv('NAVIDROME_USER')]
        self.status = 'starting'
        self.error = None

    def restore(self):
        try:
            data = json.loads(self.cache.read_text())
            if data['identity'] != self.identity:
                return
            for kind in self.kinds:
                key = PREFIX + kind
                pl = data['lists'].get(key)
                if (isinstance(pl, dict) and pl.get('id') == key and pl.get('created')
                        and isinstance(pl.get('entry'), list) and pl['entry']):
                    self.lists[key] = pl
        except FileNotFoundError:
            pass
        except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
            LOG.warning('Ignoring unreadable ListenBrainz cache (%s)', safe_error(exc))

    async def fetch(self, url, params, listenbrainz=False):
        headers = {}
        if listenbrainz:
            contact = os.getenv('LB_CONTACT') or 'https://listenbrainz.org/user/' + quote(self.user, safe='')
            headers['User-Agent'] = f'NaviBeatLibraryMix/0.1 ({contact})'
            if self.token:
                headers['Authorization'] = 'Token ' + self.token
            await asyncio.sleep(max(0, self.next_lb - time.monotonic()))
            self.next_lb = time.monotonic() + 1.1
        else:
            await asyncio.sleep(max(0, self.next_search - time.monotonic()))
            self.next_search = time.monotonic() + self.pause
        async with self.http.get(url, params=params, headers=headers, allow_redirects=False) as r:
            if listenbrainz and (r.headers.get('X-RateLimit-Remaining') == '0' or r.status == 429):
                reset = float(r.headers.get('X-RateLimit-Reset-In', '60'))
                self.next_lb = max(self.next_lb, time.monotonic() + reset)
            if r.status != 200:
                raise RuntimeError(f'HTTP {r.status}')
            body = await read_limited(r)
            if listenbrainz and (r.content_type == 'text/html' or body.lstrip().startswith(b'<')):
                if b'verifying your browser' in body[:4096].lower():
                    raise ListenBrainzResponseError('Browser verification required instead of JSON')
                raise ListenBrainzResponseError('Received HTML instead of JSON')
            return json.loads(body)

    async def refresh(self):
        path = self.lb + '/user/' + quote(self.user, safe='') + '/playlists/createdfor'
        rows = []
        for _ in range(10):
            result = await self.fetch(path, {'count': 100, 'offset': len(rows)}, True)
            page = result['playlists']
            rows.extend(page)
            if not page or len(rows) >= int(result.get('playlist_count', len(rows))):
                break
        if not rows:
            self.last.clear()
            LOG.info('ListenBrainz returned zero created-for playlists. Keeping any previous lists.')
            return
        for kind in self.kinds:
            latest = find_latest(rows, kind)
            if not latest:
                self.last.pop(kind, None)
                LOG.warning('No %s found on ListenBrainz. Keeping any previous list.', kind)
                continue
            try:
                await self.build(kind, latest)
            except Exception as exc:
                self.last.pop(kind, None)
                self.error = safe_error(exc)
                LOG.warning('%s refresh failed (%s). Retaining prior list.', kind, safe_error(exc))

    async def build(self, kind, latest):
        stamp, pid = latest
        if self.last.get(kind) == latest:
            return
        data = await self.fetch(self.lb + '/playlist/' + pid, {'fetch_metadata': 'true'}, True)
        originals = data['playlist']['track']
        if not originals or len(originals) > 500:
            raise ValueError('Invalid track count')
        found = []
        errors = 0
        previous = self.lists.get(PREFIX + kind)
        for pos, track in enumerate(originals, 1):
            artist, title, _ = track_info(track)
            if not artist or not title:
                continue
            try:
                answer = await self.fetch(self.hifi + '/search/', {'s': (primary(artist) + ' ' + title)[:350]})
                data = answer.get('data', answer)
                items = data.get('tracks', data).get('items', []) if isinstance(data, dict) else data
                if not isinstance(items, list):
                    raise ValueError('Invalid search response')
                choice = match(track, items)
                if choice:
                    found.append(song(choice, pos))
            except Exception as exc:
                errors += 1
                LOG.warning('HiFi-API search error at position %d (%s)', pos, safe_error(exc))
                if errors >= 3 or (isinstance(exc, RuntimeError) and str(exc) in ('HTTP 429', 'HTTP 401', 'HTTP 403')):
                    raise
        if not found:
            self.last.pop(kind, None)
            LOG.warning('%s matched 0 of %d tracks. Keeping any previous list.', kind, len(originals))
            return
        if previous and errors:
            self.last.pop(kind, None)
            LOG.warning('%s search incomplete. Keeping previous list.', kind)
            return
        datestr = datetime.fromtimestamp(stamp, timezone.utc).isoformat().replace('+00:00', 'Z')
        key = PREFIX + kind
        if previous and previous['entry'] == found and previous['created'] == datestr:
            changed = previous['changed']
        else:
            changed = datetime.now(timezone.utc).isoformat(timespec='seconds').replace('+00:00', 'Z')
        playlist = dict(id=key, name='ListenBrainz · ' + KINDS[kind], public=False,
                        owner='ListenBrainz', created=datestr, changed=changed, entry=found,
                        songCount=len(found), duration=sum(row['duration'] for row in found),
                        comment=f"Read-only • TIDAL • {len(found)}/{len(originals)} • {datestr[:10]}")
        if found[0].get('coverArt'):
            playlist['coverArt'] = found[0]['coverArt']
        self.lists[key] = playlist
        if errors:
            self.last.pop(kind, None)
        else:
            self.last[kind] = latest
        LOG.info('%s ready. Matched %d of %d. Search errors %d.', kind, len(found), len(originals), errors)

    async def refresh_once(self):
        self.status, self.error = 'refreshing', None
        try:
            await self.refresh()
        except Exception as exc:
            self.status, self.error = 'failed', safe_error(exc)
            LOG.warning('ListenBrainz refresh failed (%s). Keeping prior lists.', self.error)
            return
        self.status = 'ok' if all(k in self.last for k in self.kinds) else 'incomplete'
        lists = {k:v for k,v in self.lists.items() if k.startswith(PREFIX)}
        if lists:
            try:
                await asyncio.to_thread(tidal.save, self.cache, dict(identity=self.identity, lists=lists))
            except OSError as exc:
                LOG.warning('Cannot save ListenBrainz cache (%s)', safe_error(exc))

    async def run(self):
        self.restore()
        async with ClientSession(cookie_jar=DummyCookieJar(), timeout=ClientTimeout(total=15)) as self.http:
            while True:
                await self.refresh_once()
                await asyncio.sleep(21600 if self.status == 'ok' else 900)


def safe_error(exc):
    if isinstance(exc, ListenBrainzResponseError):
        return str(exc)
    return str(exc) if type(exc) is RuntimeError and re.fullmatch(r'HTTP \d+', str(exc)) else type(exc).__name__


def authenticated_playlists(payload):
    if payload.lstrip().startswith(b'{'):
        doc = json.loads(payload)
        body = doc.get('subsonic-response', {})
        return doc if body.get('status') == 'ok' and 'playlists' in body else None
    if b'<!DOCTYPE' in payload or b'<!ENTITY' in payload or b'\0' in payload:
        raise ValueError('Unsupported XML')
    root = ET.fromstring(payload)
    ns = root.tag.split('}')[0] + '}' if root.tag.startswith('{') else ''
    if root.get('status') == 'ok' and root.find(ns + 'playlists') is not None:
        return root


def amend(payload, lists, virtual_id):
    """Only extend a successfully authenticated getPlaylists response."""
    listing = not virtual_id
    doc = authenticated_playlists(payload)
    if doc is None:
        return payload
    if isinstance(doc, dict):
        body = doc['subsonic-response']
        if listing:
            base = body['playlists'] or {}
            ours = [{k: v for k, v in pl.items() if k != 'entry'} for pl in lists.values()]
            base['playlist'] = ours + (base.get('playlist') or [])
            body['playlists'] = base
        else:
            del body['playlists']
            if virtual_id in lists:
                body['playlist'] = lists[virtual_id]
            else:
                body.update(status='failed', error={'code': 70, 'message': 'Mix not ready'})
        return json.dumps(doc, ensure_ascii=False).encode()
    root = doc
    ns = root.tag.split('}')[0] + '}' if root.tag.startswith('{') else ''
    base = root.find(ns + 'playlists')

    def attrs(record):
        return {k: str(v).lower() if isinstance(v, bool) else str(v)
                for k, v in record.items() if k != 'entry'}
    if listing:
        for pl in reversed(list(lists.values())):
            base.insert(0, ET.Element(ns + 'playlist', attrs(pl)))
    else:
        root.remove(base)
        if virtual_id in lists:
            pl = lists[virtual_id]
            node = ET.SubElement(root, ns + 'playlist', attrs(pl))
            for row in pl['entry']:
                ET.SubElement(node, ns + 'entry', attrs(row))
        else:
            root.set('status', 'failed')
            ET.SubElement(root, ns + 'error', code='70', message='Mix not ready')
    return ET.tostring(root, encoding='utf-8', xml_declaration=True)


def relay_headers(headers, omit=()):
    blocked = HOP | set(omit) | {k.strip().lower() for k in headers.get('Connection', '').split(',')}
    return CIMultiDict((k, v) for k, v in headers.items() if k.lower() not in blocked)


def application(catalog, user, octo_url, refresh=True):
    target = endpoint(octo_url)
    app = web.Application(client_max_size=8 * 1024 * 1024)
    session = None

    async def lifetime(app):
        nonlocal session
        timeout = ClientTimeout(total=None, sock_connect=10, sock_read=180)
        async with ClientSession(cookie_jar=DummyCookieJar(), auto_decompress=False,
                                 timeout=timeout) as session:
            tasks = []
            if refresh:
                tasks.append(asyncio.create_task(catalog.run()))
                if getattr(catalog, 'tidal', None):
                    tasks.append(asyncio.create_task(catalog.tidal.run()))
            yield
            for task in tasks:
                task.cancel()
                with suppress(asyncio.CancelledError):
                    await task

    async def fetch_image(url):
        if not url or not url.startswith(tidal.CDN):
            raise web.HTTPNotFound()
        # Never forward Subsonic credentials or cookies to the image CDN.
        async with session.get(url, allow_redirects=False, auto_decompress=True,
                               timeout=ClientTimeout(total=15)) as image:
            if image.status != 200 or image.content_type not in ('image/jpeg', 'image/png', 'image/webp'):
                raise web.HTTPBadGateway(text='TIDAL artwork unavailable')
            return await read_limited(image), image.content_type

    async def cover(art_id):
        art = next((pl.get('_art') for pl in catalog.lists.values() if pl.get('coverArt') == art_id), None)
        if isinstance(art, dict):
            results = await asyncio.gather(*(fetch_image(url) for url in art.get('photos', [])[:4]),
                                           return_exceptions=True)
            photos = [result[0] if isinstance(result, tuple) else None for result in results]
            data = await asyncio.to_thread(mix_art.render, art, photos)
            mime = 'image/jpeg'
        else:
            data, mime = await fetch_image(art)
        return web.Response(body=data, content_type=mime, headers={'Cache-Control': 'private, max-age=86400'})

    async def proxy(req):
        if req.path == '/healthz':
            remote = getattr(catalog, 'tidal', None)
            return web.json_response({
                'up': True, 'ready': len(catalog.lists),
                'listenbrainz': {'ready': sum(k.startswith(PREFIX) for k in catalog.lists),
                                 'status': catalog.status, 'error': catalog.error},
                'tidal': {'ready': sum(k.startswith(tidal.PREFIX) for k in catalog.lists),
                          'status': remote.status if remote else 'disabled'},
            })
        path = req.rel_url.raw_path
        query = req.rel_url.raw_query_string
        if not path.startswith('/'):
            raise web.HTTPBadRequest()
        action = req.path.rstrip('/').rsplit('/', 1)[-1].lower().removesuffix('.view')
        if not req.path.lower().startswith('/rest/'):
            action = ''
        content = None
        eligible = False
        vid = None
        if action in ('getplaylist', 'getplaylists', 'getcoverart', 'updateplaylist', 'createplaylist',
                      'deleteplaylist', 'star', 'unstar', 'download') and req.method in ('GET', 'POST'):
            pairs = list(req.query.items())
            query_count = len(pairs)
            if req.can_read_body:
                content = await req.read()
                if req.content_type == 'application/x-www-form-urlencoded':
                    pairs += parse_qsl(content.decode('utf-8'), keep_blank_values=True)
            if action == 'getcoverart':
                # Navia treats unrecognized cover keys as album IDs and prepends al-.
                aliases = ('al-' + tidal.ART_PREFIX, 'al-ext-tidal-album-')
                normalized = [(k, v[3:] if k.lower() == 'id' and v.startswith(aliases) else v)
                              for k, v in pairs]
                if normalized[:query_count] != pairs[:query_count]:
                    query = urlencode(normalized[:query_count])
                if normalized[query_count:] != pairs[query_count:]:
                    content = urlencode(normalized[query_count:]).encode()
                pairs = normalized
            ids = [v for k, v in pairs if k.lower() in ('id', 'playlistid') and v.startswith((PREFIX, tidal.PREFIX))]
            users = [v for k, v in pairs if k.lower() == 'u']
            eligible = users == [user] and all(v in ('', user) for k, v in pairs if k.lower() == 'username')
            if ids:
                if not eligible:
                    raise web.HTTPNotFound()
                if action != 'getplaylist' and not (action == 'getcoverart' and ids[0].startswith(tidal.ART_PREFIX)):
                    raise web.HTTPForbidden(text='Recommendation playlists are read-only')
                vid = ids[0]
                # Use upstream authentication, even for a playlist only this service knows.
                path = '/rest/getPlaylists.view' if req.path.lower().endswith('.view') else '/rest/getPlaylists'
        change = eligible and (action == 'getplaylists' or vid is not None)
        if content is None and req.can_read_body:
            content = req.content.iter_chunked(65536)
        headers = relay_headers(req.headers, {'host', 'content-length', 'forwarded', 'x-forwarded-for',
                                             'x-real-ip', 'x-forwarded-host', 'x-forwarded-proto',
                                             'remote-user', 'x-remote-user', 'expect'})
        if change:
            headers['Accept-Encoding'] = 'identity'
            for key in ('If-None-Match', 'If-Modified-Since', 'Range'):
                headers.popall(key, None)
        url = URL(target + path + (('?' + query) if query else ''), encoded=True)
        try:
            async with session.request(req.method, url, headers=headers, data=content, allow_redirects=False,
                                       auto_decompress=change, skip_auto_headers={'Content-Type', 'Accept-Encoding'}) as upstream:
                if change:
                    data = await read_limited(upstream)
                    if upstream.status == 200:
                        try:
                            if action == 'getcoverart':
                                if authenticated_playlists(data) is not None:
                                    return await cover(vid)
                            else:
                                mixes = {k: dict(v, owner=user) for k, v in catalog.lists.items()}
                                for pl in mixes.values():
                                    pl.pop('_art', None)
                                data = amend(data, mixes, vid)
                        except (ValueError, TypeError, ET.ParseError, AttributeError):
                            if vid:
                                raise web.HTTPBadGateway(text='Unexpected playlist format')
                    out = relay_headers(upstream.headers, {'content-length', 'content-encoding', 'etag',
                                                           'last-modified', 'content-md5'})
                    out['Cache-Control'] = 'private, no-store'
                    return web.Response(body=data, status=upstream.status, headers=out)
                response = web.StreamResponse(status=upstream.status, headers=relay_headers(upstream.headers))
                await response.prepare(req)
                try:
                    async for chunk in upstream.content.iter_chunked(65536):
                        await response.write(chunk)
                    await response.write_eof()
                except (ConnectionError, asyncio.TimeoutError, web.HTTPException):
                    response.force_close()
                return response
        except web.HTTPException:
            raise
        except Exception as exc:
            LOG.warning('Octo-Fiesta connection problem (%s)', type(exc).__name__)
            raise web.HTTPBadGateway(text='Upstream connection problem') from None

    app.cleanup_ctx.append(lifetime)
    app.router.add_route('*', '/{path:.*}', proxy)
    return app


if __name__ == '__main__':
    logging.basicConfig(level=logging.INFO, format='%(levelname)s %(message)s')
    kinds = list(dict.fromkeys(x.strip() for x in os.getenv('MIXES', 'weekly-exploration').split(',')))
    if not kinds or not all(k in KINDS for k in kinds):
        raise SystemExit('Invalid MIXES. Choose from ' + ', '.join(KINDS))
    listener = os.environ['LISTENBRAINZ_USER'].strip()
    account = os.environ['NAVIDROME_USER'].strip()
    if listener in ('.','..') or not listener or not account or listener.startswith('replace-') or account.startswith('replace-'):
        raise SystemExit('Set LISTENBRAINZ_USER and NAVIDROME_USER in .env')
    service = Catalog(listener, os.environ['HIFI_URL'], kinds, token=os.getenv('LISTENBRAINZ_TOKEN', ''))
    client = os.getenv('TIDAL_CLIENT_ID','').strip()
    if client:
        owner = os.getenv('TIDAL_USER_ID','').strip()
        sources = list(dict.fromkeys(os.getenv('TIDAL_SOURCES','owned,daily,discovery,new-release').split(',')))
        if not owner.isdigit() or not set(sources) <= {'owned', *tidal.SOURCES}:
            raise SystemExit('Check TIDAL_USER_ID and TIDAL_SOURCES')
        # Isolate HTTP sessions and rate limits, share only the playlist dictionary.
        remote = Catalog(listener, service.hifi, [])
        remote.lists = service.lists
        service.tidal = tidal.Tidal(remote, song, client, owner, sources)
    web.run_app(application(service, account, os.environ['OCTO_URL']), port=5280, access_log=None)
