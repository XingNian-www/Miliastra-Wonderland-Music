import assert from 'node:assert/strict'
import { after, before, test } from 'node:test'
import { fileURLToPath } from 'node:url'

let createSSRApp, renderToString, vite, page, store, missingDeps = false
before(async () => {
  try {
    ;({ createSSRApp } = await import('vue'))
    ;({ renderToString } = await import('vue/server-renderer'))
    const { createServer } = await import('vite')
    globalThis.document = { cookie: '' }
    // Use the real SFC compiler without opening a port or starting the page's pollers.
    vite = await createServer({
      root: fileURLToPath(new URL('../../', import.meta.url)),
      server: { middlewareMode: true, ws: false, watch: null },
      appType: 'custom',
    })
    const pageModule = await vite.ssrLoadModule('/src/pages/PlaybackPage.vue')
    page = pageModule.default
    store = await vite.ssrLoadModule('/src/store.js')
  } catch (err) {
    if (err?.code === 'ERR_MODULE_NOT_FOUND') {
      missingDeps = true
      return
    }
    throw err
  }
})
after(async () => {
  clearTimeout(store?.toast._timer)
  await vite?.close()
  delete globalThis.document
})

async function withPage(check) {
  await renderToString(createSSRApp({
    async setup() {
      await check(page.setup({}, { expose() {} }))
      return () => null
    },
  }))
}

test('ordinary song request covers both legacy endpoints without changing AI requests', async (t) => {
  if (missingDeps) return t.skip('需要 node_modules（vue/vite）')
  const calls = []
  t.mock.method(globalThis, 'fetch', async (path, { method }) => {
    calls.push([method, path])
    return Response.json({ message: '请求已提交' })
  })

  await withPage(async (panel) => {
    panel.keyword.value = '占位 & 曲目'
    await panel.requestSong(false)
    panel.source.value = 'netease'
    await panel.requestSong(false)
    await panel.requestSong(true)
    assert.equal(panel.requestFeedback.value, '请求已提交')
  })
  const keyword = new URLSearchParams({ keyword: '占位 & 曲目' })
  assert.deepEqual(calls, [
    ['POST', `/searchPlay?${keyword}`],
    ['POST', `/searchSource?${keyword}&source=netease`],
    ['POST', `/ai/search?${keyword}&source=netease`],
  ])
})

test('identical request failures still replace the local loading message', async (t) => {
  if (missingDeps) return t.skip('需要 node_modules（vue/vite）')
  t.mock.method(globalThis, 'fetch', async () => Response.json({ message: '测试错误' }, { status: 503 }))
  await withPage(async (panel) => {
    panel.keyword.value = '占位曲目'
    for (let i = 0; i < 2; i += 1) {
      const pending = panel.requestSong(false)
      assert.equal(panel.requestFeedback.value, '点歌中…')
      await pending
      assert.equal(panel.requestFeedback.value, '错误：测试错误')
      assert.equal(panel.busy.value, false)
    }
  })
})

test('late candidate lookup cannot replace current results or unlock another lookup', async (t) => {
  if (missingDeps) return t.skip('需要 node_modules（vue/vite）')
  const calls = []
  t.mock.method(globalThis, 'fetch', (path) => new Promise((resolve) => calls.push({ path, resolve })))

  await withPage(async (panel) => {
    panel.keyword.value = '旧查询占位'
    const composing = { isComposing: true, preventDefault: () => assert.fail('IME enter was canceled') }
    panel.onSearchEnter(composing)
    panel.onSearchEnter({ ...composing, isComposing: false, keyCode: 229 })
    assert.equal(calls.length, 0)

    let prevented = false
    const enter = { preventDefault: () => { prevented = true } }
    const oldLookup = panel.onSearchEnter(enter)
    assert.equal(prevented, true)
    panel.onSearchEnter({ ...enter, repeat: true })
    assert.equal(calls.length, 1)
    assert.match(calls[0].path, /^\/search\/candidates\?/)
    panel.keyword.value = '新查询占位'
    const newLookup = panel.searchCandidates()
    assert.equal(calls.length, 2)
    calls[0].resolve(Response.json([{ text: '旧候选占位' }]))
    await oldLookup
    assert.deepEqual(panel.candidates.value, [])
    assert.equal(panel.searching.value, true)
    const duplicate = panel.searchCandidates()
    assert.equal(calls.length, 2)
    await duplicate
    calls[1].resolve(Response.json([{ text: '新候选占位' }]))
    await newLookup
    assert.deepEqual(panel.candidates.value, [{ text: '新候选占位' }])
    assert.equal(panel.searching.value, false)
  })
})

test('seeking sends duration-scaled seconds, not the slider ticks', async (t) => {
  if (missingDeps) return t.skip('需要 node_modules（vue/vite）')
  const calls = []
  store.state.player = { duration: 200, progress: 50 }
  t.mock.method(globalThis, 'fetch', async (path, { method }) => {
    if (path === '/status') return Response.json({ duration: 200, progress: 100 })
    if (path === '/health') return new Response('OK')
    if (path !== '/monitor') calls.push([method, path])
    return Response.json({ ok: true })
  })

  await withPage(async (panel) => {
    assert.equal(panel.seekTicks.value, 250)
    panel.seekTicks.value = 500
    await panel.seek()
    assert.equal(panel.seekTicks.value, 500)
  })
  assert.deepEqual(calls, [['POST', '/playback/seek?position=100.0']])
})

test('playback history and leaderboard render structured items, fallbacks, and empty states', async (t) => {
  if (missingDeps) return t.skip('需要 node_modules（vue/vite）')
  const renderPageWith = async (setupData) => {
    let vm
    const html = await renderToString(createSSRApp({
      ...page,
      async setup(props, ctx) {
        vm = page.setup(props, ctx)
        await setupData(vm)
        return vm
      },
    }))
    return { html, vm }
  }

  // 1. 空状态
  const empty = await renderPageWith(() => {})
  assert.match(empty.html, /playback-history-panel[\s\S]*暂无播放历史/)
  assert.match(empty.html, /playback-leaderboard-panel[\s\S]*该时间范围内暂无成功点歌记录/)

  // 2. 真实结构：长英文标题、空白字段回退、缓存/失败状态、长用户名点歌榜
  t.mock.method(globalThis, 'fetch', async (path) => {
    if (path === '/playback/insights') {
      return Response.json({
        cache: null,
        history: [
          {
            keyword: 'placeholder-long-key',
            source: 'qqmusic',
            title: 'SuperLongUnbrokenEnglishTitleWithoutSpaces_2026Remix',
            artist: 'DemoArtist',
            requester: 'PlaceholderLongUserNameWithoutSpaces_001',
            startedAtMs: 1795000000000,
            cached: true,
            playCount: 4,
            requestedPlayCount: 3,
            poolPlayCount: 1,
            cacheHitCount: 3,
            failureCount: 0,
          },
          {
            keyword: '  占位回退关键词  ',
            source: 'netease',
            title: '   ',
            artist: '',
            requester: '',
            startedAtMs: 0,
            cached: false,
            playCount: 1,
            requestedPlayCount: 0,
            poolPlayCount: 1,
            cacheHitCount: 0,
            failureCount: 2,
          },
        ],
      })
    }
    if (path.startsWith('/playback/leaderboard')) {
      return Response.json({
        entries: [
          { requester: 'VeryLongUnbrokenLeaderboardRequesterName_Placeholder', count: 12, lastRequestedAtMs: 1795000000000 },
          { requester: '', count: 3, lastRequestedAtMs: 0 },
        ],
      })
    }
    return Response.json({})
  })

  const filled = await renderPageWith(async (vm) => {
    await vm.loadInsights()
    await vm.loadLeaderboard()
  })

  assert.match(filled.html, /SuperLongUnbrokenEnglishTitleWithoutSpaces_2026Remix - DemoArtist/)
  assert.match(filled.html, /占位回退关键词/)
  assert.match(filled.html, /class="[^"]*\bis-ok\b[^"]*\bplayback-mac-tag\b[^"]*"[^>]*>已缓存</)
  assert.match(filled.html, /playback-mac-stat[^>]*>播放 4</)
  assert.match(filled.html, /playback-mac-stat[^>]*>点歌 3 \/ 池 1</)
  assert.match(filled.html, /playback-mac-stat[^>]*>命中 3</)
  assert.match(filled.html, /class="[^"]*\bis-err\b[^"]*\bplayback-mac-stat\b[^"]*"[^>]*>失败 2</)
  assert.match(filled.html, /playback-mac-requester[^>]*>点歌人 PlaceholderLongUserNameWithoutSpaces_001</)
  assert.match(filled.html, /playback-mac-log-head--rank[\s\S]*#1[\s\S]*VeryLongUnbrokenLeaderboardRequesterName_Placeholder[\s\S]*12 次/)
  assert.match(filled.html, /playback-mac-log-head--rank[\s\S]*#2[\s\S]*匿名[\s\S]*3 次/)
})
