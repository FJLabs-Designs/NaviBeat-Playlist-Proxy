"""TIDAL v2 read-only metadata client. Run directly for interactive account linking."""
import asyncio
import base64
from datetime import datetime, timezone
from email.utils import parsedate_to_datetime
import getpass
import hashlib
import json
import logging
import mix_art
import os
from pathlib import Path
import re
import secrets
import tempfile
import time
from urllib.parse import parse_qs, urlencode, urlsplit

from aiohttp import ClientSession, ClientTimeout, DummyCookieJar

API = 'https://openapi.tidal.com/v2'
TOKEN = 'https://auth.tidal.com/v1/oauth2/token'
STATE = Path('/data')
LOG = logging.getLogger('tidal')
SOURCES = {'daily': ('userDailyMixes', 'Daily'),
           'discovery': ('userDiscoveryMixes', 'Discovery'),
           'new-release': ('userNewReleaseMixes', 'New Release')}
PREFIX = 'tidal-stream-'
ART_PREFIX = PREFIX+'art-'
CDN = 'https://resources.tidal.com/'
TRACKS = 'items.tracks:artists,items.tracks:albums'
PORTRAITS = 'items.tracks:artists.profileArt,items.tracks:albums'
REDIRECT = os.getenv('TIDAL_REDIRECT_URI', 'http://localhost:8765/callback')


def save(path, data):
    with tempfile.NamedTemporaryFile(mode='w', dir=path.parent, delete=False) as f:
        json.dump(data, f)
    os.replace(f.name, path)


def callback(url, state):
    parsed = urlsplit(url)
    args = parse_qs(parsed.query)
    if parsed._replace(query='', fragment='').geturl() != REDIRECT or args.get('state') != [state]:
        raise ValueError('Wrong redirect or state')
    return args['code'][0]


def cursor(doc):
    link = (doc.get('links') or {}).get('next')
    if not link:
        return None
    if isinstance(link, dict):
        link = link['href']
    return parse_qs(urlsplit(link).query)['page[cursor]'][0]


def identifier(row):
    value = str(row['id'])
    if not re.fullmatch('[a-zA-Z0-9_-]+', value):
        raise ValueError('Unexpected TIDAL ID')
    return value


def artwork(row, index, relation='coverArt'):
    refs = ((row.get('relationships') or {}).get(relation) or {}).get('data') or []
    for ref in refs:
        attrs = index.get(('artworks', str(ref.get('id'))), {}).get('attributes', {})
        if attrs.get('mediaType', 'IMAGE') != 'IMAGE':
            continue
        files = [f for f in attrs.get('files') or [] if (f.get('href') or '').startswith(CDN)]
        if files:
            best = min(files, key=lambda f: abs(((f.get('meta') or {}).get('width') or 0) - 640))
            return best['href']


def with_details(playlist, art, description=None):
    pl = playlist.copy()
    comment = (description or '').strip()
    if not comment and pl['id'] == PREFIX+'discovery-me':
        comment = 'Songs by new and familiar artists inspired by your listening history.'
    if not comment:
        artists = list(dict.fromkeys(s['artist'] for s in pl['entry'] if s.get('artist')))
        comment = ', '.join(artists[:3]) + (' and more' if len(artists) > 3 else '')
    pl['comment'] = comment
    pl.pop('_art', None)
    pl.pop('coverArt', None)
    if art:
        pl['_art'] = art
        key = art if isinstance(art, str) else json.dumps([mix_art.SIZE, art], sort_keys=True)
        pl['coverArt'] = ART_PREFIX + hashlib.sha256(key.encode()).hexdigest()[:24]
    elif pl['entry'] and 'coverArt' in pl['entry'][0]:
        pl['coverArt'] = pl['entry'][0]['coverArt']
    return pl


def metadata(row, index):
    attrs = row['attributes']
    def related(name):
        refs = row.get('relationships', {}).get(name, {}).get('data') or []
        if not refs:
            return {}
        ref = refs[0] if isinstance(refs, list) else refs
        return dict(index[(ref['type'], identifier(ref))]['attributes'], id=identifier(ref))
    artist = related('artists')
    if not artist.get('name'):
        raise KeyError('artist')
    duration = attrs.get('duration', 0)
    if isinstance(duration, str) and duration.startswith('PT'):
        duration = sum(float(num)*{'H':3600,'M':60,'S':1}[unit]
                       for num,unit in re.findall(r'([0-9.]+)([HMS])', duration))
    return dict(id=identifier(row), title=attrs['title'], artist=artist,
                album=related('albums'), duration=int(duration))


class Tidal:
    def __init__(self, catalog, song, client, owner, sources, folder=STATE):
        self.catalog, self.song = catalog, song
        self.client, self.owner, self.sources = client, owner, sources
        self.file = folder / 'oauth.json'
        self.cache = folder / 'playlists.json'
        self.identity = [client, owner, os.getenv('NAVIDROME_USER')]
        self.status = 'starting'
        self.auth = {}
        self.info = {}
        self.next_request = 0
        self.missing = 0

    async def exchange(self, **fields):
        async with self.http.post(TOKEN, data=dict(fields, client_id=self.client),
                                  allow_redirects=False) as resp:
            if resp.status != 200:
                raise RuntimeError(f'OAuth HTTP {resp.status}')
            data = await resp.json()
        self.auth = dict(access=data['access_token'], expires=time.time()+int(data['expires_in']),
                         refresh=data.get('refresh_token') or fields['refresh_token'],
                         identity=self.identity)
        if fields['grant_type'] == 'refresh_token':
            save(self.file, self.auth)

    async def get(self, path, **params):
        refreshed = False
        retries = 0
        while True:
            await asyncio.sleep(max(0, self.next_request - time.monotonic()))
            if self.auth['expires'] < time.time()+90:
                await self.exchange(grant_type='refresh_token', refresh_token=self.auth['refresh'])
                refreshed = True
            headers = {'Authorization':'Bearer '+self.auth['access'], 'Accept':'application/vnd.api+json'}
            self.next_request = time.monotonic() + 1.1
            async with self.http.get(API+'/'+path, params=params, headers=headers,
                                     allow_redirects=False) as resp:
                if resp.status == 401 and not refreshed:
                    self.auth['expires'] = 0
                    continue
                if resp.status == 429:
                    delay = 15 * 2**retries
                    retry = resp.headers.get('Retry-After', '')
                    if retry.isdigit():
                        delay = max(1, int(retry))
                    elif retry:
                        try:
                            delay = max(1, parsedate_to_datetime(retry).timestamp() - time.time())
                        except (ValueError, TypeError, OverflowError):
                            pass
                    self.next_request = time.monotonic() + delay
                    if retries >= 2:
                        raise RuntimeError('TIDAL HTTP 429')
                    retries += 1
                    LOG.warning('TIDAL rate limited. Retrying in %.1f seconds.', delay)
                    continue
                if resp.status != 200:
                    raise RuntimeError(f'TIDAL HTTP {resp.status}')
                return await resp.json(content_type=None)

    async def verify(self):
        if identifier((await self.get('users/me'))['data']) != self.owner:
            raise RuntimeError('Wrong TIDAL account. Check TIDAL_USER_ID and sign in again.')

    async def pages(self, path, **params):
        seen = set()
        while True:
            try:
                doc = await self.get(path, **params)
            except RuntimeError as exc:
                if str(exc) != 'TIDAL HTTP 400' or 'include' not in params:
                    raise
                if params['include'] == 'items.coverArt':
                    params['include'] = 'items'
                elif params['include'] == PORTRAITS:
                    params['include'] = TRACKS
                else:
                    del params['include']
                continue
            index = {(r['type'],str(r['id'])): r for r in doc.get('included', [])}
            for row in doc['data']:
                yield row, index
            next_page = cursor(doc)
            if not next_page:
                return
            if next_page in seen:
                raise ValueError('Repeated cursor')
            seen.add(next_page)
            params['page[cursor]'] = next_page

    async def tracks(self, resource, depth=0, mixes=None, portraits=False):
        if depth > 2:
            raise ValueError('Nested collection')
        result = []
        path = resource+'/relationships/items'
        include = (PORTRAITS if portraits else TRACKS) if resource.startswith('playlists/') else 'items.coverArt'
        async for row, index in self.pages(path, include=include):
            tid = identifier(row)
            kind = row['type']
            if kind == 'videos':
                continue
            if kind in ('playlists','mixes'):
                missing_before = self.missing
                mix = index.get((kind,tid), row)
                cover = artwork(mix, index)
                tracks = await self.tracks(kind+'/'+tid, depth+1, portraits=not cover and resource == 'userDailyMixes/me')
                if mixes is not None:
                    attrs = mix.get('attributes', {})
                    mixes[tid] = (attrs, tracks, self.missing > missing_before, cover)
                result.extend(tracks)
                continue
            if kind != 'tracks' or not tid.isdigit():
                raise ValueError('Unsupported mix item')
            try:
                item = metadata(index[(kind,tid)], index)
            except KeyError:
                if tid not in self.info:
                    try:
                        doc = await self.catalog.fetch(self.catalog.hifi+'/info/', {'id':tid})
                    except RuntimeError as exc:
                        if str(exc) != 'HTTP 404':
                            raise
                        self.missing += 1
                        continue
                    item = doc['data']
                    if str(item['id']) != tid:
                        raise ValueError('Track mismatch')
                    self.info[tid] = item
                item = self.info[tid]
            if portraits:
                artist = item.get('artist') or {}
                profile = index.get(('artists', str(artist.get('id'))), {})
                picture = artwork(profile, index, 'profileArt')
                if not picture and re.fullmatch(r'[0-9a-fA-F-]{36}', artist.get('picture') or ''):
                    picture = CDN+'images/'+artist['picture'].replace('-', '/')+'/750x750.jpg'
                if picture:
                    item = dict(item, portrait=picture)
            result.append(item)
        return result

    async def build(self, key, name, resource, revision=None, mixes=None):
        old = self.catalog.lists.get(key, {})
        if revision and old.get('changed') == revision and old.get('name') == 'TIDAL · '+name:
            return old
        self.missing = 0
        tracks = await self.tracks(resource, mixes=mixes)
        if self.missing:
            LOG.warning('Skipping %d unavailable tracks (HiFi HTTP 404).', self.missing)
            if old and not tracks:
                return old
            # Retry missing metadata next sync even if TIDAL's revision is unchanged.
            revision = None
        return self.playlist(key, name, tracks, revision)

    def playlist(self, key, name, tracks, revision=None):
        old = self.catalog.lists.get(key, {})
        entries = [self.song(item, i) for i,item in enumerate(tracks,1)]
        now = datetime.now(timezone.utc).isoformat(timespec='seconds').replace('+00:00','Z')
        changed = revision or (old['changed'] if old.get('entry') == entries else now)
        pl = dict(id=key, name='TIDAL · '+name, public=False, owner='TIDAL',
                  created=old.get('created', now), changed=changed, entry=entries,
                  songCount=len(entries), duration=sum(s['duration'] for s in entries))
        return pl

    async def sync(self, source):
        complete = True
        prefix = PREFIX+source+'-'
        new = {}
        if source == 'owned':
            async for row,index in self.pages('playlists', include='coverArt', **{'filter[owners.id]':'me'}):
                pid, attrs = identifier(row), row['attributes']
                key = prefix+pid
                try:
                    pl = await self.build(key, attrs['name'], 'playlists/'+pid, attrs.get('lastModifiedAt'))
                    new[key] = with_details(pl, artwork(row, index), attrs.get('description'))
                except Exception as exc:
                    if str(exc).endswith('429'):
                        raise
                    LOG.warning('TIDAL owned playlist failed (%s). Keeping prior copy.', error(exc))
                    complete = False
                    if key in self.catalog.lists:
                        new[key] = self.catalog.lists[key]
                    continue
                # Publish completed playlists without waiting for the entire library.
                self.catalog.lists[key] = new[key]
        else:
            route, label = SOURCES[source]
            key = prefix+'me'
            mixes = {}
            playlist = await self.build(key, label, route+'/me', mixes=mixes)
            if playlist['entry']:
                cover = next((mix[3] for mix in mixes.values() if mix[3]), None)
                description = next(iter(mixes.values()))[0].get('description') if len(mixes) == 1 else None
                new[key] = with_details(playlist, cover or {'kind':source}, description)
            if source == 'daily':
                for position, (tid, (attrs, tracks, missing, cover)) in enumerate(mixes.items(), 1):
                    key = prefix+'mix-'+tid
                    if tracks:
                        name = attrs.get('name') or f'My Mix {position}'
                        if not cover:
                            match = re.search(r'\bMix\s*(\d{1,2})\b', name, re.I)
                            number = int(match[1]) if match else position
                            photos = dict.fromkeys(t['portrait'] for t in tracks if t.get('portrait'))
                            cover = {'kind':'mix', 'number':number, 'photos':list(photos)[:4]}
                        new[key] = with_details(self.playlist(key, name, tracks), cover, attrs.get('description'))
                    elif missing and key in self.catalog.lists:
                        new[key] = self.catalog.lists[key]
        lists = self.catalog.lists
        for key in list(lists):
            if key.startswith(prefix) and key not in new:
                del lists[key]
        lists.update(new)
        LOG.info('TIDAL %s ready. %d playlists, %d songs.', source, len(new),
                 sum(p['songCount'] for p in new.values()))
        return complete

    def restore(self):
        self.auth = json.loads(self.file.read_text())
        if self.auth['identity'] != self.identity:
            raise RuntimeError('Account configuration changed. Link TIDAL again.')
        if self.cache.exists():
            data = json.loads(self.cache.read_text())
            if data['identity'] == self.identity:
                self.catalog.lists.update({k:v for k,v in data['lists'].items()
                    if any(k.startswith(PREFIX+s+'-') for s in self.sources)})

    async def run(self):
        async with ClientSession(timeout=ClientTimeout(total=30), cookie_jar=DummyCookieJar()) as self.http:
            self.catalog.http = self.http
            while True:
                self.status = 'refreshing'
                try:
                    if not self.auth or self.auth.get('identity') != self.identity:
                        self.restore()
                    await self.verify()
                    self.info.clear()
                    complete = True
                    for source in self.sources:
                        try:
                            if not await self.sync(source):
                                complete = False
                        except Exception as e:
                            complete = False
                            LOG.warning('TIDAL %s failed (%s). Keeping prior lists.', source, error(e))
                            if str(e).endswith('429'):
                                break
                    save(self.cache, dict(identity=self.identity, lists={
                        k:v for k,v in self.catalog.lists.items() if k.startswith(PREFIX)}))
                    self.status = 'ok' if complete else 'incomplete'
                except Exception as e:
                    self.status = 'failed'
                    LOG.warning('TIDAL unavailable (%s). Check account linking.', error(e))
                await asyncio.sleep(1800)


def error(e):
    return str(e) if type(e) is RuntimeError else type(e).__name__


async def link():
    client, owner = os.environ['TIDAL_CLIENT_ID'], os.environ['TIDAL_USER_ID']
    if not client or not owner.isdigit():
        raise RuntimeError('Set TIDAL_CLIENT_ID and numeric TIDAL_USER_ID first.')
    t = Tidal(None, None, client, owner, [])
    verifier, state = secrets.token_urlsafe(64), secrets.token_urlsafe(32)
    challenge = base64.urlsafe_b64encode(hashlib.sha256(verifier.encode()).digest()).decode().rstrip('=')
    scopes = 'user.read playlists.read'
    if any(s in os.getenv('TIDAL_SOURCES','daily').split(',') for s in SOURCES):
        scopes += ' recommendations.read'
    print('Sign in with your main account in a private browser window.\nhttps://login.tidal.com/authorize?'+
          urlencode(dict(response_type='code', client_id=client, redirect_uri=REDIRECT, state=state,
                         code_challenge=challenge, code_challenge_method='S256', scope=scopes)))
    code = callback(getpass.getpass('Paste full redirected URL here (hidden, connection error expected): ').strip(), state)
    async with ClientSession(timeout=ClientTimeout(total=30), cookie_jar=DummyCookieJar()) as t.http:
        await t.exchange(grant_type='authorization_code', code=code, redirect_uri=REDIRECT, code_verifier=verifier)
        await t.verify()
        save(t.file, t.auth)
        print('Main TIDAL account verified and linked.')


if __name__ == '__main__':
    try:
        asyncio.run(link())
    except Exception as exc:
        raise SystemExit('Link failed: '+error(exc)) from None
