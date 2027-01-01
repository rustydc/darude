// The platform serves this script without grain credentials. Only cache the
// fixed application shell, never the note, avatars, handoffs or API replies.
const shell = 'jot-shell-v1'
const root = self.registration.scope
const assets = ['', 'jot.js','offline.js','jot.css','icon.svg','inter.woff2','market.svg','pencil.svg']
  .map(path => root+path)

async function prepare() {
  const cache = await caches.open(shell)
  await cache.addAll(assets.map(url => new Request(url,{credentials:'same-origin',redirect:'error'})))
}

self.addEventListener('install',event=>event.waitUntil(prepare().then(()=>self.skipWaiting())))

// Registering again in a still-controlled tab can reuse an unregistered
// worker without another install event. Repair a removed or evicted shell.
self.addEventListener('message',event=>{
  if (event.data!=='prepare' || !event.ports.length) return
  event.waitUntil((async () => {
    const cache = await caches.open(shell)
    if (!(await cache.match(root))) await prepare()
  })().then(()=>event.ports[0].postMessage(true),()=>event.ports[0].postMessage(false)))
})

self.addEventListener('activate', event => event.waitUntil((async () => {
  for (const name of await caches.keys()) {
    if (name.startsWith('jot-shell-') && name!==shell) await caches.delete(name)
  }
  await self.clients.claim()
})()))

self.addEventListener('fetch', event => {
  const req = event.request
  if (req.method!=='GET') return
  const url = req.url===root+'index.html' ? root : req.url
  if (!assets.includes(url)) return
  event.respondWith((async () => {
    // A phone can stay associated with a network that has no internet.
    // Bound that wait for cached assets without timing out uncached visits.
    const cached = await caches.match(url,{cacheName:shell})
    const controller = new AbortController()
    const timer = cached && setTimeout(()=>controller.abort(),3500)
    let response
    try { response = await fetch(req,{signal:controller.signal}) }
    catch { return cached || Response.error() }
    finally { clearTimeout(timer) }
    if (response.status>=500 && cached) return cached
    // On a login handoff or denied navigation Jot itself won't run. Block
    // cold offline launches until an authenticated navigation succeeds.
    if (url===root && req.mode==='navigate' && await caches.has(shell)) {
      const cache = await caches.open(shell)
      if (response.type==='opaqueredirect' || [401,403,404].includes(response.status)) {
        await cache.delete(root)
      } else if (response.ok && !response.redirected && !cached) {
        await cache.put(root,response.clone()).catch(()=>{})
      }
    }
    return response
  })())
})
