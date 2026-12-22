"""Loopback-only tests. All three upstreams are simulated."""
import asyncio
import json
import tempfile
from pathlib import Path
from io import BytesIO
from PIL import Image
import unittest
from unittest.mock import patch
import tidal
from xml.etree import ElementTree as ET
from aiohttp import web
from aiohttp.test_utils import TestClient, TestServer

from library_mix import Catalog, JSPF, NS, PREFIX, amend, application, find_latest, match

KIND = 'weekly-exploration'
VID = PREFIX + KIND
PID = '11111111-2222-3333-4444-555555555555'
AUTH = {'u': 'listener', 't': 'testtoken', 's': 'salt', 'f': 'json', 'v': '1.16.1', 'c': 'demo'}
LOCAL = {'id': 'normal', 'name': 'My library', 'songCount': 3}
BASE = {'status': 'ok', 'version': '1.16.1', 'type': 'navidrome', 'playlists': {'playlist': [LOCAL]}}
RECORD = {'playlist': {'title': 'Weekly Exploration for mock', 'identifier': 'https://listenbrainz.org/playlist/' + PID,
          'date': '2026-12-14T00:00:00+00:00', 'extension': {JSPF: {'additional_metadata':
          {'algorithm_metadata': {'source_patch': KIND}}}}}}
SAMPLE = {'id': 134, 'title': 'Sea', 'artist': {'name': 'Sun', 'id': 7},
          'album': {'title': 'Ocean', 'id': 47}, 'duration': 180, 'streamReady': True}


class BasicTests(unittest.TestCase):
    def test_discovery_order_and_source(self):
        old = {'playlist': {**RECORD['playlist'], 'date': '2023-02-02T00:00:00Z',
                            'identifier': '55555555-aaaa-bbbb-cccc-666666666666'}}
        for rows in [[old, RECORD], [RECORD, old]]:
            self.assertEqual(find_latest(rows, KIND)[1], PID)
            self.assertIsNone(find_latest(rows, 'daily-jams'))

    def test_strict_matching(self):
        origin = {'title': 'Sea', 'creator': 'SUN', 'duration': 180000, 'album': 'Ocean'}
        self.assertEqual(match(origin, [SAMPLE]), SAMPLE)
        for edit in [{'version':'Live'}, {'allowStreaming':False}, {'streamReady':False},
                     {'duration':200}, {'artist':{'name':'Covers'}}, {'title':'Sea (remix)'}]:
            self.assertIsNone(match(origin, [{**SAMPLE, **edit}]))
        other = {**SAMPLE, 'id': 222, 'album': {'title': 'Hits'}}
        self.assertEqual(match(origin, [other, SAMPLE])['id'], 134)

    def test_empty_playlists(self):
        data = b'{"subsonic-response":{"status":"ok","playlists":{}}}'
        response = amend(data, {VID: {'id':VID, 'entry':[]}}, None)
        self.assertEqual(json.loads(response)['subsonic-response']['playlists']['playlist'], [{'id':VID}])


class Integration(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.requests = []
        self.error = False
        self.leaks = []
        self.challenge = False
        self.auth_headers = []
        async def upstream(request):
            params = {**request.query, **await request.post()}
            path = request.path.removesuffix('.view')
            self.auth_headers.append((path, request.headers.get('Authorization')))
            self.requests.append((path, params, request.headers.get('Range')))
            if not path.startswith('/rest/') and ('t' in params or 'Authorization' in request.headers or 'Cookie' in request.headers):
                self.leaks.append(path)
            if path == '/1/user/example/playlists/createdfor':
                if self.challenge:
                    return web.Response(text='<title>Verifying your browser</title>', content_type='text/html')
                return web.json_response({'playlists': [RECORD], 'playlist_count': 1})
            if path == '/1/playlist/' + PID:
                return web.json_response({'playlist': {'track': [
                    {'title':'Sea','creator':'Sun','duration':180000},
                    {'title':'Absent','creator':'Earth'}, {'title':'Day','creator':'Rain'}]}})
            if path == '/search/':
                if self.error:
                    return web.Response(status=429)
                results = {'Sun Sea': [SAMPLE], 'Rain Day': [{**SAMPLE, 'artist': {'name':'Rain'},
                           'id': 999, 'title': 'Day'}]}
                return web.json_response({'version':'2.6','data': {'items': results.get(params['s'], [])}})
            if path == '/image.jpg':
                return web.Response(body=b'cover', content_type='image/jpeg')
            if path == '/portrait.jpg':
                photo = BytesIO()
                Image.new('RGB', (80,100), 'white').save(photo, 'JPEG')
                return web.Response(body=photo.getvalue(), content_type='image/jpeg')
            if path == '/rest/getPlaylists':
                if params.get('t') != AUTH['t']:
                    return web.json_response({'subsonic-response': {'status':'failed','error':{'code':40}}})
                if params.get('f') == 'xml':
                    return web.Response(text=f'<subsonic-response xmlns="{NS}" status="ok"><playlists/></subsonic-response>',
                                        content_type='application/xml')
                return web.json_response({'subsonic-response':BASE})
            if path == '/rest/getPlaylist':
                return web.json_response({'subsonic-response': {'status':'ok', 'playlist':LOCAL}})
            if path == '/rest/stream':
                return web.Response(body=b'cde', status=206, headers={'Content-Range':'bytes 2-4/10',
                                     'Content-Type':'audio/flac'})
            return web.json_response({'echo':params})
        mock = web.Application()
        mock.router.add_route('*','/{rest:.*}',upstream)
        self.server = TestServer(mock)
        await self.server.start_server()
        addr = str(self.server.make_url('/')).rstrip('/')
        self.catalog = Catalog('example', addr, [KIND], lb=addr + '/1', pause=0)
        self.client = TestClient(TestServer(application(self.catalog, 'listener', addr, refresh=False)))
        await self.client.start_server()
        self.catalog.http = self.client.session

    async def asyncTearDown(self):
        await self.client.close()
        await self.server.close()

    async def test_authenticated_cache_and_outage(self):
        with tempfile.TemporaryDirectory() as folder:
            addr = self.catalog.hifi
            options = dict(lb=self.catalog.lb, pause=0, folder=Path(folder))
            first = Catalog('example', addr, [KIND], token='sample-token', **options)
            first.http = self.client.session
            first.lists['tidal-stream-owned-abc'] = LOCAL
            await first.refresh_once()
            self.assertEqual(first.status, 'ok')
            self.assertEqual([value for _, value in self.auth_headers],
                             ['Token sample-token'] * 2 + [None] * 3)
            snapshot = first.cache.read_text()
            self.assertNotIn('sample-token', snapshot)
            self.assertEqual(list(json.loads(snapshot)['lists']), [VID])
            for user, kinds in [('other', [KIND]), ('example', ['daily-jams'])]:
                other = Catalog(user, addr, kinds, **options)
                other.restore()
                self.assertFalse(other.lists)

            self.catalog.cache = first.cache
            self.catalog.restore()
            self.challenge = True
            with self.assertLogs('mixes', 'WARNING') as logs:
                await self.catalog.refresh_once()
            self.assertIn('Browser verification', logs.output[0])
            self.assertIsNone(self.auth_headers[-1][1])
            self.assertEqual(first.cache.read_text(), snapshot)
            health = await (await self.client.get('/healthz')).json()
            self.assertEqual(health['ready'], 1)
            self.assertEqual(health['listenbrainz']['ready'], 1)
            self.assertEqual(health['listenbrainz']['status'], 'failed')
            self.assertIn('Browser verification', health['listenbrainz']['error'])
            self.assertEqual(health['tidal'], {'ready': 0, 'status': 'disabled'})
            resp = await self.client.get('/rest/getPlaylist', params={**AUTH, 'id': VID})
            self.assertEqual((await resp.json())['subsonic-response']['playlist']['entry'], first.lists[VID]['entry'])

    async def test_playlist_art(self):
        vid = 'tidal-stream-owned-abc'
        with patch.object(tidal, 'CDN', str(self.server.make_url('/'))):
            pl = tidal.with_details(dict(LOCAL, id=vid, entry=[]), tidal.CDN+'image.jpg')
            self.catalog.lists[vid] = pl
            for fmt in ('json','xml'):
                resp = await self.client.get('/rest/getPlaylist', params={**AUTH,'id':vid,'f':fmt})
                text = await resp.text()
                self.assertIn(pl['coverArt'], text)
                self.assertNotIn('image.jpg', text)
            params = {**AUTH,'id':pl['coverArt']}
            resp = await self.client.get('/rest/getCoverArt', params={**params,'t':'bad'})
            self.assertEqual((await resp.json())['subsonic-response']['status'], 'failed')
            resp = await self.client.get('/rest/getCoverArt', params={**params,'u':'other'})
            self.assertEqual(resp.status, 404)
            self.assertFalse(any(path == '/image.jpg' for path,_,_ in self.requests))
            resp = await self.client.post('/rest/getCoverArt.view', data={**params,'f':'xml'},
                                          headers={'Cookie':'test=1','Authorization':'test'})
            self.assertEqual(await resp.read(), b'cover')
            self.assertEqual(resp.content_type, 'image/jpeg')
            self.assertEqual(self.requests[-1], ('/image.jpg', {}, None))
            navia = {**AUTH, 'id':'al-' + pl['coverArt'], 'size':'256'}
            resp = await self.client.get('/rest/getCoverArt', params={**navia, 't':'bad'})
            self.assertEqual((await resp.json())['subsonic-response']['status'], 'failed')
            resp = await self.client.get('/rest/getCoverArt', params={**navia, 'u':'other'})
            self.assertEqual(resp.status, 404)
            resp = await self.client.get('/rest/getCoverArt', params=navia)
            self.assertEqual(await resp.read(), b'cover')
            self.assertEqual(self.requests[-1], ('/image.jpg', {}, None))
            self.assertFalse(self.leaks)

    async def test_album_art_forwarding(self):
        album = 'ext-tidal-album-47'
        for key, expected in [(album, album), ('al-' + album, album), ('al-local', 'al-local')]:
            params = {**AUTH, 'id':key, 'size':'512'}
            for method, payload in [('GET', {'params':params}), ('POST', {'data':params})]:
                resp = await self.client.request(method, '/rest/getCoverArt.view', **payload)
                self.assertEqual((await resp.json())['echo'], {**params, 'id':expected})

    async def test_generated_covers(self):
        vid = 'tidal-stream-daily-mix-abc'
        with patch.object(tidal, 'CDN', str(self.server.make_url('/'))):
            mix = {'kind':'mix', 'number':4, 'photos':[tidal.CDN+'portrait.jpg', tidal.CDN+'image.jpg',
                                                     tidal.CDN+'missing.jpg']}
            for art in [mix, {'kind':'new-release'}, {'kind':'discovery'}, {'kind':'daily'}]:
                pl = tidal.with_details(dict(LOCAL, id=vid, entry=[]), art)
                self.catalog.lists[vid] = pl
                key = 'al-' + pl['coverArt'] if art == mix else pl['coverArt']
                resp = await self.client.get('/rest/getCoverArt', params={**AUTH,'id':key})
                self.assertEqual(resp.content_type, 'image/jpeg')
                with Image.open(BytesIO(await resp.read())) as image:
                    self.assertEqual(image.size, (1280,1280))
                    if art == mix:
                        self.assertGreater(min(image.getpixel((320,320))), 150)
                        self.assertLess(max(image.getpixel((960,320))), 120)
            self.assertFalse(self.leaks)

    async def test_private_playlist(self):
        vid = 'tidal-stream-owned-abc'
        self.catalog.lists[vid] = dict(LOCAL, id=vid, name='Private', entry=[])
        for user, status in [('listener',200), ('other',404)]:
            response = await self.client.get('/rest/getPlaylist',params={**AUTH,'u':user,'id':vid})
            self.assertEqual(response.status,status)
            if status == 200:
                self.assertEqual((await response.json())['subsonic-response']['playlist']['name'],'Private')
        for op in ['updatePlaylist','deletePlaylist','createPlaylist']:
            response = await self.client.post('/rest/'+op,data={**AUTH,'playlistId':vid})
            self.assertEqual(response.status,403)

    async def test_complete_cycle(self):
        await self.catalog.refresh()
        self.assertEqual([x[0] for x in self.requests], ['/1/user/example/playlists/createdfor',
                         '/1/playlist/' + PID, '/search/', '/search/', '/search/'])
        resp = await self.client.get('/rest/getPlaylists.view', params=AUTH)
        play = (await resp.json())['subsonic-response']['playlists']['playlist']
        self.assertEqual(play[1], LOCAL)
        self.assertEqual(play[0]['owner'], 'listener')
        self.assertNotIn('entry', play[0])
        self.assertEqual(play[0]['songCount'], 2)
        resp = await self.client.post('/rest/getPlaylist', data={**AUTH, 'id':VID})
        songs = (await resp.json())['subsonic-response']['playlist']['entry']
        self.assertEqual([s['id'] for s in songs], ['ext-tidal-song-134', 'ext-tidal-song-999'])
        self.assertEqual(self.requests[-1][0], '/rest/getPlaylists')
        self.assertEqual(self.leaks, [])
        self.assertFalse(any('stream' in path or 'updatePlaylist' in path for path,_,_ in self.requests))
        resp = await self.client.get('/rest/stream.view',params={**AUTH, 'id':songs[0]['id']},headers={'Range':'bytes=2-4'})
        self.assertEqual(resp.status,206)
        self.assertEqual(await resp.read(),b'cde')
        self.assertEqual(resp.headers['Content-Range'],'bytes 2-4/10')
        self.assertEqual(self.requests[-1][2], 'bytes=2-4')
        self.assertEqual(self.requests[-1][1]['id'], songs[0]['id'])

    async def test_auth_and_visibility(self):
        self.catalog.lists[VID] = {'id':VID, 'entry':[]}
        for path in ['getPlaylists', 'getPlaylist']:
            res = await self.client.get('/rest/' + path, params={**AUTH, 't':'wrong', **({'id':VID} if path=='getPlaylist' else {})})
            self.assertEqual((await res.json())['subsonic-response']['error']['code'], 40)
        res = await self.client.get('/rest/getPlaylists', params={**AUTH, 'u':'someone'})
        self.assertEqual((await res.json())['subsonic-response'],BASE)
        res = await self.client.get('/rest/getPlaylist.view',params={**AUTH,'u':'someone','id':VID})
        self.assertEqual(res.status,404)

    async def test_local_playlists_pass_through(self):
        res = await self.client.get('/rest/getPlaylist', params={**AUTH,'id':'normal'})
        self.assertEqual((await res.json())['subsonic-response']['playlist'], LOCAL)
        res = await self.client.post('/rest/updatePlaylist', data={**AUTH, 'playlistId':'normal','songIdToAdd':'34'})
        self.assertEqual((await res.json())['echo']['songIdToAdd'], '34')

    async def test_no_writes_to_virtual_playlist(self):
        for path in ['createPlaylist', 'updatePlaylist', 'deletePlaylist','star','download']:
            res = await self.client.post('/rest/' + path + '.view', data={**AUTH, 'playlistId':VID})
            self.assertEqual(res.status,403)
        self.assertEqual(self.requests, [])

    async def test_xml(self):
        self.catalog.lists[VID]={'id':VID, 'public':False, 'entry':[{'title':'Sun & Rain','isDir':False}]}
        res=await self.client.get('/rest/getPlaylists', params={**AUTH,'f':'xml'})
        self.assertEqual(ET.fromstring(await res.read()).find('.//{*}playlist').get('id'),VID)
        res=await self.client.get('/rest/getPlaylist.view', params={**AUTH,'f':'xml','id':VID})
        entry=ET.fromstring(await res.read()).find('.//{*}entry')
        self.assertEqual(entry.attrib, {'title':'Sun & Rain', 'isDir':'false'})

    async def test_refresh_failure_and_dedup(self):
        await self.catalog.refresh()
        old=self.catalog.lists[VID]
        await self.catalog.refresh()
        self.assertEqual(sum(p=='/search/' for p,_,_ in self.requests),3)
        self.catalog.last.clear()
        self.error = True
        with self.assertLogs('mixes', level='WARNING'):
            await self.catalog.refresh()
        self.assertIs(self.catalog.lists[VID], old)

    async def test_missing_virtual_playlist(self):
        response = await self.client.get('/rest/getPlaylist.view', params={**AUTH,'id':VID})
        self.assertEqual((await response.json())['subsonic-response']['error']['code'],70)


if __name__ == '__main__':
    unittest.main()
