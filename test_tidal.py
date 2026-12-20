import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import AsyncMock, patch
from aiohttp import web, ClientSession
from aiohttp.test_utils import TestServer
import tidal
from library_mix import Catalog, song
from test_library_mix import SAMPLE

ART = {'type':'artworks', 'id':'cover', 'attributes':{'mediaType':'IMAGE', 'files':[
    {'href':tidal.CDN+'small.jpg', 'meta':{'width':80}},
    {'href':tidal.CDN+'large.jpg', 'meta':{'width':640}}]}}
COVER = {'coverArt':{'data':[{'type':'artworks','id':'cover'}]}}

class TidalTests(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.cat = Catalog('lb','http://example.org',[])
        self.t = tidal.Tidal(self.cat, song, 'client','123',['owned',*tidal.SOURCES],Path(temp.name))
        self.cat.fetch = AsyncMock(return_value={'data':SAMPLE})
        self.track = {'type':'tracks','id':'134'}
        self.play = {'type':'playlists','id':'abc','attributes':{'name':'Home','lastModifiedAt':'2026-01-01T00:00:00Z'}}

    def test_callback(self):
        self.assertEqual(tidal.callback(tidal.REDIRECT+'?code=abc&state=test','test'),'abc')
        with self.assertRaises(ValueError):
            tidal.callback(tidal.REDIRECT+'?code=abc&state=wrong','test')

    async def test_reject_catalog(self):
        self.t.get = AsyncMock(return_value={'data':{'id':'456'}})
        with self.assertRaisesRegex(RuntimeError,'Wrong TIDAL'):
            await self.t.verify()

    async def test_owned_pages_and_repeated_tracks(self):
        self.t.get = AsyncMock(side_effect=[{'data':[self.play]},
            {'data':[self.track,{'type':'videos','id':'9'}],'links':{'next':'?page%5Bcursor%5D=n'}},
            {'data':[self.track]}])
        await self.t.sync('owned')
        self.t.get.assert_any_await('playlists',include='coverArt',**{'filter[owners.id]':'me'})
        self.assertEqual(self.t.get.await_args.kwargs['page[cursor]'],'n')
        pl = self.cat.lists['tidal-stream-owned-abc']
        self.assertEqual([s['id'] for s in pl['entry']],['ext-tidal-song-134']*2)
        self.cat.fetch.assert_awaited_once_with('http://example.org/info/',{'id':'134'})
        self.t.get = AsyncMock(side_effect=[{'data':[self.play]}])
        await self.t.sync('owned')
        self.assertEqual(self.t.get.await_count,1)
        self.t.get = AsyncMock(return_value={'data':[]})
        await self.t.sync('owned')
        self.assertFalse(self.cat.lists)

    async def test_owned_artwork_without_track_changes(self):
        attrs = dict(self.play['attributes'], description='Sunday mornings')
        page = {'data':[dict(self.play, attributes=attrs, relationships=COVER)], 'included':[ART]}
        self.t.get = AsyncMock(side_effect=[{'data':[self.play]}, {'data':[self.track]}, page, {'data':[self.play]}])
        key = 'tidal-stream-owned-abc'
        await self.t.sync('owned')
        self.assertEqual(self.cat.lists[key]['coverArt'], 'ext-tidal-album-47')
        await self.t.sync('owned')
        pl = self.cat.lists[key]
        self.assertEqual(pl['comment'], 'Sunday mornings')
        self.assertEqual(pl['_art'], tidal.CDN+'large.jpg')
        self.assertTrue(pl['coverArt'].startswith(tidal.ART_PREFIX))
        self.assertEqual(pl['entry'][0]['coverArt'], 'ext-tidal-album-47')
        await self.t.sync('owned')
        self.assertEqual(self.cat.lists[key]['coverArt'], 'ext-tidal-album-47')
        self.assertEqual(self.t.get.await_count, 4)
        self.assertEqual(self.cat.lists[key]['comment'], 'Sun')

    async def test_feed_descriptions(self):
        artists = ['Feint','Feint','Lindsey Stirling','Alan Walker','Sun']
        tracks = [dict(self.track, id=str(i)) for i in range(len(artists))]
        self.cat.fetch.side_effect = [dict(data=dict(SAMPLE,id=i,artist={'name':name}))
                                      for i,name in enumerate(artists)]
        self.t.get = AsyncMock(side_effect=[{'data':[self.play]}, {'data':tracks},
                                           {'data':tracks}, {'data':tracks}])
        for source in tidal.SOURCES:
            await self.t.sync(source)
        for key in ('daily-mix-abc','daily-me','new-release-me'):
            self.assertEqual(self.cat.lists[tidal.PREFIX+key]['comment'],
                             'Feint, Lindsey Stirling, Alan Walker and more')
        self.assertIn('new and familiar artists', self.cat.lists['tidal-stream-discovery-me']['comment'])

    async def test_missing_track_retried_without_losing_playlist(self):
        missing = dict(self.track, id='999')
        self.t.get = AsyncMock(side_effect=[{'data':[self.play]}, {'data':[missing,self.track]}]*2)
        self.cat.fetch.side_effect = [RuntimeError('HTTP 404'), {'data':SAMPLE}, {'data':dict(SAMPLE,id=999)}]
        await self.t.sync('owned')
        self.assertEqual(self.cat.lists['tidal-stream-owned-abc']['songCount'],1)
        await self.t.sync('owned')
        self.assertEqual(self.cat.lists['tidal-stream-owned-abc']['songCount'],2)

    async def test_owned_failure_isolated_and_rate_limit_preserves_progress(self):
        old = {'name':'old'}
        self.cat.lists['tidal-stream-owned-abc'] = old
        self.t.get = AsyncMock(side_effect=[{'data':[self.play,dict(self.play,id='b'),dict(self.play,id='c')]},
            RuntimeError('TIDAL HTTP 503'),{'data':[self.track]},RuntimeError('TIDAL HTTP 429')])
        with self.assertRaisesRegex(RuntimeError,'429'):
            await self.t.sync('owned')
        self.assertIs(self.cat.lists['tidal-stream-owned-abc'],old)
        self.assertEqual(self.cat.lists['tidal-stream-owned-b']['songCount'],1)

    async def test_rate_limit_retries_without_oauth_refresh(self):
        responses = [web.Response(status=429,headers={'Retry-After':'12'}),web.json_response({'data':[]})]
        async def playlists(req):
            return responses.pop(0)
        app = web.Application()
        app.router.add_get('/playlists',playlists)
        async with TestServer(app) as server, ClientSession() as http:
            self.t.http = http
            self.t.auth = dict(access='test',expires=float('inf'))
            with patch.object(tidal,'API',str(server.make_url('/')).rstrip('/')), patch('tidal.asyncio.sleep',new_callable=AsyncMock) as wait:
                self.assertEqual(await self.t.get('playlists'),{'data':[]})
                self.assertGreater(wait.await_args.args[0],11)

    async def test_daily_playlists_and_combined_feed(self):
        refs = [dict(type='playlists',id=str(i)) for i in range(1,9)]
        first = {'data':refs[:4], 'included':[dict(refs[0],attributes={'name':'My Mix 1 - Rock'},relationships=COVER),ART],
                 'links':{'next':'?page%5Bcursor%5D=more'}}
        pages = [{'data':[dict(self.track,id=r['id'])]} for r in refs]
        self.cat.fetch.side_effect = [dict(data=dict(SAMPLE,id=i)) for i in range(1,9)]
        self.t.get = AsyncMock(side_effect=[first,*pages[:4],{'data':refs[4:]},*pages[4:]])
        await self.t.sync('daily')
        self.assertEqual(self.t.get.await_count,10)
        lists = self.cat.lists
        self.assertEqual(len(lists),9)
        self.assertEqual(lists['tidal-stream-daily-mix-1']['_art'], tidal.CDN+'large.jpg')
        self.assertEqual(lists['tidal-stream-daily-me']['coverArt'], lists['tidal-stream-daily-mix-1']['coverArt'])
        self.assertEqual(lists['tidal-stream-daily-mix-2']['_art'], {'kind':'mix','number':2,'photos':[]})
        self.assertEqual(lists['tidal-stream-daily-mix-1']['name'],'TIDAL · My Mix 1 - Rock')
        self.assertEqual(lists['tidal-stream-daily-mix-8']['name'],'TIDAL · My Mix 8')
        ids = [f'ext-tidal-song-{i}' for i in range(1,9)]
        self.assertEqual([s['id'] for s in lists['tidal-stream-daily-me']['entry']],ids)
        for i,tid in enumerate(ids,1):
            self.assertEqual([s['id'] for s in lists[f'tidal-stream-daily-mix-{i}']['entry']],[tid])

        before = dict(lists)
        self.t.get = AsyncMock(side_effect=[first,pages[0],RuntimeError('TIDAL HTTP 503')])
        with self.assertRaises(RuntimeError):
            await self.t.sync('daily')
        self.assertEqual(lists,before)
        self.t.get = AsyncMock(side_effect=[{'data':refs[-1:]},pages[-1]])
        await self.t.sync('daily')
        self.assertEqual(set(lists),{'tidal-stream-daily-me','tidal-stream-daily-mix-8'})

    async def test_mix_name_survives_unsupported_artwork_include(self):
        self.t.get = AsyncMock(side_effect=[RuntimeError('TIDAL HTTP 400'),
            {'data':[self.play]}, {'data':[self.track]}])
        await self.t.sync('daily')
        self.assertEqual(self.t.get.await_args_list[1].kwargs, {'include':'items'})
        pl = self.cat.lists['tidal-stream-daily-mix-abc']
        self.assertEqual(pl['name'], 'TIDAL · Home')
        self.assertEqual(pl['_art'], {'kind':'mix','number':1,'photos':[]})

    async def test_mix_portraits(self):
        mix = dict(self.play, attributes={'name':'My Mix 5 - Rock','description':'Rock favorites'})
        artist = dict(type='artists', id='7', attributes={'name':'Sun'},
                      relationships={'profileArt':COVER['coverArt']})
        row = dict(self.track, attributes={'title':'Sea'}, relationships={'artists':{'data':[artist]}})
        self.t.get = AsyncMock(side_effect=[{'data':[mix]},
            {'data':[self.track,self.track], 'included':[row,artist,ART]}])
        await self.t.sync('daily')
        self.assertEqual(self.t.get.await_args.kwargs['include'], tidal.PORTRAITS)
        self.assertEqual(self.cat.lists['tidal-stream-daily-mix-abc']['comment'], 'Rock favorites')
        self.assertEqual(self.cat.lists['tidal-stream-daily-mix-abc']['_art'],
                         {'kind':'mix', 'number':5, 'photos':[tidal.CDN+'large.jpg']})

    async def test_mixes_and_interrupted_refresh(self):
        self.t.get = AsyncMock(return_value={'data':[self.track]})
        for key,(route,_) in tidal.SOURCES.items():
            await self.t.sync(key)
            self.assertEqual(self.t.get.await_args.args[0],route+'/me/relationships/items')
        self.assertEqual(len(self.cat.lists),3)
        before = dict(self.cat.lists)
        self.t.get = AsyncMock(side_effect=RuntimeError('TIDAL HTTP 503'))
        with self.assertRaises(RuntimeError):
            await self.t.sync('daily')
        self.assertEqual(self.cat.lists,before)

    async def test_included(self):
        artist = {'type':'artists','id':'7','attributes':{'name':'Sun'}}
        row = dict(self.track, attributes={'title':'Sea','duration':'PT3M5S'},
                   relationships={'artists':{'data':[artist]}})
        self.t.get = AsyncMock(return_value={'data':[self.track],'included':[row,artist]})
        await self.t.sync('discovery')
        self.assertEqual(next(iter(self.cat.lists.values()))['duration'],185)
        self.cat.fetch.assert_not_called()

    async def test_refresh_and_restore(self):
        async def token(req):
            data = await req.post()
            self.assertEqual(data['refresh_token'],'old')
            return web.json_response(dict(access_token='new',refresh_token='rotated',expires_in=3600))
        async def me(req):
            self.assertEqual(req.headers['Authorization'],'Bearer new')
            return web.json_response({'data':{'id':'123'}})
        app = web.Application()
        app.router.add_post('/token',token)
        app.router.add_get('/users/me',me)
        async with TestServer(app) as server, ClientSession() as http:
            self.t.http = http
            self.t.auth = dict(refresh='old',expires=0)
            with patch.object(tidal,'TOKEN',str(server.make_url('/token'))), patch.object(tidal,'API',str(server.make_url('/')).rstrip('/')):
                await self.t.verify()
        tidal.save(self.t.cache,dict(identity=self.t.identity,lists={'tidal-stream-daily-me':{'entry':[]}}))
        self.t.restore()
        self.assertEqual(self.t.auth['refresh'],'rotated')
        self.assertIn('tidal-stream-daily-me', self.cat.lists)
        self.t.identity[1]='456'
        with self.assertRaises(RuntimeError):
            self.t.restore()
