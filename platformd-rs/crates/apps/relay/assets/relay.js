
'use strict'
const $ = (q, el=document) => el.querySelector(q)
const $$ = (q, el=document) => [...el.querySelectorAll(q)]
const esc = s => String(s ?? '').replace(/[&<>"']/g, c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]))
const feed = $('#feed'), detail = $('#detail'), panel = $('aside'), modal = $('#modal'), popup = $('#popup')
const apple = /Mac|iPhone|iPad/.test(navigator.platform)
const mobile = matchMedia('(max-width: 740px)')
const shortTime = new Intl.DateTimeFormat(undefined,{hour:'numeric',minute:'2-digit'})
const monthDay = new Intl.DateTimeFormat(undefined,{weekday:'long',month:'short',day:'numeric'})
const emojis = ['👍','❤️','😂','🎉','👀','🙌','🔥','✅','🚀','🙏','😍','👋','✨','😊','🤣','💯','🤔','🫶','💡','😅','👏','🥳','😎','😮','💜','💪','☕','😢','😄','🤝']
let me, state, room=1, thread=null, before=null, panelName='', pageTrail=[]
let highlightReply=null, typingTimer, activityTrail=[]
let lookup={}, refreshId=0, waiter, target=null, endFeed=true, endThread=false, connected=false
let toastTimer, searchTimer, typingTime=0, savedView=[], wave=0
const person = id => lookup[id] || {id,name:'Member',avatar:0}
const channel = id => state.rooms.find(r=>r.id===id)
const isDM = r => !!(r.peer || r.groupDM)
const label = r => r.groupDM ? r.members.filter(id=>id!==me).map(id=>person(id).name).join(', ') :
  r.peer ? person(r.peer).name : '#'+r.name
const roomIcon = r => r.groupDM?'people':r.creator||r.peer?'lock':'hash'
const roomPeople = r => {
  const ids=r.members || (r.peer?[me,r.peer]:null)
  return ids ? ids.map(person) : state.people.filter(p=>!p.bot)
}
const online = id => state.online.includes(id)
const ids = s => s ? s.split(',').map(Number) : []
const current = () => channel(room)
const bottom = el => el.scrollHeight-el.scrollTop-el.clientHeight<65
const btn = (act, type, title, value='', cls='') => `<button class="icon ${cls}" data-act="${act}" data-id="${value}" title="${esc(title)}" aria-label="${esc(title)}">${icon(type)}</button>`
const line = (act, type, title, value='', cls='') => `<button data-act="${act}" class="row ${cls}" data-id="${value}">${icon(type)}<span>${esc(title)}</span></button>`
function initials(p,size) {
  const words=p.name.trim().split(/\s+/)
  const first=word=>Array.from(word)[0]||''
  const text=first(words[0])+(words.length>1?first(words.at(-1)):'')
  // Match Darude's generated avatar color even when offline.
  let hash=0
  for (const ch of p.darudeId || p.apiHandle || String(p.id)) hash=(hash*31+ch.charCodeAt(0))>>>0
  return `<span class="portrait initials" aria-hidden="true" style="--size:${size}px;--hue:${hash%360}">${esc(text.toUpperCase()||'?')}</span>`
}
function avatar(p,size) {
  if (state.local || p.bot) return portrait(p.avatar,size)
  const key=p.apiHandle || p.darudeId
  if (!connected || !key) return initials(p,size)
  const path=(p.apiHandle?'by-handle/':'')+encodeURIComponent(key)
  return `<img class="portrait" alt="" width="${size}" height="${size}" data-member="${p.id}" src="./_darude/avatar/${path}.webp">`
}
document.addEventListener('error',({target})=>{
  if (target.matches?.('img.portrait')) target.outerHTML=initials(person(target.dataset.member),target.width)
},true)
const badge = p => p.apiHandle?`<span class="agent-badge" title="@${esc(p.apiHandle)}">Agent</span>`:p.bot?'<span class="agent-badge">Agent</span>':''
const faces = (id,size=34,status=false) => `<span class="face">${avatar(person(id),size)}${status&&!person(id).apiHandle?`<i class="status ${online(id)?'online':''}"></i>`:''}</span>`
function paint(el, html) {
  if (el && el._html!==html) {el.innerHTML=html;el._html=html}
}
function dateTitle(ms) {
  let now=new Date(), then=new Date(ms)
  if (then.toDateString()===now.toDateString()) return 'Today'
  now.setDate(now.getDate()-1)
  if (then.toDateString()===now.toDateString()) return 'Yesterday'
  return monthDay.format(ms)+(then.getFullYear()!==now.getFullYear()?` ${then.getFullYear()}`:'')
}
function toast(text) {
  clearTimeout(toastTimer)
  $('#toast').textContent=text
  toastTimer=setTimeout(()=>$('#toast').textContent='',3400)
}
async function api(op, data={}, signal) {
  const request={op,me,syncKey,...data}
  const raw=op==='send' && data.file?.blob
  if (raw) request.file={name:data.file.name}
  const json=JSON.stringify(request)
  const body=raw?new Blob([json,'\n',raw]):json
  const headers={'Content-Type':raw?'application/octet-stream':'application/json'}
  const res=await fetch('./api',{method:'POST',signal,headers,body})
  if (res.redirected || !res.headers.get('content-type')?.startsWith('application/json')) {
    const status=res.redirected ? 401 : res.status
    throw Object.assign(new Error('Reconnect to your workspace to continue'),{status})
  }
  const value=await res.json()
  if (!res.ok) throw Object.assign(new Error(value.error||'Request failed'),{status:res.status})
  return value
}
function report(e) {
  if (e.name==='AbortError') return
  if (modal.open && $('#error')) $('#error').textContent=e.message
  else toast(e.message)
}
function setConnection(ok) {
  if (!ok) {
    calls.leave()
    paint($('#call-banner'),'')
    $('#call-banner').hidden=true
  }
  connected=ok
  document.body.classList.toggle('offline',!ok)
  if (state) account()
  statusLine()
}
async function begin(invite) {
  try {
    await loadDevice(await api('join',{invite}))
    modal.close()
    openHash()
  } catch(e) {
    if (e instanceof TypeError) {
      const identity=await storedAccount().catch(()=>null)
      if (identity) {
        await loadDevice(identity,true)
        const recent=await record(t=>t.get('recent'))
        if (!location.hash && recent) history.replaceState(null,'',`#room/${recent.room}`)
        modal.close()
        openHash()
        return
      }
    }
    if ([401,403,409].includes(e.status)) {
      const previous=await storedAccount().catch(()=>null)
      if (previous) await clearLocal(previous.key)
    }
    if (e.status===401) {
      form('Join Relay','join',`<label>Workspace invite code<input name="invite" required type="password" autocomplete="off"></label>`, 'Join workspace',false)
      if (invite) $('#error').textContent='That invite code didn’t match.'
    } else {
      form('Can’t connect to Relay','join',`<p>${esc(e.message)}</p>`,'Try again',false)
    }
  }
}
function refresh() {
  const id=++refreshId
  waiter?.abort()
  waiter=new AbortController()
  follow(id,waiter.signal)
}
async function follow(id,signal) {
  while (id===refreshId) {
    try {
      const next=await api('state',{room,parent:thread,before},signal)
      if (id!==refreshId) return
      // Keep recent jumps on the live timeline. Only page back when the
      // destination predates the current window.
      if (target && !before && next.more && target<next.feed[0].id) {
        before=target+1
        continue
      }
      if (state?.rooms.some(r=>r.creator && !next.rooms.some(n=>n.id===r.id))) {
        // Close any open search, attachment or member picker for a lost room.
        modal.close()
        modal.replaceChildren()
        closePopup()
        savedView=[]
        paint(detail,'')
      }
      // Resolve invitations only against a fresh, membership-filtered
      // snapshot. A cached or expired invitation cannot start a new call.
      const incoming=location.hash.match(/^#call\/([0-9a-f-]{36})$/)?.[1]
      if (incoming) {
        const destination=Number(Object.keys(next.callIds||{}).find(k=>next.callIds[k]===incoming))
        if (destination && destination!==room) {go(destination,null,null,false);return}
        history.replaceState(null,'',`#room/${room}`)
        if (!destination) toast('This call is no longer available.')
      }
      state=next
      lookup=Object.fromEntries(state.people.map(p=>[p.id,p]))
      setConnection(true)
      render()
      if (incoming && next.callIds?.[room]===incoming) calls.open(incoming)
      if (deviceOptIn) {
        await remember(next,room,thread,before)
        if (outbox.length) drain()
      }
      await api('wait',{version:state.version},signal)
    } catch(e) {
      if (id!==refreshId || e.name==='AbortError') return
      if (e.status===403 && room!==1) {go(1);toast('Conversation unavailable');return}
      if ([401,403,409].includes(e.status)) {
        calls.leave()
        if (deviceOptIn) await clearLocal()
        modal.close()
        paint(feed,'')
        paint(detail,'')
        sidebar.drawer(false)
        document.body.classList.add('locked')
        form('Reconnect to Relay','reload',`<p>${esc(e.message)}</p>`,'Reload',false)
        return
      }
      if (!(e instanceof TypeError)) console.error(e)
      setConnection(false)
      if (deviceOptIn) {
        const snapshot=await cached(room,thread).catch(()=>null)
        if (id!==refreshId) return
        if (snapshot) {
          state=snapshot
          lookup=Object.fromEntries(state.people.map(p=>[p.id,p]))
          account()
          statusLine()
          render()
        } else if (!state || !current()) {
          const last=await record(t=>t.get('recent')).catch(()=>null)
          if (last && last.room!==room) {go(last.room);return}
        }
      } else if (!state || !current() || !$('#composer textarea')) {
        paint(feed,'<p class="empty">Reconnect to open this conversation.</p>')
      }
      await new Promise(resolve=>setTimeout(resolve,2500))
    }
  }
}
function openHash() {
  const link=location.hash.match(/^#room\/(\d+)(?:\/(\d+))?(?:\/(\d+))?$/)
  go(Number(link?.[1])||1,Number(link?.[2])||null,Number(link?.[3])||null,false)
}
function go(next,parent=null,jump=null,push=true) {
  const changed=next!==room
  highlightReply=null
  sidebar.drawer(false)
  modal.close()
  closePopup()
  if (changed) {
    paint(feed,'')
    paint($('#composer'),'')
    paint($('#bar'),'')
    paint($('#call-banner'),'')
    $('#call-banner').hidden=true
  }
  if (changed || (jump && !state?.feed.some(m=>m.id===jump))) {
    pageTrail=[]
    before=null
  }
  room=next
  target=jump
  endFeed=changed || !parent || !!jump
  setPanel(parent?'thread':'',parent)
  const hash=`#room/${room}${parent?`/${parent}`:''}`
  if (push && hash!==location.hash) history.pushState(null,'',hash)
  refresh()
}
function setPanel(name, parent=null) {
  panelName=name
  activityTrail=[]
  thread=parent
  endThread=!!parent
  panel.hidden=!name
  calls.layout()
  paint(detail,'')
  paint($('#reply'),'')
  if (!name) return
  const title={thread:'Thread',pins:'Pinned messages',activity:'Activity',saved:'Saved',members:'Members'}[name]
  $('aside header').innerHTML=`<b>${title}</b>${btn('close-panel','x','Close panel')}`
}
function side(name) {
  if (thread) history.replaceState(null,'',`#room/${room}`)
  setPanel(name===panelName?'':name)
  render()
  refresh()
}
function account() {
  const p=person(me)
  paint($('#account'),`<button class="row" data-act="profile">${faces(me,35,true)}
    <span class="identity"><b>${esc(p.name)}</b><small>${connected?(state.edit?'Online':'View only'):'Reconnecting…'}</small></span>
    ${icon('more',21)}</button>`)
}
function navigation() {
  const total=state.rooms.reduce((n,r)=>n+r.unread,0)
  document.title=`${total?`(${total}) `:''}${label(current())} · Relay`
  const editable=state.edit
  $('.brand button').hidden=!editable
  paint($('.settings-link'),icon('bell',17)+'<span>Notifications & offline</span>')
  paint($('.brand button'), icon('pen',18))
  paint($('.search'),`${icon('search',17)} Search <kbd>${apple?'⌘':'Ctrl'} K</kbd>`)
  paint($('.links'),line('activity','activity','Activity','',panelName==='activity'?'picked':'')+
    line('saved','saved','Saved','',panelName==='saved'?'picked':''))
  const heading=(name,act,title)=>`<div class="section">${name}${editable?btn(act,'plus',title):''}</div>`
  const entry=r=>`<button class="row room ${r.id===room?'active':''} ${r.unread?'unread':''}" data-act="room" data-id="${r.id}" ${r.id===room?'aria-current="page"':''}>
    ${r.peer?faces(r.peer,23,true):icon(roomIcon(r),17)}<span title="${esc(label(r))}">${esc(isDM(r)?label(r):r.name)}</span>${r.peer?badge(person(r.peer)):''}
    ${calls.badge(r.id)}
    ${r.unread?`<em>${r.unread}</em>`:''}</button>`
  const dms=state.rooms.filter(isDM)
  paint($('#rooms'),sidebar.list(entry)+
    heading('Direct messages','new','New direct message')+dms.map(entry).join('')+
    (!dms.length?editable?line('new','plus','Start a conversation','','quiet'):'<small>No conversations</small>':'')+sidebar.archived(entry))
  const r=current(), members=[me,...roomPeople(r).filter(p=>p.id!==me).map(p=>p.id)]
  paint($('#bar'),`${btn('menu','menu','Open sidebar','','mobile')}
    <button class="title" data-act="${isDM(r)?'members':'topic'}" title="${esc(r.creator?'Private channel · '+label(r):label(r))}">
      ${r.peer?faces(r.peer,32,true):icon(roomIcon(r),21)}<strong>${esc(isDM(r)?label(r):r.name)}</strong>${r.peer?badge(person(r.peer)):''}${!isDM(r)?icon('down',15):''}
    </button>
    ${r.topic?`<span class="topic">${esc(r.topic)}</span>`:''}
    <div class="spacer"></div>
    <button class="roster" data-act="members" aria-label="Members" title="Members">${members.slice(0,3).map(id=>faces(id,26)).join('')}<b>${members.length}</b></button>
    ${calls.button(r)}
    ${state.local&&!r.archived&&!isDM(r)&&!r.creator?btn('agents','bot','Channel agents','',state.agents.length?'accent':''):''}
    ${btn('settings','bell','Notifications & offline','',r.alerts==='all'?'accent':'')}
    ${btn('pins','pin','Pinned messages','',panelName==='pins'?'accent':'')}${btn('search','search','Search workspace')}`)
}
function rich(body) {
  // Work on plain text, never parse or interpolate a user's HTML.
  const tokens=body.split(/(```[\s\S]*?```|`[^`\n]+`|\*\*[^*\n]+\*\*|:[a-zA-Z0-9_-]{1,30}:|_[^_\n]+_|https?:\/\/[^\s<>"']+|#[\w-]+|@[\p{L}\d_-]+)/gu)
  return tokens.map((s,i)=>{
    if (!(i%2)) return esc(s)
    if (s.startsWith(':')) return customEmoji.image(s)
    if (s.startsWith('```')) return `<pre>${esc(s.slice(3,-3).trim())}</pre>`
    if (s.startsWith('`')) return `<code>${esc(s.slice(1,-1))}</code>`
    if (s.startsWith('**')) return `<strong>${customEmoji.expand(s.slice(2,-2))}</strong>`
    if (s.startsWith('_')) return `<i>${customEmoji.expand(s.slice(1,-1))}</i>`
    if (s.startsWith('http')) return `<a href="${esc(s)}" target="_blank" rel="noopener noreferrer">${esc(s)}</a>`
    if (s.startsWith('@')) return `<mark>${esc(s)}</mark>`
    const r=state.rooms.find(r=>r.name===s.slice(1))
    return r?`<button class="link" data-act="room" data-id="${r.id}">${esc(s)}</button>`:esc(s)
  }).join('')
}
function fileSize(size) {
  return size>=1048576?Number((size/1048576).toFixed(1))+' MB':Math.ceil(size/1024)+' KB'
}
function message(m, compact=false, inThread=false) {
  const time=shortTime.format(m.created)
  const reply=state.edit&&!current().archived&&!m.deleted
  const filename=esc(m.filename)
  const file=!m.filename?'':m.mime.startsWith('image/')?
    `<button class="preview" data-act="picture" data-id="${m.id}"><img alt="${filename}" src="./files/${m.id}"></button>`:
    `<a class="file" href="./files/${m.id}" download="${filename}">${icon('file',26)}<span>${filename}<small>${fileSize(m.size)}</small></span>${icon('arrow')}</a>`
  const reactions=m.reactions.map(r=>{
    const people=ids(r.people)
    return `<button data-act="react" data-id="${m.id}" data-emoji="${esc(r.emoji)}" class="react ${people.includes(me)?'mine':''}" title="${esc(people.map(i=>person(i).name).join(', '))}" ${!reply?'disabled':''}>${customEmoji.image(r.emoji)} <span>${people.length}</span></button>`
  }).join('')
  const info=m.pinned?`<div class="pin">${icon('pin',13)} Pinned</div>`:''
  const author=esc(person(m.author).name)
  return `<article tabindex="0" data-msg="${m.id}" class="${compact?'compact':''} ${m.pinned?'pinned':''}">
    ${info}
    <div class="pic">${compact?`<time>${time}</time>`:faces(m.author,38)}</div>
    <div class="content">
      ${compact?'':`<div class="by"><b>${author}</b>${badge(person(m.author))}<time title="${esc(new Date(m.created).toLocaleString())}">${time}</time>${m.saved?icon('saved',14):''}</div>`}
      <div class="body${customEmoji.jumbo(m.body)?' jumbo':''}">${m.deleted?'<i class="muted">Message deleted</i>':rich(m.body)}${m.edited&&!m.deleted?'<small> (edited)</small>':''}</div>
      ${linkCards.card(m)}
      ${m.agentStatus==='working'||(!inThread&&m.working)?'<div class="working">Agent is working…</div>':['busy','cancelled','interrupted'].includes(m.agentStatus)?'<small>Agent request '+esc(m.agentStatus)+'. Ask again to retry.</small>':''}
      ${connected?file:filename?`<small>${filename} · Reconnect to open</small>`:''}${reactions?`<div class="reactions">${reactions}${reply?btn('react-menu','smile','Add reaction',m.id):''}</div>`:''}
      ${!inThread && m.replies?`<button class="replies" data-act="thread" data-id="${m.id}">
        ${ids(m.faces).slice(0,3).map(id=>faces(id,21)).join('')} <b>${m.replies} ${m.replies===1?'reply':'replies'}</b><small>${shortTime.format(m.latest)}</small>${icon('right',13)}</button>`:''}
    </div>
    ${!m.deleted?`<div class="actions">
      ${reply?btn('react-menu','smile','Add reaction',m.id):''}
      ${!inThread?btn('thread','chat','Open thread',m.id):''}
      ${btn('save','saved',m.saved?'Remove from saved':'Save message',m.id,m.saved?'accent':'')}
      ${btn('actions','more','More actions',m.id)}
    </div>`:''}
  </article>`
}
function messages(rows,inThread=false) {
  return rows.map((m,i)=>{
    const prev=rows[i-1]
    const date=dateTitle(m.created), day=!prev||dateTitle(prev.created)!==date
    const group=!day && !m.pinned&&!prev.pinned&&!m.saved && prev.author===m.author && m.created-prev.created<180000 && !(inThread&&i===1)
    const divider=inThread?i===1?`<div class="divider">${rows.length-1} ${rows.length===2?'reply':'replies'}</div>`:'':
      day?`<div class="date"><span>${date}</span></div>`:''
    return divider+message(m,group,inThread)
  }).join('')
}
function intro() {
  const r=current()
  const art=r.peer?faces(r.peer,82):r.groupDM||r.creator?`<div class="room-art">${icon(roomIcon(r),38)}</div>`:'<img src="./welcome.svg" alt="">'
  const title=isDM(r)?esc(label(r)):`Welcome to ${esc(label(r))}`
  const text=r.groupDM?'Only the people in this group can read these messages. A different group has its own history.':
    r.creator?'This channel is private. Only members can see it and read its history.':
    r.peer?`Only you and ${esc(label(r))} can read this conversation.`:
    room===1?'A space for the whole team. Share an update, ask a question, or just say hello.':'This channel is open to everyone in this workspace.'
  const invite=r.creator?`<button data-act="members">${icon('people',17)} Members</button>`:
    `<button data-act="invite">${icon('invite',17)} Invite people</button>`
  return `<section class="welcome">${art}<h1>${title}</h1><p>${text}</p>
    ${state.edit&&!r.archived&&!isDM(r)?`<div>${invite}<button data-act="hello">${icon('chat',17)} Say hello</button></div>`:''}</section>`
}


const inputs = new Map()
function draftKey(parent) {return `relay:${location.pathname}:${syncKey}:${room}:${parent||0}`}
function draft(parent) {
  const key=draftKey(parent)
  if (!inputs.has(key)) {
    let body=''
    try {body=sessionStorage.getItem(key)||''} catch {}
    inputs.set(key,{body,file:null})
  }
  return inputs.get(key)
}
function resize(text) {
  text.style.height='auto'
  text.style.height=Math.min(text.scrollHeight,165)+'px'
}
function pendingMessages(parent) {
  return outbox.filter(m=>m.room===room&&m.parent===parent&&(!connected||m.error)).map(m=>
    `<article class="pending"><div class="pic">${faces(me,38)}</div><div class="content">
      <div class="by"><b>${esc(person(me).name)}</b><time>${shortTime.format(m.created)}</time></div>
      <div class="body">${rich(m.body)}</div>${m.file?`<small>${esc(m.file.name)}</small>`:''}
      <button class="working" data-act="outbox">${m.error?'Review failed message':'Waiting for connection'}</button>
    </div></article>`).join('')
}
function compose(box,parent) {
  if (current().archived) {
    const restore=!parent && connected && state.canArchive?'<button class="link" data-act="archive">Restore</button>':''
    paint(box,`<div class="readonly">${icon('archive',16)} Archived · Read-only ${restore}</div>`)
    return
  }
  if (!state.edit) {
    paint(box,'<div class="readonly">'+icon('lock',15)+' You have view-only access</div>')
    return
  }
  const key=draftKey(parent)
  if (box.querySelector('.compose')?.dataset.key===key) return
  const name=esc(label(current()))
  const ph=parent?'Reply in thread':`Message ${name}`
  paint(box,`<div class="compose" data-parent="${parent||0}" data-key="${key}">
    <div class="format" hidden>
      <button data-act="wrap" data-wrap="**" title="Bold"><b>B</b></button>
      <button data-act="wrap" data-wrap="_" title="Italic"><i>I</i></button>
      <button data-act="wrap" data-wrap="\`" title="Inline code">&lt;/&gt;</button>
      <button data-act="wrap" data-wrap="\`\`\`" title="Code block">{ }</button>
    </div>
    <div class="attachment"></div>
    <textarea rows="1" aria-label="${ph}" aria-autocomplete="list" placeholder="${ph}" maxlength="8000"></textarea>
    <div class="tools">
      ${btn('attach','plus','Attach file','','attach')}<input type="file" hidden>
      <span class="split"></span><button data-act="format" title="Formatting" aria-label="Formatting" class="icon">Aa</button>
      ${btn('emoji','smile','Emoji')}${btn('mention','at','Mention someone')}
      <div class="spacer"></div>${btn('send','send','Send message','','send')}
    </div>
  </div><div class="hint"></div>`)
  const text=$('textarea',box)
  text.value=draft(parent).body
  resize(text)
  composerState($('.compose',box))
}
function composerState(box) {
  const d=draft(Number(box.dataset.parent))
  const text=$('textarea',box)
  text.disabled=!!d.sending
  $('.attach',box).disabled=d.sending
  $('.send',box).disabled=d.sending||(!d.body.trim()&&!d.file)
  paint($('.attachment',box),d.file?`<span>${icon('clip',16)} ${esc(d.file.name)} · ${fileSize(d.file.blob.size)} ${d.sending?'Sending…':btn('remove-file','x','Remove attachment')}</span>`:'')
}
function changed(text) {
  const box=text.closest('.compose')
  const d=draft(Number(box.dataset.parent))
  d.body=text.value
  d.nonce=null
  resize(text)
  composerState(box)
  try {sessionStorage.setItem(box.dataset.key,d.body)} catch {}
  if (connected && Date.now()-typingTime>1800 && d.body.trim()) {
    typingTime=Date.now()
    api('typing',{room}).catch(()=>{})
  }
}
function insert(box,value,wrap=false) {
  const text=$('textarea',box)
  const a=text.selectionStart,b=text.selectionEnd
  text.setRangeText(wrap?value+text.value.slice(a,b)+value:value,a,b,'end')
  if (wrap) text.setSelectionRange(a+value.length,b+value.length)
  text.focus()
  changed(text)
}
// Use the same room roster and insertion path for the @ button and typing.
// Channel models only respond to a leading mention. Darude agents are members.
const mentionPattern=/(?:^|[\s([{"'“‘,;:!?])@([\p{L}\p{N}\p{M}_-]*)$/u
function mentionChoices(query,leading) {
  const people=roomPeople(current()).filter(p=>p.id!==me&&!p.bot)
  const agents=leading?state.agents.filter(a=>a.shared||state.owner)
    .map(a=>({...person(a.bot),mentionHandle:a.handle})):[]
  const matches=[]
  for (const p of [...people,...agents]) {
    const handle=p.apiHandle||p.mentionHandle||p.name.trim().replace(/\s+/g,'_')
    const name=p.name.toLowerCase(), key=handle.toLowerCase()
    if (!key.includes(query)&&!name.includes(query)) continue
    const rank=key===query?0:key.startsWith(query)||name.startsWith(query)?1:2
    matches.push({p,handle,rank})
  }
  return matches.sort((a,b)=>a.rank-b.rank).map(({p,handle})=>({
    id:p.id, token:'@'+handle,
    html:`${faces(p.id,32,!p.bot)}<span class="mention-name">${esc(p.name)}<small>@${esc(handle)}</small></span>${badge(p)}`
  }))
}

let completing
function suggest(input) {
  const end=input.selectionStart, prefix=input.value.slice(0,end)
  const mention=!/https?:\/\/\S*$/i.test(prefix)&&prefix.match(mentionPattern)
  const match=mention||prefix.match(/(?:^|\s):([a-zA-Z0-9_-]{1,30})$/)
  if (!match || end!==input.selectionEnd || prefix.split('`').length%2===0) {
    if (completing) closePopup()
    return
  }
  const query=match[1].toLowerCase(), start=end-match[1].length-1
  const choices=mention?mentionChoices(query,!prefix.slice(0,start).trim()):customEmoji.choices(query)
  if (!choices.length) return closePopup()
  const kind=mention?'mention':'emoji'
  const html=`<div id="suggestions" class="${kind}-suggest" role="listbox" aria-label="${mention?'Mention someone':'Custom emoji'}">
    ${choices.map(({id,html,token},i)=>`<button id="suggestion-${i}" role="option" tabindex="-1" aria-selected="false"
      class="row" data-act="insert" data-id="${id||0}" data-token="${esc(token)}" data-start="${start}" data-end="${end}">${html}</button>`).join('')}
  </div>`
  // Keep the keyboard selection and scroll position on live room updates.
  if (completing?.input===input && completing.html===html) return
  const selected=completing?.input===input && completing.prefix===prefix && $('[aria-selected=true]',popup)?.dataset.token
  pop(input,html)
  completing={input,html,prefix}
  input.setAttribute('aria-controls','suggestions')
  const index=selected?choices.findIndex(c=>c.token===selected):0
  selectSuggestion($('#suggestions').children[Math.max(0,index)])
}
function selectSuggestion(option) {
  $('[aria-selected=true]',popup)?.setAttribute('aria-selected','false')
  option.setAttribute('aria-selected','true')
  completing.input.setAttribute('aria-activedescendant',option.id)
  option.scrollIntoView({block:'nearest'})
}
function startMention(box) {
  const input=$('textarea',box)
  if (input.disabled) return
  const prefix=input.value.slice(0,input.selectionStart)
  if (!mentionPattern.test(prefix)) insert(box,/\S$/.test(prefix)?' @':'@')
  input.focus()
  suggest(input)
}
function suggestionKey(e) {
  if (e.target!==completing?.input) return false
  const selected=$('[aria-selected=true]',popup)
  if (e.key==='ArrowDown'||e.key==='ArrowUp') {
    const next=e.key==='ArrowDown'?selected.nextElementSibling||selected.parentNode.firstElementChild:
      selected.previousElementSibling||selected.parentNode.lastElementChild
    selectSuggestion(next)
  } else if ((e.key==='Tab'||e.key==='Enter')&&!e.shiftKey) {
    selected.click()
  } else if (e.key==='Escape') {
    closePopup()
  } else {
    if (['ArrowLeft','ArrowRight','Home','End','Enter','Tab'].includes(e.key)) closePopup()
    return false
  }
  e.preventDefault()
  return true
}
async function send(box) {
  const parent=Number(box.dataset.parent)||null
  const d=draft(parent), key=box.dataset.key
  if (d.sending||(!d.file&&!d.body.trim())) return
  const text=$('textarea',box)
  d.sending=true
  d.nonce ||= crypto.randomUUID?.() || Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-')
  composerState(box)
  try {
    const outgoing={room,parent,nonce:d.nonce,body:d.body,file:d.file}
    if (state.local) {
      const handle=d.body.trim().match(/^@([a-z0-9_-]+)[,:]?(?:\s|$)/i)?.[1]?.toLowerCase()
      const agent=state.agents.find(a=>a.handle===handle)
      if (agent && !state.owner && !agent.shared) throw new Error('Only the owner can ask this agent')
      outgoing.agentTarget=agent?.bot||0
    }
    if (deviceOptIn) await queueMessage(outgoing)
    else await api('send',outgoing)
    d.body='';d.file=null;d.nonce=null
    try {sessionStorage.removeItem(key)} catch {}
    if (box.isConnected) {
      text.value=''
      resize(text)
      if (!parent) {endFeed=true;before=null;pageTrail=[]}
      else endThread=true
    }
    refresh()
  } catch(e) {toast(`${e.message}. Your draft is still here.`)}
  finally {
    d.sending=false
    if (box.isConnected) {composerState(box); if (!mobile.matches) text.focus()}
  }
}
function pickAttachment(box) {
  // A generic Android chooser often omits the photo library. Give each
  // source its own native control, and keep direct file access on desktop.
  if (!matchMedia('(pointer: coarse)').matches && !(mobile.matches && navigator.maxTouchPoints)) {
    $('input[type=file]',box).click()
    return
  }
  const sources = [
    ['Photos & videos','gallery','image/*,video/*'],
    ['Files','folder'],
    ['Take photo','still','image/*',true],
    ['Record video','camera','video/*',true],
  ]
  show('Add attachment',`<div class="attachment-sources">
    ${sources.map(([label,symbol,accept,capture])=>`<label>
      ${icon(symbol,24)}${label}
      <input type="file" aria-label="${label}" ${accept?`accept="${accept}"`:''} ${capture?'capture="environment"':''}>
    </label>`).join('')}
    <small>One file up to 100 MB</small>
  </div>`)
  $('.attachment-sources',modal).onchange = event=>{
    const input = event.target
    const file = input.files?.[0]
    if (!file) return
    input.value = ''
    modal.close()
    attach(box,file)
  }
}
function attach(box,file) {
  if (!file || !box) return
  if (!file.size || file.size>100*1024*1024) return toast('Choose a nonempty file up to 100 MB')
  const d=draft(Number(box.dataset.parent))
  if (!box.isConnected || d.sending) return
  // Blob parts stream directly through fetch and survive IndexedDB queueing.
  d.file={name:file.name,blob:file.slice()}
  d.nonce=null
  composerState(box)
  $('textarea',box).focus()
}
function render() {
  if (!state || !current()) return
  customEmoji.update()
  navigation()
  calls.layout()
  calls.banner()
  compose($('#composer'),null)
  const typers=state.typing.map(id=>person(id).name)
  clearTimeout(typingTimer)
  if (typers.length) typingTimer=setTimeout(()=>$('#composer .hint')?.replaceChildren(),4500)
  $('#composer .hint')?.replaceChildren(document.createTextNode(typers.length?
    `${typers.join(', ')} ${typers.length===1?'is':'are'} typing…`:''))
  const stay=endFeed||bottom(feed), stick=endThread||bottom(detail)
  const back=state.more?'<button class="page" data-act="older">Earlier messages</button>':''
  const forward=before?'<button class="page" data-act="later">Newer messages ↓</button>':''
  const pending=pendingMessages(null)
  const timeline=state.offlineMiss?'<p class="empty">No saved messages here yet. Open this conversation online to keep a copy.</p>':state.feed.length?back+messages(state.feed)+forward:before?forward:pending?'':intro()
  linkCards.paintMessages(feed,timeline+pending)
  if (target) {
    const el=$(`[data-msg="${target}"]`,feed)
    if (el) {el.scrollIntoView({block:'center'});el.classList.add('flash')}
    target=null
  } else if (stay) feed.scrollTop=feed.scrollHeight
  endFeed=false
  if (panelName==='thread') {
    if (state.thread.length) {
      linkCards.paintMessages(detail,messages(state.thread,true)+pendingMessages(thread))
      compose($('#reply'),thread)
      const highlight=highlightReply && $(`[data-msg="${highlightReply}"]`,detail)
      if (highlight) {
        highlight.scrollIntoView({block:'center'})
        highlight.classList.add('flash')
      } else if (stick) detail.scrollTop=detail.scrollHeight
      highlightReply=null
      endThread=false
    } else {
      paint(detail,state.threadMiss?'<p class="empty">Open this thread online to save a copy.</p>':'<p class="empty">This thread is no longer available.</p>')
      paint($('#reply'),'')
    }
  } else if (panelName==='members') {
    const r=current()
    const manage=state.edit && r.creator===me
    const info=r.creator?`<div class="room-note">${icon('lock',16)} Private channel · Created by ${esc(person(r.creator).name)}</div>`:
      r.groupDM?`<div class="room-note">${icon('people',16)} Group message · ${r.members.length} people</div>`:''
    let action=''
    if (state.edit && !isDM(r)) {
      if (!r.creator) action=line('invite','invite','Invite people')
      else if (!manage) action=line('remove-member','x','Leave channel',me,'danger')
      else if (!r.archived) action=line('add-member','invite','Add a member','','accent')
    }
    paint(detail,info+action+peopleList(roomPeople(r),manage))
  } else if (panelName && connected) loadList(panelName)
  else if(panelName) paint(detail,'<p class="empty">Reconnect to refresh this list.</p>')
  if (completing) {
    if (completing.input.isConnected) suggest(completing.input)
    else closePopup()
  }
  read()
}
function peopleList(members,manage=false) {
  const remove=p=>manage && p.id!==me?btn('remove-member','x','Remove '+p.name,p.id):''
  return members.filter(p=>!p.bot).map(p=>`<div class="member-line"><button class="row member" data-act="${p.id===me?'profile':'direct'}" data-id="${p.id}" ${!state.edit&&p.id!==me?'disabled':''}>
    ${faces(p.id,36,true)}<span>${esc(p.name)}${p.id===me?' (you)':''}</span>${badge(p)}${p.id!==me&&state.edit?icon('chat',17):''}</button>${remove(p)}</div>`).join('')
}
function results(list) {
  return list.filter(m=>channel(m.room)).map(m=>`<button class="result" data-act="jump" data-id="${m.id}" data-room="${m.room}" data-parent="${m.parent||0}">
    <small>${esc(label(channel(m.room)))}${channel(m.room).archived?' · Archived':''} · ${dateTitle(m.created)} · ${shortTime.format(m.created)}</small>
    <div>${faces(m.author,24)}<b>${esc(person(m.author).name)}</b></div>
    <p>${m.body?customEmoji.expand(m.body):esc(m.filename||'Message deleted')}</p>
    ${m.replies?`<strong>${m.replies} ${m.replies===1?'reply':'replies'}</strong>`:''}</button>`).join('')
}
function activityFeed({events,more}) {
  let day='', html=activityTrail.length?'<button class="page" data-act="newer-activity">Newer activity ↑</button>':''
  for (const e of events) {
    const r=channel(e.room)
    if (!r) continue
    const date=dateTitle(e.created)
    if (date!==day) {
      html+=`<div class="date">${date}</div>`
      day=date
    }
    const own=e.actor===me
    const who=own?'You':esc(person(e.actor).name)
    const verbs={sent:e.parent?'replied':isDM(r)?'sent a message':'posted',
      mention:'mentioned you',dm:r.groupDM?'messaged the group':'messaged you',
      reply:'replied in a thread',reaction:own?'reacted':'reacted to your message'}
    const symbol={sent:e.parent?'thread':'send',mention:'at',dm:'chat',reply:'thread'}[e.kind]
    const mark=e.emoji?customEmoji.image(e.emoji):icon(symbol,13)
    const context=e.kind==='reaction' && e.author!==me?`<b>${esc(person(e.author).name)}</b> · `:''
    const preview=e.body?customEmoji.expand(e.body):esc(e.filename)
    html+=`<button class="event ${e.kind}" data-act="jump" data-id="${e.id}" data-room="${r.id}" data-parent="${e.parent||0}">
      <span class="event-avatar">${faces(e.actor,34)}<span class="event-mark">${mark}</span></span>
      <span class="event-content">
        <span class="event-heading"><span><b>${who}</b> ${verbs[e.kind]}</span>
          <time title="${esc(new Date(e.created).toLocaleString())}">${shortTime.format(e.created)}</time></span>
        <span class="event-room">${icon(isDM(r)?'chat':roomIcon(r),13)}<span>${esc(isDM(r)?label(r):r.name)}${r.archived?' · Archived':''}</span></span>
        <span class="event-preview">${context}${preview}</span>
      </span></button>`
  }
  if (more) html+=`<button class="page" data-act="older-activity" data-id="${events.at(-1).seq}">Older activity ↓</button>`
  return html||'<p class="empty">Your messages, mentions, DMs, thread replies and reactions will appear here.</p>'
}
async function loadList(kind) {
  const id=++wave
  try {
    const rows=kind==='activity'?await api('activity',{before:activityTrail.at(-1)}):await api('find',{room,kind})
    if (id!==wave||panelName!==kind||!connected) return
    if (kind==='activity') return paint(detail,activityFeed(rows))
    savedView=rows
    const hint={saved:'Bookmark a message to keep it here.',pins:'Pin a message to share it with this conversation.'}
    paint(detail,results(rows)||`<p class="empty">${hint[kind]}</p>`)
  } catch(e){report(e)}
}
async function search() {
  const q=$('#query')?.value.trim()||''
  const box=$('#matches')
  const matches=state.rooms.filter(r=>label(r).toLowerCase().includes(q.toLowerCase()))
  const rooms=matches.map(r=>line('room',r.archived?'archive':roomIcon(r),isDM(r)?label(r):r.name+(r.archived?' · Archived':''),r.id)).join('')
  paint(box,rooms)
  if (!q) return
  try {
    const rows=await api('find',{kind:'search',room,query:q})
    if ($('#query')?.value.trim()!==q) return
    paint(box,(rooms+results(rows))||'<p class="empty">No matching channels or messages.</p>')
  } catch(e){report(e)}
}
let reading=''
function read() {
  const showJump=state && current() && !before && current().unread && !bottom(feed)
  $('#latest').hidden=!showJump
  if (showJump) $('#latest').textContent='New messages ↓'
  if (!connected || !state || !current() || before || document.hidden || !bottom(feed) || (mobile.matches&&(!panel.hidden||sidebar.open()))) return
  const r=current()
  const key=`${room}:${r.last}`
  if (r.unread && reading!==key) {
    reading=key
    api('read',{room,through:r.last}).catch(()=>reading='')
  }
}
function show(title,body,canClose=true) {
  closePopup()
  modal.innerHTML=`<header><b>${esc(title)}</b>${canClose?btn('close','x','Close'):''}</header>${body}`
  modal.dataset.fixed=canClose?'':'yes'
  if (!modal.open) modal.showModal()
  const focus=$('[autofocus]',modal)||$('input:not([type=hidden],[type=file],[hidden]),textarea',modal)
  focus?.focus()
}
function form(title,kind,fields,submit,canClose=true) {
  show(title,`<form data-kind="${kind}">${fields}<div id="error" role="alert"></div>
    <footer>${canClose?'<button type="button" data-act="close">Cancel</button>':''}<button class="primary">${submit}</button></footer></form>`,canClose)
}
let destination
function pop(el,html) {
  closePopup()
  destination=el.closest('.compose')
  popup.innerHTML=html
  popup.hidden=false
  popup.scrollTop=0
  positionPopup(el)
}
function positionPopup(el) {
  const anchor=el.matches('textarea')?el.closest('.compose'):el
  const b=anchor.getBoundingClientRect()
  popup.style.maxHeight=anchor!==el?Math.max(60,Math.min(300,b.top-16))+'px':''
  const y=b.top-popup.offsetHeight-7
  popup.style.top=Math.max(8,y>8?y:Math.min(innerHeight-popup.offsetHeight-8,b.bottom+7))+'px'
  popup.style.left=Math.max(8,Math.min(innerWidth-popup.offsetWidth-8,b.left))+'px'
}
function closePopup() {
  if (completing) {
    completing.input.removeAttribute('aria-controls')
    completing.input.removeAttribute('aria-activedescendant')
    completing=null
    popup.replaceChildren()
  }
  popup.hidden=true
}
function profile() {
  const p=person(me)
  const theme=line('theme',document.body.classList.contains('dark')?'sun':'moon',document.body.classList.contains('dark')?'Light theme':'Dark theme')
  if (!state.local) return show('Your profile',`<div class="pad">${peopleList([p])}<p>Your name and avatar come from Darude.</p>${theme}</div>`)
  form('Your profile','profile',`<label>Display name<input name="name" required maxlength="40" value="${esc(p.name)}"></label>
    <div class="avatars">${Array.from({length:8},(_,i)=>`<label><input aria-label="Portrait ${i+1}" type="radio" name="avatar" value="${i}" ${i===p.avatar?'checked':''}>${portrait(i,40)}</label>`).join('')}</div>
    <div class="theme">${theme.replace('<button','<button type="button"')}</div>`,'Save changes')
}
function chooseMember() {
  const others=state.people.filter(p=>!p.bot&&p.id!==me)
  show('New message',`<div class="pad">${line('group','people','New group message','','group-link')}
    ${others.length?peopleList(others):'<p>People will appear here once they open this workspace.</p>'}
    ${line('invite','invite','Invite people')}${line('channel','hash','Create a channel')}</div>`)
}
function memberPicker(exclude=[me],single=false) {
  const people=state.people.filter(p=>!p.bot&&!exclude.includes(p.id))
  if (!people.length) return '<p class="room-note">No other workspace members available.</p>'
  return `<div class="member-picker">
    <input type="search" aria-label="Find people" placeholder="Find people" autocomplete="off">
    <div class="choices">${people.map(p=>`<label class="row" data-person="${p.id}">
      ${faces(p.id,30,true)}<span>${esc(p.name)}${p.apiHandle?` <small>@${esc(p.apiHandle)}</small>`:''}</span>${badge(p)}
      <input type="${single?'radio':'checkbox'}" name="${single?'person':'members'}" value="${p.id}" ${single?'required':''}>
    </label>`).join('')}<p hidden>No matching people</p></div>
    ${single?'':'<small aria-live="polite">You’re included automatically</small>'}
  </div>`
}
function filterPicker(input) {
  const q=input.value.toLowerCase().trim()
  const list=input.nextElementSibling
  for (const row of $$('label',list)) {
    const p=person(row.dataset.person)
    row.hidden=![p.name,p.apiHandle&&'@'+p.apiHandle].some(v=>v?.toLowerCase().includes(q))
  }
  $('p',list).hidden=!!$('label:not([hidden])',list)
}
function invite() {
  const local=['localhost','127.0.0.1','[::1]'].includes(location.hostname)
  const description=state.local?(local?'This workspace is running locally. Open the address in another browser profile on this computer to join. For other devices, configure a network address and invite code on the server.':'Share this address and the workspace invite code with your team.'):
    'Open Share in Darude for this grain. Choose edit access for teammates who can post, or view access for readers. Workspace access includes public channels. Private channels require a separate invitation.'
  show('Invite people',`<div class="pad"><p>${description}</p>${state.local?`<input readonly aria-label="Workspace address" value="${esc(location.origin+location.pathname)}"><button class="primary" data-act="copy-address">${icon('copy')} Copy address</button>`:''}</div>`)
}


function byId(id) {return [...state.feed,...state.thread,...savedView].find(m=>m.id===id)}
async function act(el) {
  const action=el.dataset.act, id=Number(el.dataset.id)
  const box=el.closest('.compose')
  if (!el.closest('#popup') || !['emoji','mention'].includes(action)) closePopup()
  if (!state && !['close','reload'].includes(action)) return
  if (!connected && ['agents','save','pin','edit','delete','preview','removePreview','react','channel','direct','group','add-member','remove-member','search','new','older','later','topic','organize','archive'].includes(action)) return toast('Reconnect to use this action.')
  switch(action) {
    case 'close': modal.close();break
    case 'call': calls.open();break
    case 'menu': sidebar.drawer(!sidebar.open());read();break
    case 'organize': sidebar.organize();break
    case 'fold': await sidebar.fold(id);break
    case 'archives': sidebar.archives();break
    case 'room': go(id);break
    case 'jump': {
      const parent=Number(el.dataset.parent)
      go(Number(el.dataset.room),parent||null,parent||id)
      if (parent) highlightReply=id
      break
    }
    case 'older': pageTrail.push(before);before=state.feed[0].id;endFeed=true;refresh();break
    case 'later': before=pageTrail.pop()||null;endFeed=true;refresh();break
    case 'older-activity': case 'newer-activity':
      if (action==='older-activity') activityTrail.push(id)
      else activityTrail.pop()
      paint(detail,'')
      await loadList('activity')
      break
    case 'search':
      show('Search Relay','<div class="pad"><input type="search" id="query" placeholder="Search messages and channels" aria-label="Search messages and channels"><div id="matches"></div></div>')
      search()
      break
    case 'topic': {
      const r=current()
      const manage=state.canArchive?`<button type="button" data-act="archive" class="row archive-action">${icon('archive',17)} ${r.archived?'Restore':'Archive'} channel</button>`:''
      if (r.archived || !state.edit) return show(label(r),`<div class="pad"><p>${esc(r.topic||'No channel topic')}</p>${manage}</div>`)
      form(label(r),'topic',`<label>Channel topic<input maxlength="140" name="topic" value="${esc(r.topic)}"></label>${manage}`,'Save topic')
      break
    }
    case 'archive': {
      const r=current()
      const action=r.archived?'Restore':'Archive'
      const info=r.archived?'This channel will return to members’ channel lists. They can post and start calls again.':
        'This moves the channel to Archived for all members and ends any active call. Messages and files stay searchable and read-only until the channel is restored.'
      form(action+' '+label(r)+'?','archive',`<input type="hidden" name="archived" value="${!r.archived}"><p>${info}</p>`,action+' channel')
      break
    }
    case 'channel':
      form('New channel','channel',`<label>Name<input name="name" maxlength="48" required placeholder="e.g. design"></label><label>Topic <small>Optional</small><input name="topic" maxlength="140" placeholder="What’s this channel for?"></label>
        <label class="row privacy">${icon('lock',18)}<span>Private channel</span><input type="checkbox" name="private"></label>
        <p id="access">Everyone in this workspace can read this channel.</p>
        <div id="invited" hidden>${memberPicker()}</div>`,'Create channel')
      break
    case 'group':
      form('New group message','group',`<p>Choose at least two people. The same group shares one history. A different group starts a separate conversation.</p>${memberPicker()}`,'Open group')
      break
    case 'add-member': {
      const r=current()
      if (r.members.length===state.people.filter(p=>!p.bot).length) {
        show('Add a member','<p class="pad">Everyone in this workspace is already in the channel.</p>')
        break
      }
      form('Add to '+label(r),'membership',`<input type="hidden" name="add" value="yes"><p>New members can read all earlier messages and files in this private channel.</p>${memberPicker(r.members,true)}`,'Add member')
      break
    }
    case 'remove-member': {
      const leave=id===me
      const title=leave?'Leave '+label(current())+'?':'Remove '+person(id).name+'?'
      form(title,'membership',`<input type="hidden" name="person" value="${id}">
        <p>${leave?'You’ll':'They’ll'} lose access to this private channel and its calls. Previously downloaded copies may still exist.</p>`,leave?'Leave channel':'Remove member')
      break
    }
    case 'profile': profile();break
    case 'theme':
      document.body.classList.toggle('dark')
      try {localStorage.setItem('relay-theme',document.body.classList.contains('dark')?'dark':'light')} catch {}
      profile()
      break
    case 'invite': invite();break
    case 'copy-address':
      $('input',modal).select()
      if (navigator.clipboard) {await navigator.clipboard.writeText(location.origin+location.pathname);modal.close();toast('Workspace address copied')}
      break
    case 'new': chooseMember();break
    case 'direct': go((await api('direct',{person:id})).room);break
    case 'thread': go(room,id);break
    case 'close-panel': side('');break
    case 'pins': case 'members': case 'saved': case 'activity':
      sidebar.drawer(false)
      side(action)
      break
    case 'actions': {
      const m=byId(id)
      const editable=state.edit&&!current().archived
      pop(el,line('copy','copy','Copy message',id)+(editable?linkCards.actions(m):'')+(editable?line('pin','pin',m.pinned?'Unpin message':'Pin message',id):'')+
        (editable&&m.author===me?line('edit','pen','Edit message',id)+line('delete','trash','Delete message',id,'danger'):''))
      break
    }
    case 'copy':
      if (navigator.clipboard) {await navigator.clipboard.writeText(byId(id).body);toast('Copied')}
      else {show('Copy message',`<div class="pad"><textarea readonly>${esc(byId(id).body)}</textarea></div>`);$('textarea',modal).select()}
      break
    case 'preview': linkCards.confirm(byId(id));break
    case 'removePreview': await api(action,{id});refresh();break
    case 'picture':
      show(byId(id).filename,`<a href="./files/${id}" download="${esc(byId(id).filename)}"><img class="large" alt="Download image" src="./files/${id}"></a>`)
      break
    case 'edit': form('Edit message','edit',`<input name="id" type="hidden" value="${id}"><textarea rows="5" aria-label="Message" name="body" required maxlength="8000">${esc(byId(id).body)}</textarea>`,'Save changes');break
    case 'delete': form('Delete message?','delete',`<input name="id" type="hidden" value="${id}"><p>This removes your message and its attachment. Replies are preserved.</p>`,'Delete');break
    case 'react-menu': customEmoji.picker(el,id);break
    case 'pin':case 'save':case 'react':
      await api(action,{id,emoji:el.dataset.emoji})
      refresh()
      break
    case 'attach': pickAttachment(box);break
    case 'remove-file': {
      const d=draft(Number(box.dataset.parent))
      d.file=null;d.nonce=null;composerState(box)
      break
    }
    case 'latest': before=null;pageTrail=[];endFeed=true;refresh();break
    case 'hello': {
      const main=$('#composer .compose')
      if (!$('textarea',main).value) insert(main,'Hey everyone! 👋 ')
      else $('textarea',main).focus()
      break
    }
    case 'format': {
      const tools=$('.format',box)
      tools.hidden=!tools.hidden
      el.classList.toggle('accent',!tools.hidden)
      $('textarea',box).focus()
      break
    }
    case 'wrap': insert(box,el.dataset.wrap,true);break
    case 'emoji': customEmoji.picker(el);break
    case 'add-emoji': customEmoji.add(id);break
    case 'manage-emoji': customEmoji.manage();break
    case 'remove-emoji': customEmoji.remove(id);break
    case 'mention': startMention(box);break
    case 'insert': {
      if (!destination?.isConnected) break
      const input=$('textarea',destination)
      const {token,emoji,start,end}=el.dataset
      if (token) {
        if (input.selectionStart!==Number(end)||input.selectionEnd!==Number(end)) break
        input.setSelectionRange(Number(start),Number(end))
      }
      const space=/^[\s,.!?;:)]/.test(input.value.slice(input.selectionEnd))?'':' '
      insert(destination,(token||emoji)+space)
      break
    }
    case 'send': await send(box);break
    default: await deviceAction(action,el,id)
  }
}
async function submit(form) {
  const fields=new FormData(form)
  const data=Object.fromEntries(fields)
  const kind=form.dataset.kind
  if (kind==='reload') {location.reload();return}
  if (kind==='join') return begin(data.invite)
  if (kind==='addEmoji') return customEmoji.upload(form,data)
  if (kind==='switch-call') {
    modal.close()
    calls.leave()
    calls.open()
    return
  }
  if (kind==='sidebar') data.layout=sidebar.draft(form)
  if (kind==='archive') data.archived=data.archived==='true'
  if (kind==='channel') data.private=fields.has('private')
  if (kind==='group'||kind==='channel') {
    data.members=kind==='group'||data.private?fields.getAll('members').map(Number):[]
    if (kind==='group' && data.members.length<2) throw new Error('Choose at least two other members.')
  }
  if (kind==='membership') {
    data.person=Number(data.person)
    data.add=fields.has('add')
  }
  if (data.id) data.id=Number(data.id)
  if (data.avatar) data.avatar=Number(data.avatar)
  const result=kind==='agent' ? await api('agents',{room,...data,shared:data.shared==='on'}) : await api(kind,{room,...data})
  modal.close()
  if (kind==='membership' && data.person===me) go(1)
  else if (result.room) go(result.room)
  else refresh()
}
// Keep the caret and on-screen keyboard in the composing field while picking.
popup.addEventListener('mousedown',e=>{if (completing) e.preventDefault()})
document.addEventListener('click',e=>{
  const el=e.target.closest('[data-act]')
  if (!el && e.target.closest('article') && !e.target.closest('a') && !window.getSelection()?.toString()) {
    e.target.closest('article').focus({preventScroll:true})
  }
  if (el) act(el).catch(report)
  else if (!popup.contains(e.target)) closePopup()
})
document.addEventListener('input',e=>{
  if (e.target.matches('.compose textarea')) {
    changed(e.target)
    if (!e.isComposing) suggest(e.target)
  }
  if (e.target.matches('.member-picker input[type=search]')) filterPicker(e.target)
  if (e.target.id==='query') {clearTimeout(searchTimer);searchTimer=setTimeout(search,140)}
})
document.addEventListener('compositionstart',()=>{if (completing) closePopup()})
document.addEventListener('compositionend',e=>{
  if (e.target.matches('.compose textarea')) suggest(e.target)
})
document.addEventListener('change',e=>{
  if (e.target.name==='private') {
    $('#invited').hidden=!e.target.checked
    $('#access').textContent=e.target.checked?
      'Only invited people can read this channel. You manage membership. New members can see earlier messages and files.':
      'Everyone in this workspace can read this channel.'
  }
  if (e.target.name==='members') {
    const picker=e.target.closest('.member-picker')
    const count=$$('input:checked',picker).length
    $('small[aria-live]',picker).textContent=count?`You + ${count} selected`:'You’re included automatically'
    $('#error').textContent=''
  }
  if (e.target.matches('.compose input[type=file]')) {attach(e.target.closest('.compose'),e.target.files[0]);e.target.value=''}
})
document.addEventListener('paste',e=>{
  if (e.target.matches('.compose textarea') && e.clipboardData.files.length) {
    e.preventDefault()
    attach(e.target.closest('.compose'),e.clipboardData.files[0])
  }
})
document.addEventListener('dragover',e=>{if (e.dataTransfer.types.includes('Files')) e.preventDefault()})
document.addEventListener('drop',e=>{
  if (e.dataTransfer.files.length) {
    e.preventDefault()
    if (!modal.open) attach($(e.target.closest('aside')?'#reply .compose':'#composer .compose'),e.dataTransfer.files[0])
  }
})
document.addEventListener('submit',e=>{
  e.preventDefault()
  const button=$('.primary',e.target)
  button.disabled=true
  submit(e.target).catch(report).finally(()=>button.disabled=false)
})
document.addEventListener('keydown',e=>{
  if (e.isComposing || suggestionKey(e) || calls.onKey(e)) return
  const mod=e.ctrlKey||e.metaKey
  if (mod&&e.key.toLowerCase()==='k'&&state&&!modal.open) {
    e.preventDefault()
    $('.search').click()
  }
  if (e.key==='Enter' && e.target.id==='query') {
    const item=$('#matches button')
    if(item) {e.preventDefault();item.click()}
  }
  if (e.key==='Escape'&&!modal.open) {
    if (!popup.hidden) closePopup()
    else if (sidebar.open()) {sidebar.drawer(false);read()}
    else if (panelName) side('')
  }
  const box=e.target.closest('.compose')
  if (box && e.target.matches('textarea')) {
    if (e.key==='Enter'&&!e.shiftKey&&(!mobile.matches||mod)) {
      e.preventDefault()
      send(box)
    }
    if (mod && ['b','i'].includes(e.key)) {e.preventDefault();insert(box,e.key==='b'?'**':'_',true)}
  }
})
modal.addEventListener('cancel',e=>{if(modal.dataset.fixed)e.preventDefault()})
modal.addEventListener('click',e=>{if(e.target===modal&&!modal.dataset.fixed)modal.close()})
feed.addEventListener('scroll',()=>{read();if (!completing) closePopup()})
feed.addEventListener('load',e=>{
  if (e.target.tagName!=='IFRAME' && feed.scrollHeight-feed.scrollTop-feed.clientHeight<300) feed.scrollTop=feed.scrollHeight
},true)
detail.addEventListener('scroll',()=>{if (!completing) closePopup()})
window.addEventListener('resize',()=>completing?positionPopup(completing.input):closePopup())
window.addEventListener('popstate',openHash)
document.addEventListener('visibilitychange',()=>{if(!document.hidden&&state)refresh()})
try {
  document.body.classList.toggle('dark',(localStorage.getItem('relay-theme')|| (matchMedia('(prefers-color-scheme: dark)').matches?'dark':'light'))==='dark')
} catch {}
