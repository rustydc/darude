const $ = (selector, root = document) => root.querySelector(selector)
const paths = {
  search: 'M20 20l-4.8-4.8 M17 10a7 7 0 1 1-14 0 7 7 0 0 1 14 0',
  palette: 'M12 3a9 9 0 1 0 0 18c2 0 2-2 1.1-3.4s-.4-3.1 1.5-3.1H17c3 0 4-1.7 4-4C21 6.6 16.8 3 12 3ZM7 12h.6M10 7.8h.6M15 8h.6M17 11h.6',
  more: 'M5 12h.2m6.8 0h.2m6.8 0h.2',
  check: 'M5 12l4.5 4.5L19 7',
  down: 'M6 9l6 6 6-6',
  up: 'M12 19V5m-6 6 6-6 6 6',
  moveDown: 'M12 5v14m-6-6 6 6 6-6',
  section: 'M4 5h16M4 11h8M4 17h6m7-4v8m-4-4h8',
  plus: 'M5 12h14M12 5v14',
  x: 'M6 6l12 12M18 6 6 18',
  enter: 'M20 5v9H5l5-5m-5 5 5 5',
  note: 'M6 3h12a2 2 0 0 1 2 2v10l-6 6H6a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM14 21v-6h6M8 8h8m-8 4h4',
  list: 'm3 6 2 2 3-4m3 2h10M3 12l2 2 3-4m3 2h10M3 18l2 2 3-4m3 2h10',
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
function setStatus() {
  const pending = drafts.size || queue.length
  const status = $('#status')
  const [label, symbol] = !online ? [locked ? 'No access' : 'Reconnecting','offline'] :
    !editable ? ['View only','view'] : pending ? ['Saving…','cloud'] : ['Saved','cloud']
  status.replaceChildren(icon(symbol),element('span', label,'word'))
  status.title = label
  status.classList.toggle('pending', !online || !!pending)
}

// Keep the server snapshot and any unsent edits separate. Only one POST is
// in flight. A retry keeps the same nonce across dropped connections.
function preview() {
  const next = {...base, items:base.items.map(r => ({...r})), sections:base.sections.map(s => ({...s}))}
  for (const {change} of queue) {
    const [key] = Object.keys(change)
    const value = change[key]
    const row = next.items.find(r => r.id === value.id)
    const section = next.sections.find(s => s.id === value.id)
    if (key === 'section' && !section) {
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
    else if (key === 'color' || key === 'checklist') next[key] = value
    else if (key === 'rename' && row) row.text = value.text
    else if (key === 'check' && row) row.checked = value.checked
    else if (key === 'remove') next.items = next.items.filter(r => r !== row)
    else if (key === 'move' || key === 'reorder') {
      const entry = key === 'move' ? row : section
      if (!entry) continue
      const list = key === 'move' ? next.items : next.sections
      if (key === 'move') entry.section = value.section
      list.splice(list.indexOf(entry),1)
      const i = list.findIndex(r => r.id === value.before)
      list.splice(i < 0 ? list.length : i,0,entry)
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
  queue.push({me,nonce:randomId(),change})
  render()
  drain()
}

function accept(data) {
  if (locked) return
  if (me && data.me !== me) return revoke()
  if (base && data.note.revision < base.revision) return render()
  if (editable && !data.edit && (queue.length || drafts.size)) return revoke()
  const changed = !base || data.note.revision !== base.revision || editable !== data.edit
  if (!me) {
    me = data.me
    try {collapsed = localStorage.getItem(collapseKey()) === 'true'} catch {}
  }
  editable = data.edit
  base = data.note
  online = true
  if (JSON.stringify(data.people) !== JSON.stringify(people)) {
    people = data.people
    showPeople()
  }
  if (changed || busy) render()
  setStatus()
}

function revoke() {
  locked = true
  editable = online = false
  queue.length = 0
  for (const draft of drafts.values()) clearTimeout(draft.timer)
  drafts.clear()
  poll?.abort()
  dialog.close()
  closeMenu()
  sheet.hidden = $('#tools').hidden = $('#people').hidden = $('#loading').hidden = $('#toast').hidden = true
  $('#problem').hidden = false
  $('#problem').textContent = 'Your access changed. Reopen this note from Darude.'
  setStatus()
}

const sleep = ms => new Promise(resolve => setTimeout(resolve, ms))

async function request(path,options={},timeout=25000) {
  const controller = new AbortController()
  if (path.startsWith('wait')) poll = controller
  const timer = setTimeout(() => controller.abort(),timeout)
  try {
    const r = await fetch('./'+path,{...options,signal:controller.signal,redirect:'manual',cache:'no-store'})
    if (r.status === 401 || r.status === 403 || r.type === 'opaqueredirect') {
      revoke()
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

async function follow() {
  while (!locked) {
    try {
      if (document.hidden) {
        await new Promise(resolve => document.addEventListener('visibilitychange',resolve,{once:true}))
        continue
      }
      const {data} = await request(base ? 'state?revision='+base.revision : 'state')
      data.note ??= base
      accept(data)
      if (locked) break
      await request('wait?revision='+data.note.revision)
    } catch (e) {
      if (locked || e.name === 'AbortError') continue
      online = false
      setStatus()
      await sleep(2000)
    }
  }
}

async function drain() {
  if (busy) return
  busy = true
  while (queue.length && !locked) {
    const task = queue[0]
    try {
      const {status,data} = await request('edit',{
        method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(task)
      },10000)
      if (locked) break
      if (status===200) {
        queue.shift()
        accept(data)
        const entry = task.change.add && groups.get(task.change.add.section)?.querySelector('input')
        if (entry && entry===document.activeElement) entry.scrollIntoView({block:'nearest'})
      } else {
        const latest = await request('state')
        queue.shift()
        accept(latest.data)
        recover(task.change, data.error)
      }
    } catch {
      if (locked) break
      online = false
      setStatus()
      await sleep(2000)
    }
  }
  busy = false
  setStatus()
}

// Keep the user's wording available if a second editor changed the same
// field. A deliberate overwrite still compares against what we just showed.
function recover(change,reason) {
  const key = Object.keys(change)[0]
  const data = change[key]
  if (key === 'add') {
    const input = groups.get(data.section)?.querySelector('input')
    if (input && !input.value && data.lines.length === 1) {
      input.value = data.lines[0]
      suggest(input,data.section)
    } else {
      return ask(reason,[element('pre',data.lines.join('\n'))],null,null,'Done')
    }
  }
  if (!['title','body','rename','relabel'].includes(key)) return toast(reason)
  const heading = key==='relabel'
  const field = heading ? 'section:'+data.id : data.id || key
  const local = drafts.get(field)
  // A long disconnection can queue multiple drafts of the same field.
  // Offer the latest one once, preserving unrelated edits.
  let mine = data.text
  for (let i=0; i<queue.length;) {
    const next = queue[i].change[key]
    if (next && next.id===data.id) {
      mine = next.text
      queue.splice(i,1)
    } else i++
  }
  if (local) mine = local.el.value
  const list = heading ? base.sections : base.items
  const current = data.id ? list.find(i => i.id===data.id)?.text : base[key]
  if (local) {clearTimeout(local.timer);drafts.delete(field)}
  render()
  const restore = () => {
    if (current == null && heading) enqueue({section:{id:randomId(),text:mine}})
    else if (current == null) enqueue({add:{lines:[mine]}})
    else enqueue({[key]:{...data,was:current,text:mine}})
  }
  const show = () => !locked && ask('Another edit arrived',[
    current == null ? (heading?'This section was removed.':'This item was removed.') : 'Current text',
    element('pre', current), 'Your text', element('pre',mine)
  ], current == null ? 'Add again' : 'Use mine', restore, 'Keep current')
  if (dialog.open) dialog.addEventListener('close',show,{once:true})
  else show()
}

document.addEventListener('visibilitychange',() => {
  if (document.hidden) flush()
  else poll?.abort()
})
window.addEventListener('online',() => poll?.abort())
window.addEventListener('offline',() => {online=false;setStatus()})
window.addEventListener('pageshow',e => {if (e.persisted) poll?.abort()})
window.addEventListener('beforeunload',e => {
  if (drafts.size || queue.length) {e.preventDefault();e.returnValue=''}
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
  el.onblur = () => {flush(field); if (note) render()}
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
      if (field==='title') body.focus()
      else if (searching) query.focus()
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
    const item = note.items.find(i => i.id===id)
    if (!item) return
    enqueue({check:{id,checked:!item.checked}})
    if (item.checked) toast('Back on the list')
  }
  $('.options',row).onclick = e => itemMenu(e.currentTarget,id)
  const grip = $('.grip',row)
  grip.onpointerdown = e => beginDrag(e,row)
  grip.onclick = e => {if (!drag) itemMenu(e.currentTarget,id)}
  row.onkeydown = e => {
    if (!e.altKey || !['ArrowUp','ArrowDown'].includes(e.key) || !editable) return
    if (!$('#active').contains(row) || searching) return
    e.preventDefault()
    flush(id)
    nudge(id,e.key==='ArrowUp'?-1:1)
    e.target.focus()
  }
  rows.set(id,row)
  return row
}

function fillGroup(holder, items) {
  let start = holder.firstElementChild
  for (const {id,text,checked,added_by} of items) {
    const row = rows.get(id) || makeRow(id)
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
    const waiting = queue.flatMap(({change})=>change.add?.section===id ? change.add.lines : [])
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
  const {checklist,items} = note
  sheet.hidden = $('#tools').hidden = false
  $('#loading').hidden = true
  document.title = (note.title || 'Untitled')+' · Jot'
  sheet.dataset.color = note.color
  sheet.classList.toggle('plain', !checklist)
  sheet.classList.toggle('viewer',!editable)
  const mode = $('#mode')
  mode.disabled = !editable
  mode.replaceChildren(icon(checklist?'list':'note'),checklist?'Checklist':'Note')
  if (editable) mode.append(icon('down'))
  updateField(title,'title',note.title)
  updateField(body,'body',note.body)
  body.placeholder = checklist ? 'Add a note…' : 'Start writing…'
  body.hidden = !editable && !note.body
  const art = checklist && /shop|grocer|market/i.test(note.title) ? './market.svg' : './pencil.svg'
  if ($('#art').getAttribute('src') !== art) $('#art').src = art
  $('#list').hidden = !checklist
  if (!checklist) searching = false
  $('#search').hidden = !checklist || (!items.length && !searching)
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
  const match = unique.length===1 && note.items.find(i => i.section===section && i.text.toLowerCase()===key)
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
  const matches = term ? note.items.filter(r => r.section===section && r.text.toLowerCase().includes(term)).slice(0,4) : []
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
$('#mode').onclick = e => {
  const toggle = value => {
    if (value!==note.checklist) enqueue({checklist:value})
    if (!value) body.focus()
  }
  menu(e.currentTarget,[
    button('Checklist',() => toggle(true),'list'),
    button('Plain note',() => toggle(false),'note')
  ])
}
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
  const lines = [note.title,note.body].filter(Boolean)
  if (note.checklist) {
    for (const {id,text} of [{id:''},...note.sections]) {
      if (id) lines.push('',text)
      for (const item of note.items) {
        if (item.section===id) lines.push((item.checked?'[x] ':'[ ] ')+item.text)
      }
    }
  }
  return lines.join('\n')
}
$('#more').onclick = e => menu(e.currentTarget,[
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

function nudge(id,direction) {
  const section = note.items.find(i => i.id===id)?.section
  const active = note.items.filter(i => !i.checked && i.section===section)
  const index = active.findIndex(i => i.id===id)
  if (index<0 || !active[index+direction]) return
  const before = active[index+(direction<0?-1:2)]?.id ?? null
  enqueue({move:{id,section,before}})
}

function itemMenu(target,id) {
  const index = note.items.findIndex(i => i.id===id)
  const item = note.items[index]
  if (!item) return
  const remove = button('Delete item',() => {
    enqueue({remove:{id,text:item.text,checked:item.checked}})
    toast('Item deleted',() => enqueue({restore:{id}}))
  },'delete','danger')
  const options = []
  if (!item.checked && !searching) {
    const up = button('Move up',() => nudge(id,-1),'up')
    const down = button('Move down',() => nudge(id,1),'moveDown')
    const peer = i => !i.checked && i.section===item.section
    up.disabled = !note.items.slice(0,index).some(peer)
    down.disabled = !note.items.slice(index+1).some(peer)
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
  if (!e.isPrimary || e.button!==0 || drag) return
  const grip=e.currentTarget
  grip.setPointerCapture(e.pointerId)
  drag={grip,row,y:e.clientY,origin:e.clientY,scroll:scrollY,active:false}
  grip.onpointermove = e => {
    if (!drag) return
    drag.y=e.clientY
    if (!drag.active && Math.abs(drag.y-drag.origin)>5) {
      drag.active=true
      row.classList.add('dragging')
      document.body.classList.add('grabbing')
      dragFrame()
    }
  }
  grip.onpointerup = () => endDrag(true)
  grip.onlostpointercapture = grip.onpointercancel = () => endDrag(false)
}
function dragFrame() {
  if (!drag?.active) return
  const {row,y,origin,scroll}=drag
  row.style.transform='translateY('+(y-origin+scrollY-scroll)+'px)'
  const targets = [...$('#active').querySelectorAll('.group:not([hidden])')]
  const group = targets.find(g=>y<g.getBoundingClientRect().bottom) || targets.at(-1)
  drag.section = group.dataset.section
  const before = [...group.querySelectorAll('.row')].find(el=>{
    const box=el.getBoundingClientRect()
    return el!==row && y<box.top+box.height/2
  })
  drag.before = before?.dataset.id ?? null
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
  const {grip,row,active,section,before,marker,frame}=drag
  drag=null
  grip.onpointermove=grip.onpointerup=grip.onpointercancel=grip.onlostpointercapture=null
  if (!active) return render()
  cancelAnimationFrame(frame)
  document.body.classList.remove('grabbing')
  row.classList.remove('dragging')
  row.style.transform=''
  marker?.classList.remove('before')
  // Suppress the click synthesized on release after a drag.
  grip.addEventListener('click',cancelClick,{capture:true,once:true})
  function cancelClick(e) {e.stopImmediatePropagation()}
  setTimeout(() => grip.removeEventListener('click',cancelClick,true),300)
  if (commit) enqueue({move:{id:row.dataset.id,section,before}})
  else render()
}

follow()
