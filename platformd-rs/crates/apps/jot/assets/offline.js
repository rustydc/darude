// One opt-in copy on the grain's own origin. Commit the server snapshot,
// pending operations and temporary ID replacements in a single transaction.
// Each tab applies a delta to the latest copy, never its own stale queue.
export const available = window.top===window && ['/', '/index.html'].includes(location.pathname)
  && window.isSecureContext && 'serviceWorker' in navigator && 'indexedDB' in window
export const updates = available && 'BroadcastChannel' in window ? new BroadcastChannel('jot') : null
let db

function database() {
  if (!db) db = new Promise((resolve,reject) => {
    const open = indexedDB.open('jot-offline',1)
    open.onupgradeneeded = () => open.result.createObjectStore('copies')
    open.onsuccess = () => resolve(open.result)
    open.onerror = () => reject(open.error)
  })
  return db
}

async function transaction(change) {
  const databaseHandle = await database()
  return new Promise((resolve,reject) => {
    const tx = databaseHandle.transaction('copies',change?'readwrite':'readonly')
    const store = tx.objectStore('copies')
    const request = store.get('list')
    let result
    request.onsuccess = () => {
      const previous = request.result
      result = change ? change(previous) : previous
      if (!change || result===undefined) return
      if (result===null) store.clear()
      else store.put(result,'list')
    }
    tx.oncomplete = () => resolve(result)
    tx.onabort = () => reject(tx.error || new Error('Could not save on this device'))
  })
}

export function read() {
  return available ? transaction() : Promise.resolve()
}

export async function enable(snapshot) {
  if (!available) throw new Error('Open Jot directly in a browser that supports offline storage.')
  const registration = await navigator.serviceWorker.register('./worker.js',{scope:'./'})
  const channel = new MessageChannel()
  try {
    const ready = new Promise(resolve => {
      channel.port1.onmessage = event => resolve(event.data)
      // A new install pre-caches the shell. Check even if a previous
      // registration is still controlling the current document.
      navigator.serviceWorker.ready.then(()=>
        registration.active?.postMessage('prepare',[channel.port2]))
    })
    if (!await Promise.race([ready,new Promise(resolve=>setTimeout(()=>resolve(false),15000))])) {
      throw new Error('Could not install Jot.')
    }
  } finally { channel.port1.close() }
  const copy = await transaction(old => old || {
    ...snapshot, copyId:crypto.randomUUID(), queue:[], aliases:[]
  })
  updates?.postMessage('refresh')
  return copy
}

// An outstanding request from another tab cannot repopulate a cleared copy.
export async function remove(copyId,force=false) {
  const cleared = await transaction(old => {
    if (old?.copyId!==copyId || (!force && old.queue.length)) return
    return null
  })
  if (cleared!==null) return false
  updates?.postMessage('removed')
  const registration = await navigator.serviceWorker.getRegistration('./')
  if (registration?.active?.scriptURL===new URL('./worker.js',location.href).href) {
    await registration.unregister()
  }
  for (const key of await caches.keys()) {
    if (key.startsWith('jot-shell-')) await caches.delete(key)
  }
  return true
}

// A handoff redirect can mean the seven-day grain cookie expired. Keep
// pending work but require a successful identity check before restoring it.
export async function requireLogin(copyId) {
  const copy = await transaction(old => {
    if (old?.copyId!==copyId) return
    old.needsLogin = true
    return old
  })
  if (copy) updates?.postMessage('login')
}

export function remap(change,ids) {
  const value = Object.values(change)[0]
  if (value.id && ids.has(value.id)) value.id = ids.get(value.id)
  if (value.before && ids.has(value.before)) value.before = ids.get(value.before)
  if (value.parent && ids.has(value.parent)) value.parent = ids.get(value.parent)
  if (value.include) value.include = value.include.map(id => ids.get(id) || id)
}

export async function update(copyId,snapshot,{append,remove=[],aliases=[],failure,verified}={}) {
  const copy = await transaction(old => {
    if (old?.copyId!==copyId) return
    if (verified) old.needsLogin = false
    if (snapshot.note.revision>=old.note.revision) Object.assign(old,snapshot)
    if (remove.length) old.queue = old.queue.filter(task => !remove.includes(task.nonce))
    if (failure) {
      const task = old.queue.find(t=>t.nonce===failure.nonce)
      if (task) task.error = failure.error
    }
    if (aliases.length) {
      const ids = new Map(aliases)
      for (const task of old.queue) remap(task.change,ids)
      // A second tab can still be editing a row when its add is acknowledged.
      old.aliases = old.aliases.concat(aliases).slice(-2000)
    }
    if (append) {
      remap(append.change,new Map(old.aliases))
      old.queue.push(append)
    }
    return old
  })
  if (copy && (append || remove.length || failure)) updates?.postMessage('refresh')
  return copy
}
