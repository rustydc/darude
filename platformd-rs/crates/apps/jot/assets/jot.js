import * as offline from './offline.js'

const $ = (selector, root = document) => root.querySelector(selector)
const paths = {
  search: 'M20 20l-4.8-4.8 M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0',
  palette: 'M12 3a9 9 0 1 0 0 18c2 0 2-2 1.1-3.4s-.4-3.1 1.5-3.1H17c3 0 4-1.7 4-4C21 6.6 16.8 3 12 3ZM7 12h.6M10 7.8h.6M15 8h.6M17 11h.6',
  more: 'M5 12h.2m6.8 0h.2m6.8 0h.2',
  check: 'M5 12l4.5 4.5L19 7',
  down: 'M6 9l6 6 6-6',
  up: 'M12 19V5m-6 6 6-6 6 6',
  indent: 'M4 5h16M4 19h16M13 10h7M13 14h7M4 9l3 3-3 3',
  outdent: 'M4 5h16M4 19h16M13 10h7M13 14h7M7 9l-3 3 3 3',
  moveDown: 'M12 5v14m-6-6 6 6 6-6',
  section: 'M4 5h16M4 11h8M4 17h6m7-4v8m-4-4h8',
  plus: 'M5 12h14M12 5v14',
  x: 'M6 6l12 12M18 6 6 18',
  enter: 'M20 5v9H5l5-5m-5 5 5 5',
  note: 'M6 3h12a2 2 0 0 1 2 2v10l-6 6H6a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM14 21v-6h6M8 8h8m-8 4h4',
  grip: 'M9 5h.1M15 5h.1M9 12h.1M15 12h.1M9 19h.1M15 19h.1',
  cloud: 'M6 18.5a4.8 4.8 0 0 1-1-9.4A7 7 0 0 1 18.3 8 5.4 5.4 0 0 1 18 18.5M8 13l3 3 5-6',
  delete: 'M3 6h18M9 6V3h6v3M5 6l1 15h12l1-15M10 10v7m4-7v7',
  reset: 'M3 10a9 9 0 1 1 2 9M3 4v6h6',
  copy: 'M9 9h11v12H9zM5 16H3V3h11v2',
  download: 'M12 3v12m-5-5 5 5 5-5M4 16v5h16v-5',
  offline: 'M3 3l18 18M6 18a5 5 0 0 1-1-9M10 4a7 7 0 0 1 8 4 5 5 0 0 1 3 8m-5 2H6',
  view: 'M2 12Q12-4 22 12 12 28 2 12ZM15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0'
}

function icon(name) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg','svg')
  svg.setAttribute('viewBox','0 0 24 24')
  svg.setAttribute('aria-hidden','true')
  const path = document.createElementNS(svg.namespaceURI,'path')
  path.setAttribute('fill','none')
  path.setAttribute('stroke','currentColor')
  path.setAttribute('stroke-linecap','round')
  path.setAttribute('stroke-linejoin','round')
  path.setAttribute('stroke-width', ['grip','more'].includes(name) ? 3.6 : 1.85)
  path.setAttribute('d',paths[name])
  svg.append(path)
  return svg
}
function icons(root) {
  for (const el of root.querySelectorAll('[data-icon]')) el.append(icon(el.dataset.icon))
}
icons(document)
icons($('#item').content)
icons($('#group').content)
const sheet = $('#sheet'), title = $('#title'), body = $('#body')
const query = $('#query'), popup = $('#popup'), dialog = $('dialog')
const groups = new Map(), completed = new Map()
const rows = new Map(), drafts = new Map(), queue = []
let base, note, me, editable, people = [], online = false, locked = false
let busy = false, drag, poll, anchor, toastTimer, collapsed = false, searching = false
const collapseKey = () => 'jot:collapsed:'+location.pathname+':'+me

function element(tag, text, cls) {
  const el = document.createElement(tag)
  if (text) el.textContent = text
  if (cls) el.className = cls
  return el
}
function button(text, action, symbol, cls) {
  const el = element('button',text,cls)
  el.type = 'button'
  if (symbol) el.prepend(icon(symbol))
  el.onclick = action
  return el
}
function toast(message, undo) {
  const bar = $('#toast')
  clearTimeout(toastTimer)
  bar.replaceChildren(message)
  if (undo) bar.append(button('Undo',() => {bar.hidden = true; undo()}))
  bar.hidden = false
  toastTimer = setTimeout(() => {bar.hidden = true}, undo ? 6500 : 3800)
}
function ask(heading, contents, confirm, action, cancel='Cancel', danger=false) {
  $('#heading').textContent = heading
  $('#details').replaceChildren(...contents)
  $('#actions').replaceChildren(button(cancel,() => dialog.close()))
  if (confirm) $('#actions').append(button(confirm,() => {
    dialog.close()
    action()
  }, null, danger ? 'solid danger' : 'solid'))
  dialog.showModal()
}
// Offline storage is opt-in, per grain, account and browser profile.
let instance, author, copyId, writing, storageError = false, enabling = false
const writes = [], aliases = new Map()
const snapshot = () => ({me,instance,author,edit:editable,note:base})
// Leave subsequent drafts of a disputed field for one explicit decision.
function pending() {
  const disputed = new Set()
  for (const task of queue) {
    const key = Object.keys(task.change)[0]
    const field = key+':'+task.change[key].id
    if (task.error) disputed.add(field)
    else if (!disputed.has(field)) return task
  }
}

function syncStatus(count) {
  if (locked) return ['No access','offline']
  if (storageError) return ['Not saved','offline']
  if (enabling) return ['Preparing…','cloud']
  if (!online) {
    if (!copyId) return ['Reconnecting','offline']
    if (writes.length) return ['Saving locally…','cloud']
    return [count ? 'Offline · '+count+' pending' : 'Offline','offline']
  }
  if (queue.some(t=>t.error)) return ['Review edits','offline']
  if (!editable) return ['View only','view']
  return [count || writes.length ? 'Saving…' : 'Saved','cloud']
}

function setStatus() {
  const count = queue.length + drafts.size
  const status = $('#status')
  const [label,symbol] = syncStatus(count)
  status.replaceChildren(icon(symbol),element('span', label,'word'))
  status.title = label
  status.classList.toggle('pending', !online || !!count || storageError)
  status.classList.toggle('local', !!copyId && (!online || !!count || storageError))
  $('#people').hidden = !online || !people.length
  $('#storage-error').hidden = !storageError || locked
}

// Items have temporary names only in this browser. Replace references in
// pending moves, section membership and active text editors as a unit.
function resolveIds(entries) {
  for (const [local,id] of entries) {
    if (aliases.has(local)) continue
    aliases.set(local,id)
    const row = rows.get(local)
    if (row && !rows.has(id)) {
      rows.delete(local)
      row.dataset.id = id
      rows.set(id,row)
      if (drafts.has(local)) {
        drafts.set(id,drafts.get(local))
        drafts.delete(local)
      }
    }
  }
  for (const task of queue) offline.remap(task.change,aliases)
  while (aliases.size>2000) aliases.delete(aliases.keys().next().value)
}

function adopt(copy) {
  if (locked) return
  if (!copy || copy.copyId!==copyId || copy.me!==me || copy.instance!==instance) return revoke()
  if (copy.needsLogin) return revoke(true)
  if (copy.note.revision>base.revision) base = copy.note
  resolveIds(copy.aliases)
  queue.splice(0,queue.length,...copy.queue)
  render()
}

function persist(delta={}) {
  if (!copyId || locked) return
  writes.push(delta)
  setStatus()
  return save()
}

// Serialize local commits before sending anything. If storage fills up,
// leave the edits in memory and warn before the user closes this tab.
function save() {
  if (writing || !writes.length || !copyId || locked) return writing
  writing = (async () => {
    try {
      while (writes.length && copyId && !locked) {
        const copy = await offline.update(copyId,snapshot(),writes[0])
        if (!copy) return revoke()
        writes.shift()
        if (!writes.length) adopt(copy)
      }
      storageError = false
    } catch {
      storageError = true
    } finally {
      writing = null
      setStatus()
    }
  })()
  return writing
}

$('#retry').onclick = async () => {await save(); drain()}
offline.updates?.addEventListener('message',async () => {
  if (!me || locked || enabling) return
  await writing
  if (writes.length) return
  let copy
  try {copy = await offline.read()} catch {return}
  if (!copyId || writes.length) return
  adopt(copy)
  review()
  drain()
})

function offlineSettings() {
  if (!offline.available) {
    const link = element('a','Open Jot in a new tab')
    link.href = './'
    link.target = '_blank'
    link.rel = 'noopener'
    return ask('Offline access',window.top!==window ?
      ['Open this list directly, then choose Make available offline on this device.', link] :
      ['Use a secure grain address in a browser with offline storage.'],null,null,'Done')
  }
  if (copyId) {
    if (queue.length || drafts.size || writes.length) {
      return toast('Sync pending edits before removing this copy.')
    }
    return ask('Remove offline copy?',[
      'This clears the saved list on this device. The shared list stays in Darude.'
    ],'Remove copy',async () => {
      if (queue.length || drafts.size || writes.length) return toast('Sync pending edits first.')
      try {
        if (!await offline.remove(copyId)) return toast('Sync pending edits before removing this copy.')
        copyId = null
        if (!online) {
          revoke()
          $('#problem').textContent = 'Offline copy removed. Open Jot online to see this list again.'
          return
        }
        toast('Offline copy removed')
      } catch {toast('Unable to remove the offline copy. Please try again.')}
    },'Cancel',true)
  }
  if (!online) return toast('Connect to save an offline copy.')
  if (enabling || busy || queue.length || drafts.size) return toast('Wait for edits to save first.')
  ask('Make available offline?',[
    'Save this list in this browser. Changes sync when you reopen Jot online.',
    'Use a trusted device. Anyone using this browser can read the saved list while offline.'
  ],'Save offline',async () => {
    sheet.inert = $('#tools').inert = enabling = true
    setStatus()
    try {
      const copy = await offline.enable(snapshot())
      if (locked || copy.me!==me || copy.instance!==instance || copy.edit!==editable) {
        if (copy.me===me && copy.instance===instance) await offline.remove(copy.copyId,true)
        return revoke()
      }
      copyId = copy.copyId
      adopt(copy)
      await persist()
      if (!storageError) toast('Available offline on this device')
    } catch { toast('Could not save offline. Check your connection and browser storage.') }
    finally {
      sheet.inert = $('#tools').inert = enabling = false
      setStatus()
      drain()
    }
  })
}
// Keep the server snapshot and any unsent edits separate. Only one POST is
// in flight. A retry keeps the same nonce across dropped connections.
// A root and its children are stored as one contiguous block, including
// checked rows. Replay pending changes in the same order as the grain.
function blockEnd(items,row) {
  let i = items.indexOf(row)+1
  while (items[i]?.parent===row.id) i++
  return i
}

function setChecked(items,row,checked) {
  row.checked = checked
  for (const r of items) {
    if (r.parent===row.id) r.checked = checked
    if (!checked && r.id===row.parent) r.checked = false
  }
}

function preview() {
  const next = {...base, items:base.items.map(r => ({parent:'',...r})), sections:base.sections.map(s => ({...s}))}
  const removed = new Map()
  for (const {change,nonce,error} of queue) {
    if (error) continue
    const [key] = Object.keys(change)
    const value = change[key]
    const row = next.items.find(r => r.id === value.id)
    const section = next.sections.find(s => s.id === value.id)
    if (key === 'add' && copyId) {
      const group = value.section || ''
      if (group && !next.sections.some(s=>s.id===group)) continue
      const parent = value.parent || ''
      const root = next.items.find(r=>r.id===parent)
      if (parent && (!root || root.parent || root.section!==group || root.checked)) continue
      value.lines.forEach((text,i) => {
        const match = next.items.find(r=>r.section===group && r.parent===parent && r.text.toLowerCase()===text.toLowerCase())
        if (match) {
          if (match.checked) setChecked(next.items,match,false)
        } else {
          const at = root ? blockEnd(next.items,root) : next.items.length
          next.items.splice(at,0,{id:nonce+':'+i,text,section:group,parent,checked:false,added_by:author})
        }
      })
    }
    else if (key === 'section' && !section) {
      next.sections.push({id:value.id,text:value.text})
      const include = new Set(value.include)
      for (const item of next.items) if (include.has(item.id)) item.section = value.id
    }
    else if (key === 'relabel' && section) section.text = value.text
    else if (key === 'unsection') {
      next.sections = next.sections.filter(s => s !== section)
      for (const item of next.items) if (item.section === value.id) item.section = ''
    }
    else if (key === 'title' || key === 'body') next[key] = value.text
    else if (key === 'color') next.color = value
    else if (key === 'rename' && row) row.text = value.text
    else if (key === 'check' && row) setChecked(next.items,row,value.checked)
    else if (key === 'remove' && row) {
      const at = next.items.indexOf(row)
      const children = next.items.slice(at+1,blockEnd(next.items,row))
      removed.set(row.id,{row,at,children})
      for (const child of children) child.parent=''
      next.items.splice(at,1)
    }
    else if (key === 'restore' && removed.has(value.id)) {
      const {at,row,children} = removed.get(value.id)
      next.items.splice(at,0,row)
      for (const child of children) child.parent=row.id
    }
    else if (key === 'reset') next.items.forEach(r=>r.checked=false)
    else if (key === 'clear') next.items = next.items.filter(r=>!r.checked)
    else if (key === 'move' && row) {
      const {section='',parent='',before} = value
      if (section && !next.sections.some(s=>s.id===section)) continue
      const list = next.items
      const start = list.indexOf(row), end = blockEnd(list,row)
      const root = list.find(r=>r.id===parent)
      if (parent && (!root || root===row || root.parent || root.section!==section ||
          end>start+1 || (root.checked && !row.checked))) continue
      const target = list.find(r=>r.id===before)
      if (before && (!target || target===row || target.section!==section || target.parent!==parent)) continue
      const block = list.splice(start,end-start)
      row.parent = parent
      for (const item of block) item.section=section
      const at = target ? list.indexOf(target) : root ? blockEnd(list,root) : list.length
      list.splice(at,0,...block)
    }
    else if (key === 'reorder' && section) {
      next.sections.splice(next.sections.indexOf(section),1)
      const i = next.sections.findIndex(r => r.id === value.before)
      next.sections.splice(i<0 ? next.sections.length : i,0,section)
    }
  }
  return next
}

function randomId() {
  // getRandomValues also works on a private HTTP development host.
  return Array.from(crypto.getRandomValues(new Uint8Array(16)),
    b => b.toString(16).padStart(2,'0')).join('')
}

function enqueue(change) {
  if (!editable || locked) return
  offline.remap(change,aliases)
  const task = {me,instance,nonce:randomId(),change}
  queue.push(task)
  persist({append:task})
  render()
  drain()
}

function accept(data,connected=true) {
  if (locked) return
  if (me && (data.me !== me || data.instance !== instance)) return revoke()
  if (editable && !data.edit && (copyId || queue.length || drafts.size)) return revoke()
  if (base && data.note.revision < base.revision) data.note = base
  const changed = !base || data.note.revision !== base.revision || editable !== data.edit
  if (!me) {
    me = data.me
    instance = data.instance
    try {collapsed = localStorage.getItem(collapseKey()) === 'true'} catch {}
  }
  editable = data.edit
  base = data.note
  online = connected
  author = data.people.find(p=>p.id===me) || data.author || {id:me,name:'You'}
  if (JSON.stringify(data.people) !== JSON.stringify(people)) {
    people = data.people
    showPeople()
  }
  if (changed || busy) render()
  setStatus()
}

function revoke(signIn=false) {
  if (locked) return
  locked = true
  if (copyId) {
    const clear = signIn ? offline.requireLogin(copyId) : offline.remove(copyId,true)
    clear.catch(()=>toast('Clear browser storage to remove the local copy.'))
  }
  copyId = null
  writes.length = 0
  editable = online = false
  queue.length = 0
  for (const draft of drafts.values()) clearTimeout(draft.timer)
  drafts.clear()
  poll?.abort()
  dialog.close()
  closeMenu()
  sheet.hidden = $('#tools').hidden = $('#people').hidden = $('#loading').hidden = $('#toast').hidden = true
  $('#problem').hidden = false
  $('#problem').textContent = signIn ? 'Reopen Jot online to verify your account before syncing.' :
    'Your access changed. Reopen this note from Darude.'
  setStatus()
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms))

async function request(path,options={},timeout=25000) {
  const controller = new AbortController()
  if (path.startsWith('wait')) poll = controller
  const timer = setTimeout(() => controller.abort(new Error('Request timed out')),timeout)
  try {
    const r = await fetch('./'+path,{...options,signal:controller.signal,redirect:'manual',cache:'no-store'})
    if (r.status === 401 || r.status === 403 || r.status===404 || r.type === 'opaqueredirect') {
      revoke(r.status===401 || r.type==='opaqueredirect')
      throw new Error('Access lost')
    }
    if (r.status >= 500 || r.status === 0) {
      if (r.status===500 && path==='edit') {
        const {error} = await r.json()
        if (error) toast(error)
      }
      throw new Error('Unavailable')
    }
    return {status:r.status,data:r.status===204 ? null : await r.json()}
  } finally {
    clearTimeout(timer)
    if (poll === controller) poll = null
  }
}

// Always check a live session first. A cached identity is usable only on a
// network failure, never in place of an explicit denial or a new account.
async function follow() {
  let local = await offline.read().catch(()=>undefined)
  if (local) copyId = local.copyId
  while (!locked) {
    try {
      if (document.hidden) {
        await new Promise(resolve => document.addEventListener('visibilitychange',resolve,{once:true}))
        continue
      }
      const {data} = await request(base ? 'state?revision='+base.revision : 'state',{},local?4500:25000)
      if (local && (local.me!==data.me || local.instance!==data.instance || (local.edit && !data.edit))) {
        const old = local.copyId
        copyId = null
        local = null
        await offline.remove(old,true)
      }
      const changed = !!data.note || editable!==data.edit
      data.note ??= base
      accept(data)
      if (locked) break
      if (local) {
        // Retain the outbox in memory if the first snapshot write fails.
        local.needsLogin = false
        adopt(local)
        local = null
        await persist({verified:true})
      } else if (changed) await persist()
      review()
      drain()
      await request('wait?revision='+data.note.revision)
    } catch (e) {
      if (locked) break
      if (local) {
        if (local.needsLogin) return revoke(true)
        accept({...local,people:[]},false)
        adopt(local)
        local = null
        review()
      } else if (e.name === 'AbortError') continue
      online = false
      setStatus()
      await sleep(2000)
    }
  }
}

async function sendNext() {
  if (copyId) {
    await writing
    if (storageError || locked) return
    const copy = await offline.read()
    if (writes.length) return
    adopt(copy)
  }
  const task = pending()
  if (!task || locked || !online) return
  const {status,data} = await request('edit',{
    method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(task)
  },10000)
  if (locked) return
  if (status===200) {
    const index = queue.findIndex(t=>t.nonce===task.nonce)
    if (index>=0) queue.splice(index,1)
    const entries = copyId && task.change.add ? data.ids.map((id,i)=>[task.nonce+':'+i,id]) : []
    resolveIds(entries)
    accept(data)
    await persist({remove:[task.nonce],aliases:entries})
    const entry = task.change.add && groups.get(task.change.add.section)?.querySelector('input')
    if (entry && entry===document.activeElement) entry.scrollIntoView({block:'nearest'})
  } else {
    const latest = await request('state')
    accept(latest.data)
    if (locked) return
    const failure = {nonce:task.nonce,error:data.error || 'Could not apply this edit.'}
    const current = queue.find(t=>t.nonce===task.nonce)
    if (current) current.error = failure.error
    await persist({failure})
    review()
  }
}

async function drain() {
  if (busy || !online || locked || !pending() || storageError) return
  busy = true
  try {
    while (pending() && online && !locked && !storageError) {
      // Re-read the durable queue under this origin's sender lock so two
      // tabs don't replay the same batch. Nonces cover lost responses too.
      if (copyId && navigator.locks) await navigator.locks.request('jot-send',sendNext)
      else await sendNext()
    }
  } catch {
    online = false
    setStatus()
    await sleep(1500)
    poll?.abort()
  } finally {
    busy = false
    setStatus()
  }
}

// Failed edits stay in the outbox across restarts until the user sees
// them. Other items still sync while the conflict dialog is open.
let reviewing = false
dialog.addEventListener('close',() => {
  // A close event is posted asynchronously. Do not show the same failure
  // again between dismissing the dialog and committing its resolution.
  if (!reviewing) review()
})
function review() {
  if (locked || dialog.open || reviewing) return
  const task = queue.find(t=>t.error)
  if (!task) return
  reviewing = true
  const {change,error} = task
  const key = Object.keys(change)[0]
  const data = change[key]
  const resolved = [task.nonce]
  const finish = async () => {
    if (locked) return
    for (let i=queue.length-1;i>=0;i--) {
      if (resolved.includes(queue[i].nonce)) queue.splice(i,1)
    }
    await persist({remove:resolved})
    reviewing = false
    render()
    review()
    drain()
  }
  dialog.addEventListener('close',finish,{once:true})
  if (key==='add') {
    return ask(error,[element('pre',data.lines.join('\n'))],'Add to list',
      ()=>enqueue({add:{lines:data.lines,section:''}}),'Discard')
  }
  if (!['title','body','rename','relabel'].includes(key)) {
    const text = data.text || data.was
    return ask('Edit could not sync',[error,...(text?[element('pre',text)]:[])],null,null,'Done')
  }
  const heading = key==='relabel'
  const field = heading ? 'section:'+data.id : data.id || key
  const local = drafts.get(field)
  let mine = data.text
  for (const next of queue) {
    if (next===task || !next.change[key] || next.change[key].id!==data.id) continue
    mine = next.change[key].text
    resolved.push(next.nonce)
  }
  if (local) {
    mine = local.el.value
    clearTimeout(local.timer)
    drafts.delete(field)
  }
  const list = heading ? base.sections : base.items
  const current = data.id ? list.find(i=>i.id===data.id)?.text : base[key]
  render()
  const restore = () => {
    if (current == null && heading) enqueue({section:{id:randomId(),text:mine}})
    else if (current == null) enqueue({add:{lines:[mine]}})
    else enqueue({[key]:{...data,was:current,text:mine}})
  }
  ask('Another edit arrived',[
    current == null ? (heading?'This section was removed.':'This item was removed.') : 'Current text',
    element('pre', current), 'Your text', element('pre',mine)
  ], current == null ? 'Add again' : 'Use mine', restore, 'Keep current')
}

document.addEventListener('visibilitychange',() => {
  if (document.hidden) flush()
  else poll?.abort()
})
window.addEventListener('online',() => poll?.abort())
window.addEventListener('pagehide',() => flush())
window.addEventListener('offline',() => {online=false;setStatus()})
window.addEventListener('pageshow',e => {if (e.persisted) poll?.abort()})
window.addEventListener('beforeunload',e => {
  if (drafts.size || writes.length || (!copyId && queue.length)) {e.preventDefault();e.returnValue=''}
})

function avatar(person) {
  const el = element('span',(person.name || '?').slice(0,1).toUpperCase(),'person')
  const tint = Array.from(person.id).reduce((v,c) => v+c.codePointAt(0),0)
  el.style.background = ['#d7ead3','#ffdeb2','#d3e7fe','#e7dcfa'][tint%4]
  const image = element('img')
  image.alt = ''
  image.onerror = () => image.remove()
  image.src = './_darude/avatar/'+encodeURIComponent(person.id)+'.webp'
  el.append(image)
  el.title = person.name || 'Guest'
  return el
}

function showPeople() {
  const btn = $('#people')
  btn.hidden = false
  const ordered = [...people].sort((a,b) => Number(b.id===me)-Number(a.id===me))
  btn.replaceChildren(...ordered.slice(0,3).map(avatar))
  if (ordered.length>3) btn.append(element('span','+'+(ordered.length-3),'person'))
  btn.onclick = () => ask('Here now',ordered.map(person => {
    const el = element('div',null,'guest')
    el.append(avatar(person),(person.name || 'Guest')+(person.id===me?' (you)':''))
    return el
  }),null,null,'Done')
}

function fit(el) {
  if (el.offsetWidth) {
    el.style.height = 'auto'
    el.style.height = el.scrollHeight+'px'
  }
}
function bind(el,field) {
  const single = field !== 'body'
  el.oninput = e => {
    field = el.closest('.row')?.dataset.id || field
    fit(el)
    const draft = drafts.get(field) || {el, was:el.initial}
    clearTimeout(draft.timer)
    if (el.value === draft.was) drafts.delete(field)
    else {
      if (!e.isComposing) draft.timer = setTimeout(() => flush(field),500)
      drafts.set(field,draft)
    }
    setStatus()
  }
  el.oncompositionend = () => el.oninput({isComposing:false})
  el.onblur = () => {flush(el.closest('.row')?.dataset.id || field); if (note) render()}
  el.onkeydown = e => {
    if (e.isComposing || !editable) return
    if (e.key === 'Escape') {
      clearTimeout(drafts.get(field)?.timer)
      drafts.delete(field)
      el.blur()
      setStatus()
    }
    if (single && e.key === 'Enter') {
      e.preventDefault()
      if (field==='title' && !body.hidden) body.focus()
      else if (searching) query.focus()
      else if (field==='title') $('#active .group:not([hidden]) input')?.focus()
      else {
        const section = el.closest('.group').dataset.section
        const input = $('input',groups.get(section))
        if (input.offsetWidth) input.focus()
        else el.blur()
      }
    }
  }
  if (single) el.addEventListener('input',() => {
    el.value = el.value.replace(/[\r\n]+/g,' ')
  },true)
}
bind(title,'title')
bind(body,'body')

function flush(only) {
  for (const [field,draft] of drafts) {
    if (only && only !== field) continue
    const {el,was} = draft
    clearTimeout(draft.timer)
    const line = field!=='body' && field!=='title'
    const text = line ? el.value.trim() : el.value
    if (line && !text && document.activeElement === el) continue
    drafts.delete(field)
    const heading = field.startsWith('section:')
    if (line && !text) {toast(heading?'Use section options to remove a heading.':'Use item options to remove an item.');continue}
    if (text===was) continue
    el.initial=text
    if (heading) enqueue({relabel:{id:field.slice(8),was,text}})
    else enqueue(line ? {rename:{id:field,was,text}} : {[field]:{was,text}})
  }
}

function updateField(el,field,value) {
  el.readOnly = !editable
  if (drafts.has(field)) return
  el.initial=value
  if (el.value !== value) el.value = value
}

function makeRow(id) {
  const row = $('#item').content.firstElementChild.cloneNode(true)
  row.dataset.id = id
  const text = $('textarea',row)
  bind(text,id)
  $('.tick',row).onclick = () => {
    const id = row.dataset.id
    const item = note.items.find(i => i.id===id)
    if (!item) return
    enqueue({check:{id,checked:!item.checked}})
    if (item.checked) toast('Back on the list')
  }
  $('.options',row).onclick = e => itemMenu(e.currentTarget,row.dataset.id)
  const grip = $('.grip',row)
  row.onpointerdown = e => beginDrag(e,row)
  grip.onclick = e => {if (!drag) itemMenu(e.currentTarget,row.dataset.id)}
  row.onkeydown = e => {
    if (!e.altKey || !['ArrowUp','ArrowDown','ArrowLeft','ArrowRight'].includes(e.key) || !editable) return
    if (!$('#active').contains(row) || searching) return
    e.preventDefault()
    const id = row.dataset.id
    flush(id)
    if (e.key==='ArrowLeft' || e.key==='ArrowRight') {
      const move = indentMove(id,e.key==='ArrowRight')
      if (move) enqueue({move})
    } else nudge(id,e.key==='ArrowUp'?-1:1)
    e.target.focus()
  }
  rows.set(id,row)
  return row
}

function fillGroup(holder, items) {
  let start = holder.firstElementChild
  const present = new Set(items.map(item=>item.id))
  for (const {id,text,checked,added_by,parent} of items) {
    const row = rows.get(id) || makeRow(id)
    const nested = parent && present.has(parent)
    row.classList.toggle('subitem',!!nested)
    row.setAttribute('aria-level',nested ? '2' : '1')
    const context = $('.parent-name',row)
    context.hidden = !parent || !!nested
    if (!context.hidden) context.textContent = note.items.find(i=>i.id===parent)?.text || ''
    const box = $('.tick',row)
    box.setAttribute('aria-checked',checked)
    box.setAttribute('aria-label',text)
    box.disabled = !editable
    const grip = $('.grip',row)
    grip.hidden = checked || searching || !editable
    grip.setAttribute('aria-label','Move '+text)
    const more = $('.options',row)
    more.hidden = !editable
    more.setAttribute('aria-label','Options for '+text)
    const author = $('.author',row)
    if (added_by && !author.firstChild) {
      const label = 'Added by '+(added_by.name || 'Guest')
      author.hidden = false
      author.setAttribute('aria-label',label)
      author.title = label
      const face = avatar(added_by)
      face.removeAttribute('title')
      author.append(face)
      author.onclick = () => toast(label)
    }
    updateField($('textarea',row),id,text)
    if (row !== start) holder.insertBefore(row,start)
    start = row.nextElementSibling
  }
}

function makeGroup(id,checked) {
  const group = $('#group').content.firstElementChild.cloneNode(true)
  group.dataset.section = id
  const head = $('.heading',group)
  head.hidden = !id
  if (checked) {
    $('form',group).remove()
    head.replaceChildren()
  } else {
    if (id) {
      bind($('textarea',head),'section:'+id)
      $('.options',head).onclick = e => sectionMenu(e.currentTarget,id)
    } else head.remove()
    setupEntry(group,id)
  }
  return group
}

// Reuse the elements across collaborator updates so an unfinished heading
// or add field keeps its focus, selection, and text.
function showGroups(checked,items,term) {
  const parent = checked ? $('#done') : $('#active')
  const cache = checked ? completed : groups
  const bySection = new Map()
  for (const item of items) {
    if (!bySection.has(item.section)) bySection.set(item.section,[])
    bySection.get(item.section).push(item)
  }
  const sections = [{id:'',text:''},...note.sections]
  const live = new Set(sections.map(s=>s.id))
  for (const [id,group] of cache) {
    if (!live.has(id)) {
      const input = $('input',group)
      if (input?.value && editable) {
        // A collaborator can remove a heading while we are typing beneath it.
        const loose = $('#add')
        if (!loose.value) {
          loose.value = input.value
          if (document.activeElement===input) requestAnimationFrame(()=>loose.focus())
          toast('Section removed. Your draft is at the top of the list.')
        } else {
          ask('Section removed',['Your unfinished item',element('pre',input.value)],
            'Add to list',()=>enqueue({add:{lines:[input.value],section:''}}))
        }
      }
      cache.delete(id)
      group.remove()
    }
  }
  let start = parent.firstElementChild
  for (const {id,text} of sections) {
    const entries = bySection.get(id) || []
    if (!cache.has(id)) cache.set(id,makeGroup(id,checked))
    const group = cache.get(id)
    if (group !== start) parent.insertBefore(group,start)
    start = group.nextElementSibling
    const holder = $('.items',group)
    holder.setAttribute('aria-label',text || 'Items')
    fillGroup(holder,entries)
    if (checked) {
      group.hidden = !entries.length
      $('.heading',group).textContent = text
      continue
    }
    const form = $('form',group), input = $('input',form)
    form.hidden = !editable || searching
    const waiting = copyId ? [] : queue.flatMap(({change})=>change.add?.section===id ? change.add.lines : [])
    const pending = $('.pending',form)
    pending.hidden = !waiting.length
    pending.textContent = waiting.length ? 'Adding '+waiting.join(', ')+'…' : ''
    // Once the list is fully organized, keep only the named add fields.
    const loose = !id && (!note.sections.length || note.items.some(i=>!i.section) || input.value || waiting.length)
    group.hidden = !entries.length && (searching ? !id || !text.toLowerCase().includes(term) :
      !id && !(editable && loose))
    if (id) {
      const name = $('textarea',group)
      updateField(name,'section:'+id,text)
      const options = $('.heading .options',group)
      options.hidden = !editable || searching
      options.setAttribute('aria-label','Section options for '+text)
      input.setAttribute('aria-label','Add an item to '+text)
    }
    if (input.value) suggest(input,id)
  }
}

function render() {
  if (!base || locked || drag) return
  note = preview()
  const {items} = note
  sheet.hidden = $('#tools').hidden = false
  $('#loading').hidden = true
  document.title = (note.title || 'Untitled')+' · Jot'
  sheet.dataset.color = note.color
  sheet.classList.toggle('viewer',!editable)
  updateField(title,'title',note.title)
  updateField(body,'body',note.body)
  // Live updates must not dismiss a newly opened, still empty editor.
  body.hidden = !body.value.trim() && !(editable && document.activeElement===body)
  const art = /shop|grocer|market/i.test(note.title) ? './market.svg' : './pencil.svg'
  if ($('#art').getAttribute('src') !== art) $('#art').src = art
  $('#search').hidden = !items.length && !searching
  $('#palette').hidden = !editable
  $('#section-tools').hidden = !editable || searching
  $('#include').parentElement.hidden = !items.some(i=>!i.section)
  $('#find').hidden = !searching
  $('#starter').hidden = !editable || searching || items.length>0 || note.sections.length>0 || art !== './market.svg'
  $('#bulk').hidden = !editable || searching
  const term = searching ? query.value.trim().toLowerCase() : ''
  const matching = new Set(note.sections.filter(s=>s.text.toLowerCase().includes(term)).map(s=>s.id))
  const visible = items.filter(i => !term || matching.has(i.section) || i.text.toLowerCase().includes(term) || drafts.has(i.id))
  const active = visible.filter(i => !i.checked), done = visible.filter(i => i.checked)
  const hideChecked = collapsed && !searching
  const ids = new Set(visible.filter(i => !i.checked || !hideChecked).map(i => i.id))
  for (const [id,row] of rows) {
    if (!ids.has(id) && !drafts.has(id)) {
      rows.delete(id)
      row.remove()
    }
  }
  $('#summary').hidden = !visible.length
  $('#remaining').textContent = searching ? visible.length+' match'+(visible.length===1?'':'es') :
    active.length ? active.length+' remaining' : 'All done!'
  $('#count').textContent = done.length+' of '+visible.length+' checked'
  $('#progress').max = visible.length || 1
  $('#progress').value = done.length
  $('#completed').hidden = !done.length
  $('#checked').textContent = 'Checked ('+done.length+')'
  $('#done').hidden = hideChecked
  $('#collapse').setAttribute('aria-expanded',!$('#done').hidden)
  $('#collapse').disabled = searching
  $('#empty').hidden = visible.length>0 || (editable && !searching)
  $('#empty').textContent = searching ? 'No matching items' : 'No items yet'
  showGroups(false,active,term)
  showGroups(true,hideChecked ? [] : done,term)
  fitAll()
  setStatus()
}

function fitAll() {
  const fields = [...sheet.querySelectorAll('textarea')].filter(el => el.offsetWidth)
  for (const el of fields) el.style.height = 'auto'
  const heights = fields.map(el => el.scrollHeight)
  fields.forEach((el,i) => {el.style.height=heights[i]+'px'})
}
window.addEventListener('resize',fitAll)
document.fonts.ready.then(fitAll)

function addLines(lines,section='') {
  const add = $('input',groups.get(section))
  const unique = [...new Set(lines.map(s => s.trim()).filter(Boolean))]
  if (!unique.length) return
  if (unique.length>200 || unique.some(s => s.length>500)) {
    toast('Use up to 200 lines, with 500 characters per item.')
    return
  }
  const key = unique[0].toLowerCase()
  const match = unique.length===1 && note.items.find(i => !i.parent && i.section===section && i.text.toLowerCase()===key)
  if (match && !match.checked) toast('Already on the list')
  else {
    enqueue({add:{lines:unique,section}})
    if (match) toast('Back on the list')
  }
  add.value = ''
  suggest(add,section)
  if (document.activeElement===add) add.scrollIntoView({block:'nearest'})
}

function setupEntry(group,section) {
  const form = $('form',group), add = $('input',form)
  if (!section) {
    add.id = 'add'
    $('.matches',form).id = 'matches'
    $('.pending',form).id = 'pending'
  }
  form.onsubmit = e => {
    e.preventDefault()
    addLines([add.value],section)
    add.focus()
  }
  add.onpaste = e => {
    const raw = e.clipboardData.getData('text/plain')
    if (!/[\r\n]/.test(raw.trim())) return
    e.preventDefault()
    const lines = raw.split(/\r?\n|\r/).map(s => s.replace(/^\s*(?:[-*•]\s+)?(?:\[[ xX]\]\s*)?/,''))
    if (add.value) lines.unshift(add.value)
    addLines(lines,section)
  }
  add.oninput = () => suggest(add,section)
}

function suggest(add,section) {
  const list = $('.matches',add.form)
  const term = add.value.trim().toLowerCase()
  const matches = term ? note.items.filter(r => !r.parent && r.section===section && r.text.toLowerCase().includes(term)).slice(0,4) : []
  list.hidden = !matches.length
  list.replaceChildren(...matches.map(item => {
    const pick = button(item.text,() => {
      addLines([item.text],section)
      add.focus()
    },item.checked?'plus':'check')
    pick.append(element('small',item.checked?'Add again':'On list'))
    return pick
  }))
}
for (const [emoji,name] of [['🥛','Milk'],['🥚','Eggs'],['🍞','Bread'],['🍌','Bananas'],['☕','Coffee']]) {
  const staple = button(name,() => addLines([name]))
  staple.prepend(element('span',emoji))
  $('#staples').append(staple)
}

function search(open) {
  searching = open
  query.value = ''
  render()
  if (open) query.focus()
  else $('#search').focus()
}
$('#close-search').onclick = () => search(false)
$('#search').onclick = () => search(!searching)
query.oninput = render
$('#collapse').onclick = () => {
  collapsed = !collapsed
  try {localStorage.setItem(collapseKey(),String(collapsed))} catch {}
  render()
}

function closeMenu(focus=false) {
  if (anchor) {
    anchor.setAttribute('aria-expanded','false')
    if (focus) anchor.focus()
  }
  anchor=null
  popup.hidden=true
}
function menu(target,children) {
  if (target===anchor) return closeMenu()
  closeMenu()
  anchor=target
  anchor.setAttribute('aria-expanded','true')
  popup.replaceChildren(...children)
  popup.hidden=false
  const box = target.getBoundingClientRect()
  popup.style.left = Math.max(10,Math.min(box.left,innerWidth-popup.offsetWidth-12))+'px'
  popup.style.top = (box.bottom+popup.offsetHeight+16 < innerHeight ?
    box.bottom+6 : Math.max(8,box.top-popup.offsetHeight-6))+'px'
  $('button:not(:disabled)',popup)?.focus({preventScroll:true})
}
popup.onclick = e => {if(e.target.closest('button')) closeMenu()}
document.addEventListener('pointerdown',e => {
  if (!popup.contains(e.target) && !anchor?.contains(e.target)) closeMenu()
})
document.addEventListener('keydown',e => {
  if (dialog.open) return
  if (e.key==='Escape') {
    if (anchor) closeMenu(true)
    else if (searching) search(false)
    else if (drag) endDrag(false)
  }
  if (anchor && ['ArrowDown','ArrowUp'].includes(e.key)) {
    e.preventDefault()
    const items = [...popup.querySelectorAll('button:not(:disabled)')]
    const index = items.indexOf(document.activeElement)
    items[(index+(e.key==='ArrowDown'?1:-1)+items.length)%items.length].focus()
  }
})
window.addEventListener('scroll',() => closeMenu(),{passive:true})
window.addEventListener('resize',() => closeMenu())
$('#palette').onclick = e => {
  const swatches = element('div',null,'swatches')
  for (const [color,hex] of Object.entries({Butter:'#fff0ae',Sage:'#d6edcc',Peach:'#ffd9bd',Lilac:'#e7ddfc',Sky:'#d5eafa',Paper:'#fafaf7'})) {
    const value = color.toLowerCase()
    const pick = button('',() => enqueue({color:value}),note.color===value?'check':null)
    pick.title=color
    pick.setAttribute('aria-label',color)
    pick.setAttribute('aria-pressed',note.color===value)
    pick.style.backgroundColor=hex
    swatches.append(pick)
  }
  menu(e.currentTarget,[swatches])
}
function asText() {
  const lines = [note.title,note.body].filter(s=>s.trim())
  for (const {id,text} of [{id:''},...note.sections]) {
    if (id) lines.push('',text)
    for (const item of note.items) {
      if (item.section===id) lines.push((item.parent?'  ':'')+(item.checked?'[x] ':'[ ] ')+item.text)
    }
  }
  return lines.join('\n')
}
$('#more').onclick = e => menu(e.currentTarget,[
  ...(editable && body.hidden ? [button('Add note',()=>{
    body.hidden = false
    fit(body)
    body.focus()
  },'note')] : []),
  button(copyId?'Remove offline copy':'Make available offline',offlineSettings,copyId?'cloud':'download'),
  button('Copy note',async () => {
    try {await navigator.clipboard.writeText(asText());toast('Copied note')}
    catch {ask('Copy note',[element('pre',asText())],null,null,'Done')}
  },'copy'),
  button('Download text',() => {
    const link = element('a')
    link.href = URL.createObjectURL(new Blob([asText()],{type:'text/plain'}))
    link.download = (note.title || 'Note')+'.txt'
    link.click()
    setTimeout(() => URL.revokeObjectURL(link.href),1000)
  },'download')
])
$('#bulk').onclick = e => {
  if (!online || drafts.size || queue.length) return toast('Sync the list before changing all checked items.')
  const revision=note.revision
  menu(e.currentTarget,[
    button('Uncheck all',() => enqueue({reset:{revision}}),'reset'),
    button('Delete checked items',() => {
      ask('Delete checked items?',[
        'This permanently removes all checked items for everyone sharing this note.'
      ],'Delete items',() => enqueue({clear:{revision}}),'Cancel',true)
    },'delete','danger')
  ])
}

const create = $('#create'), newName = $('input',create)
function toggleCreate(open) {
  $('#new-section').hidden = open
  create.hidden = !open
  if (open) newName.focus()
  else {
    newName.value = ''
    $('#include').checked = false
  }
}
$('#new-section').onclick = () => toggleCreate(true)
$('button[type=button]',create).onclick = () => toggleCreate(false)
newName.onkeydown = e => {if (e.key==='Escape') toggleCreate(false)}
create.onsubmit = e => {
  e.preventDefault()
  const text = newName.value.trim()
  if (!text) return newName.focus()
  const id = randomId()
  const include = $('#include').checked ? note.items.filter(i=>!i.section).map(i=>i.id) : []
  toggleCreate(false)
  enqueue({section:{id,text,include}})
  $('input',groups.get(id)).focus()
}

function sectionMenu(target,id) {
  const index = note.sections.findIndex(s=>s.id===id)
  const section = note.sections[index]
  if (!section) return
  const up = button('Move section up',()=>enqueue({reorder:{id,before:note.sections[index-1].id}}),'up')
  const down = button('Move section down',()=>enqueue({reorder:{id,before:note.sections[index+2]?.id ?? null}}),'moveDown')
  up.disabled = !index
  down.disabled = index===note.sections.length-1
  const remove = button('Remove heading',() => ask('Remove “'+section.text+'”?',[
    'The items will stay on the list without a section.'
  ],'Remove heading',()=>enqueue({unsection:{id,was:section.text}}),'Cancel',true),'delete','danger')
  menu(target,[button('Rename section',()=>{
    const el = $('textarea',groups.get(id))
    el.focus()
    el.select()
  },'note'),up,down,remove])
}

// A repeated right swipe on consecutive rows extends the same list.
// A left swipe puts the row after its whole former group.
function indentMove(id,indent) {
  const index = note.items.findIndex(i=>i.id===id)
  const item = note.items[index]
  if (!item || item.checked || searching || !editable || indent===!!item.parent) return
  const {section} = item
  if (!indent) {
    const next = note.items.slice(index+1).find(r=>!r.parent && r.section===section)
    return {id,section,parent:'',before:next?.id ?? null}
  }
  if (note.items[index+1]?.parent===id) return
  const root = note.items.slice(0,index).findLast(r=>!r.parent && !r.checked && r.section===section)
  if (root) return {id,section,parent:root.id,before:null}
}

function siblingMove(id,direction) {
  const row = note.items.find(i=>i.id===id)
  if (!row) return
  const {section,parent} = row
  const active = note.items.filter(i=>!i.checked && i.section===section && i.parent===parent)
  const index = active.indexOf(row)
  if (index<0 || !active[index+direction]) return
  const before = active[index+(direction<0?-1:2)]?.id ?? null
  return {id,section,parent,before}
}

function nudge(id,direction) {
  const move = siblingMove(id,direction)
  if (move) enqueue({move})
}

function addSubitem(item) {
  const input = element('input',null,'subentry')
  input.setAttribute('aria-label','Sub-item')
  input.placeholder = 'Add a sub-item…'
  input.maxLength = 500
  input.enterKeyHint = 'done'
  ask('Add under “'+item.text+'”',[input],'Add',()=>{
    const text = input.value.trim()
    if (text) enqueue({add:{lines:[text],section:item.section,parent:item.id}})
  })
  const submit = $('#actions .solid')
  submit.disabled = true
  input.oninput = () => {submit.disabled = !input.value.trim()}
  input.onkeydown = e => {if (!e.isComposing && e.key==='Enter') submit.click()}
  input.focus()
}

function itemMenu(target,id) {
  const item = note.items.find(i=>i.id===id)
  if (!item) return
  const remove = button('Delete item',() => {
    const hasChildren = note.items.some(r=>r.parent===id)
    enqueue({remove:{id,text:item.text,checked:item.checked}})
    toast(hasChildren?'Item deleted. Sub-items kept.':'Item deleted',() => enqueue({restore:{id}}))
  },'delete','danger')
  const options = []
  if (!item.checked && !searching) {
    const up = button('Move up',() => nudge(id,-1),'up')
    const down = button('Move down',() => nudge(id,1),'moveDown')
    up.disabled = !siblingMove(id,-1)
    down.disabled = !siblingMove(id,1)
    if (!item.parent) options.push(button('Add sub-item',()=>addSubitem(item),'plus'))
    const move = indentMove(id,!item.parent)
    if (move) options.push(button(item.parent?'Outdent':'Indent',()=>enqueue({move}),item.parent?'outdent':'indent'))
    options.push(up,down)
  }
  if (note.sections.length) {
    options.push(button('Move to section',() => {
      const sections = [{id:'',text:'No section'},...note.sections]
      const choices = sections.filter(s=>s.id!==item.section).map(s=>button(s.text,()=>{
        dialog.close()
        enqueue({move:{id,section:s.id,before:null}})
      },'section','destination'))
      ask('Move “'+item.text+'” to',choices,null,null)
    },'section'))
  }
  menu(target,[...options,remove])
}

function beginDrag(e,row) {
  if (!e.isPrimary || e.button!==0 || drag || !editable || searching || !$('#active').contains(row)) return
  const grip = e.target.closest('.grip')
  // Leave mouse selection and vertical touch scrolling to the browser.
  if (!grip && e.pointerType==='mouse') return
  const {clientX:x,clientY:y,pointerId} = e
  if (grip) grip.setPointerCapture(pointerId)
  drag={row,y,origin:y,scroll:scrollY,pointerId}
  row.onpointermove = e => {
    if (e.pointerId!==pointerId) return
    const dx=e.clientX-x, dy=e.clientY-y
    if (!drag.kind) {
      if (Math.max(Math.abs(dx),Math.abs(dy))<8) return
      if (Math.abs(dx)>Math.abs(dy)*1.2) {
        drag.kind='slide'
        drag.move=indentMove(row.dataset.id,dx>0)
        if (drag.move) {
          drag.width=parseFloat(getComputedStyle(row).getPropertyValue('--indent'))
          row.classList.add('sliding')
        }
      } else if (grip) {
        drag.kind='sort'
        row.classList.add('dragging')
        document.body.classList.add('grabbing')
        dragFrame()
      } else return endDrag(false)
    }
    if (drag.kind==='sort') drag.y=e.clientY
    else if (drag.move) {
      const indent=!!drag.move.parent
      const distance=Math.max(0,indent?dx:-dx)
      drag.commit=distance>=drag.width*.85
      row.style.paddingLeft=(indent?Math.min(drag.width,distance):Math.max(0,drag.width-distance))+'px'
      row.classList.toggle('ready',drag.commit)
    }
  }
  row.onpointerup = e => {if (e.pointerId===pointerId) endDrag(true)}
  row.onlostpointercapture = row.onpointercancel = e => {
    if (e.pointerId===pointerId) endDrag(false)
  }
}
function dragFrame() {
  if (drag?.kind!=='sort') return
  const {row,y,origin,scroll}=drag
  row.style.transform='translateY('+(y-origin+scrollY-scroll)+'px)'
  const targets = [...$('#active').querySelectorAll('.group:not([hidden])')]
  const group = targets.find(g=>y<g.getBoundingClientRect().bottom) || targets.at(-1)
  const section = group.dataset.section, id = row.dataset.id
  // Roots move in blocks. Children stay at their level while sorting in
  // their section. A drop into a different section starts a top-level row.
  const child = row.classList.contains('subitem') && section===row.closest('.group').dataset.section
  let parent = ''
  const before = [...group.querySelectorAll('.row')].find(el=>{
    if (el===row || (!child && el.classList.contains('subitem'))) return false
    const box=el.getBoundingClientRect()
    if (y<box.top+box.height/2) return true
    if (child && !el.classList.contains('subitem')) parent=el.dataset.id
    return false
  })
  drag.move = {id,section,parent,before:parent && !before?.classList.contains('subitem') ? null : before?.dataset.id ?? null}
  const marker = before || $('form',group)
  if (marker!==drag.marker) {
    drag.marker?.classList.remove('before')
    marker.classList.add('before')
    drag.marker = marker
  }
  if (y<52 || y>innerHeight-52) window.scrollBy(0,y<52?-10:10)
  drag.frame=requestAnimationFrame(dragFrame)
}
function endDrag(commit) {
  if (!drag) return
  const {row,kind,move,marker,frame,commit:ready}=drag
  drag=null
  row.onpointermove=row.onpointerup=row.onpointercancel=row.onlostpointercapture=null
  if (!kind) return render()
  cancelAnimationFrame(frame)
  document.body.classList.remove('grabbing')
  row.classList.remove('dragging','sliding','ready')
  row.style.transform=row.style.paddingLeft=''
  marker?.classList.remove('before')
  // A swipe starting on the checkbox must not also toggle it.
  row.addEventListener('click',cancelClick,{capture:true,once:true})
  function cancelClick(e) {
    if (e.detail) {
      e.preventDefault()
      e.stopImmediatePropagation()
    }
  }
  setTimeout(() => row.removeEventListener('click',cancelClick,true),0)
  if (commit && move && (kind==='sort'||ready)) enqueue({move})
  else render()
}

follow()
