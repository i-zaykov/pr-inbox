import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import test from 'node:test'
import vm from 'node:vm'

const html = readFileSync(new URL('../public/index.html', import.meta.url), 'utf8')
const fn = name => html.match(new RegExp(`(?:async )?function ${name}\\([^]*?\\n\\}`))[0]

// `answers`: the server's replies to GET /api/release, by repo, in order; a function reply is awaited.
function setup(answers) {
  const S = { releasing: {}, plans: { 'o/api': {}, 'o/web': {} }, busy: {}, picked: new Set() }
  const requests = []
  const toasts = []
  const notices = []
  const releases = { innerHTML: '' }
  const context = vm.createContext({
    S, esc: String, icon: () => '', repoName: repo => repo.split('/')[1], keyOf: pr => `${pr.repo}#${pr.number}`,
    $: sel => sel === '#releases' ? releases : null,
    setTimeout: resolve => resolve(),
    renderBoard() {}, loadPlans() {}, closeDialog() {}, releasable: () => true,
    toast: (text, isErr = false) => toasts.push({ text, isErr }),
    api: async (path, body) => {
      requests.push(body ? `POST ${path} ${body.repo}` : `GET ${path}`)
      if (body) return { ok: true }
      const repo = decodeURIComponent(path.split('repo=')[1])
      const next = answers[repo].shift()
      notices.push(releases.innerHTML)
      return typeof next === 'function' ? next() : next
    },
  })
  vm.runInContext(['releaseRepo', 'followRelease', 'renderReleases', 'ship'].map(fn).join('\n'), context)
  return { S, context, requests, toasts, notices, releases }
}

test('a release says which commit it waits on, and a refusal stays up until dismissed', async () => {
  const refusal = "main's checks failed on b7d5c41: Tests + typecheck. Nothing was released"
  const app = setup({ 'o/api': [
    { state: 'running', note: "Waiting for main's checks on b7d5c41, 5 running" },
    { state: 'running', note: "Waiting for main's checks on b7d5c41, 1 running" },
    { state: 'failed', error: refusal },
  ] })
  await app.context.releaseRepo('o/api')
  assert.equal(app.requests[0], 'POST /api/release o/api')
  assert.match(app.notices[1], /Releasing api.*Waiting for main's checks on b7d5c41, 5 running/)
  assert.match(app.notices[2], /1 running/)
  assert.deepEqual(app.toasts, [{ text: `Releasing api failed: ${refusal}`, isErr: true }])
  assert.match(app.releases.innerHTML, /api was not released.*Tests \+ typecheck/)
  assert.match(app.releases.innerHTML, /data-act="release-dismiss" data-repo="o\/api"/)
})

test('a release that went through clears its notice and offers the release', async () => {
  const app = setup({ 'o/api': [
    { state: 'running', note: "Waiting for main's checks on 68baf5b, 2 running" },
    { state: 'done', message: 'Released api v1.6.90', link: 'https://github.com/o/api/releases/tag/v1.6.90' },
  ] })
  await app.context.releaseRepo('o/api')
  assert.deepEqual(app.toasts, [{ text: 'Released api v1.6.90', isErr: false }])
  assert.equal(app.releases.innerHTML, '')
  assert.deepEqual({ ...app.S.releasing }, {})
})

test('a page reloaded mid-release follows the running release instead of starting another', async () => {
  const app = setup({ 'o/api': [{ state: 'done', message: 'Released api v1.6.90', link: null }] })
  await app.context.releaseRepo('o/api', "Waiting for main's checks on 68baf5b, 2 running")
  assert.ok(!app.requests.some(r => r.startsWith('POST')), 'nothing posted')
  assert.deepEqual(app.toasts, [{ text: 'Released api v1.6.90', isErr: false }])
})

test("one repo's wait for checks does not hold back the next repo's merges", async () => {
  let finish
  const waiting = new Promise(resolve => { finish = resolve })
  const app = setup({ 'o/api': [() => waiting], 'o/web': [{ state: 'done', message: 'Released web v2.0.1' }] })
  const merged = []
  app.context.ghEach = async (verb, prs) => { merged.push(prs[0].repo); return prs }
  app.context.shipSet = () => ({ prs: [{ repo: 'o/api', number: 1 }, { repo: 'o/web', number: 2 }], forced: [], repos: ['o/api', 'o/web'] })
  const shipped = app.context.ship({ release: true })
  await new Promise(resolve => setImmediate(resolve))
  assert.deepEqual(merged, ['o/api', 'o/web'])
  assert.ok(app.S.releasing['o/api'], 'api still waits for its checks')
  finish({ state: 'done', message: 'Released api v1.6.90' })
  await shipped
  assert.deepEqual(app.toasts.map(t => t.text).sort(), ['Released api v1.6.90', 'Released web v2.0.1'])
})
