'use strict'
// Only the public UI lives in Cache Storage. IndexedDB stores the opt-in
// account-scoped snapshots and outbox. API requests always go to the server.
const shell = 'relay-shell-v14'
const files = ['./','./relay.css','./art.js','./device.js','./relay.js','./sidebar.js','./links.js','./emoji.js','./calls.js','./welcome.svg',
  './icon.svg','./inter.woff2','./manifest.webmanifest','./icon-192.png','./icon-512.png']
self.addEventListener('install',event=>event.waitUntil((async()=>{
  const cache=await caches.open(shell)
  await cache.addAll(files.map(path=>new Request(path,{credentials:'same-origin',redirect:'error'})))
  await self.skipWaiting()
})()))
self.addEventListener('activate',event=>event.waitUntil((async()=>{
  for (const key of await caches.keys()) {
    if (key.startsWith('relay-shell-') && key!==shell) await caches.delete(key)
  }
  await self.clients.claim()
})()))
self.addEventListener('fetch',event=>{
  const req=event.request
  if (req.method!=='GET') return
  const href=new URL(req.url)
  const path=new URL(href.pathname,href.origin).href
  const root=self.registration.scope
  const asset=path===root+'index.html'?root:path
  if (!files.some(file=>new URL(file,root).href===asset)) return
  event.respondWith(fetch(req).catch(async()=>{
    const cache=await caches.open(shell)
    return (await cache.match(asset))||Response.error()
  }))
})
self.addEventListener('push',event=>{
  const p=event.data?.json()
  if (!p?.title) return
  const room=Number(p.room)||1
  const thread=Number(p.parent)||0
  event.waitUntil(self.registration.showNotification(p.title,{
    body:p.body,tag:p.tag,icon:'./icon-192.png',data:{hash:`#room/${room}${thread?'/'+thread:''}`}
  }))
})
self.addEventListener('notificationclick',event=>{
  event.notification.close()
  const url=self.registration.scope+event.notification.data.hash
  event.waitUntil((async()=>{
    const windows=await self.clients.matchAll({type:'window',includeUncontrolled:true})
    const win=windows.find(w=>w.url.startsWith(self.registration.scope))
    if (!win) return self.clients.openWindow(url)
    await win.focus()
    win.postMessage({open:event.notification.data.hash})
  })())
})
